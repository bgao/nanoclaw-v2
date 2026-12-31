//! Drives the Claude Code command line, as Anthropic's Agent SDK for TypeScript does.
//!
//! The SDK is an npm package around this command line. The two talk in lines of JSON: prompts
//! and answers to `control_request`s go to stdin, messages come from stdout. This is the part
//! of that protocol the runner needs, taken from what SDK 0.3.352 sends. A check in
//! `rust/parity/runner.mjs` compares the two.
use anyhow::{Error, Result, anyhow, bail};
use jsrt::{Map, Value, json};
use nanoclaw_core::id::random_uuid;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::rc::Rc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdout, Command};
use tokio::sync::{Notify, mpsc};
use tokio::task::{JoinHandle, spawn_local};

/// The SDK whose protocol this follows. Claude Code reads it.
const SDK_VERSION: &str = "0.3.352";
/// Between asking Claude Code to stop and stopping it.
const STOP_GRACE: Duration = Duration::from_secs(5);
/// How much of what it wrote to stderr goes into an error.
const STDERR_TAIL: usize = 2048;

pub const HOOKS: [&str; 4] = ["PreToolUse", "PostToolUse", "PostToolUseFailure", "PreCompact"];

/// Prompts on their way to Claude Code.
#[derive(Default)]
pub struct Input {
    queue: RefCell<VecDeque<(String, String)>>,
    closed: Cell<bool>,
    aborted: Cell<bool>,
    changed: Notify,
}

impl Input {
    /// Returns the id that Claude Code names in the result that answers this prompt. A closed
    /// input fails, so nobody takes a message for answered that never left.
    pub fn push(&self, text: String) -> Result<String> {
        if self.closed.get() {
            bail!("Query input is closed");
        }
        let id = random_uuid();
        self.queue.borrow_mut().push_back((id.clone(), text));
        self.changed.notify_one();
        Ok(id)
    }
    pub fn end(&self) {
        self.closed.set(true);
        self.changed.notify_one();
    }
    pub fn is_closed(&self) -> bool {
        self.closed.get()
    }
    pub fn abort(&self) {
        self.aborted.set(true);
        self.end();
    }
}

#[derive(Default)]
pub struct Launch {
    pub program: PathBuf,
    pub cwd: PathBuf,
    pub additional_directories: Vec<PathBuf>,
    pub env: Vec<(String, String)>,
    pub resume: Option<String>,
    pub resume_at: Option<String>,
    pub resume_drops: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub allowed_tools: Vec<String>,
    pub disallowed_tools: Vec<String>,
    pub settings: Map<String, Value>,
    pub mcp_servers: Map<String, Value>,
    /// Added to Claude Code's own system prompt.
    pub instructions: Option<String>,
}

impl Launch {
    fn args(&self) -> Vec<String> {
        let mut args: Vec<String> =
            ["--output-format", "stream-json", "--verbose", "--input-format", "stream-json"].map(String::from).into();
        let mut option = |name: &str, value: &Option<String>| {
            args.extend(value.as_ref().map(|value| format!("--{name}={value}")));
        };
        option("effort", &self.effort);
        option("model", &self.model);
        option("resume", &self.resume);
        option("allowedTools", &Some(self.allowed_tools.join(",")));
        option("disallowedTools", &Some(self.disallowed_tools.join(",")));
        option("setting-sources", &Some("project,user,local".into()));
        // The container and the credential gateway are the boundary, not permission prompts.
        option("permission-mode", &Some("bypassPermissions".into()));
        args.push("--allow-dangerously-skip-permissions".into());
        // Claude Code sends an assistant message only once a whole block is complete, so a long
        // one is silent. The deltas show that it is alive meanwhile.
        args.push("--include-partial-messages".into());
        args.extend(self.additional_directories.iter().map(|dir| format!("--add-dir={}", dir.display())));
        args.push("--await-initialize".into());
        args.extend(self.resume_at.as_ref().map(|at| format!("--resume-session-at={at}")));
        args.extend(self.resume_drops.as_ref().map(|turn| format!("--resume-drops-turn={turn}")));
        args.extend(["--settings".into(), json::stringify(&Value::Object(self.settings.clone()))]);
        args
    }

    fn initialize(&self) -> Value {
        let hooks: Map<String, Value> = HOOKS
            .iter()
            .enumerate()
            .map(|(at, name)| (name.to_string(), jsrt::json!([{ "hookCallbackIds": [format!("hook_{at}")] }])))
            .collect();
        let mut request = jsrt::json!({ "subtype": "initialize", "hooks": hooks });
        if let Some(instructions) = &self.instructions {
            request["appendSystemPrompt"] = instructions.as_str().into();
            // Rendered anew each time. Otherwise a resumed session keeps the name and the
            // destinations it started with until it is compacted.
            request["systemPromptSnapshot"] = false.into();
        }
        request["mcpServers"] = Value::Object(self.mcp_servers.clone());
        request
    }
}

fn request(id: &str, request: Value) -> Value {
    jsrt::json!({ "request_id": id, "type": "control_request", "request": request })
}

/// What answers a hook: its name and input in, Claude Code's instruction out.
pub type HookHandler = Rc<dyn Fn(&str, &Value) -> Value>;

struct Process {
    child: Child,
    lines: Lines<BufReader<ChildStdout>>,
    /// Dropping it closes Claude Code's stdin, which ends the session once it is idle.
    stdin: Option<mpsc::UnboundedSender<Value>>,
    stderr: JoinHandle<String>,
}

enum State {
    Failed(Option<Error>),
    Running(Box<Process>),
    Done,
}

/// One run of Claude Code.
pub struct Session {
    state: State,
    input: Rc<Input>,
    hooks: HookHandler,
    initialize_id: String,
    initialized: bool,
    /// A prompt was sent and no result has come since.
    is_answering: bool,
    /// Text of the last message, when that was a failed result. It says more than an exit code.
    last_error: Option<String>,
}

fn start(launch: &Launch) -> Result<Process> {
    let mut command = Command::new(&launch.program);
    command.args(launch.args()).current_dir(&launch.cwd).envs(launch.env.iter().cloned());
    if std::env::var_os("CLAUDE_CODE_ENTRYPOINT").is_none() {
        command.env("CLAUDE_CODE_ENTRYPOINT", "sdk-ts");
    }
    command.env("CLAUDE_AGENT_SDK_VERSION", SDK_VERSION).env_remove("NODE_OPTIONS");
    command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    let mut child = command.spawn().map_err(|error| describe_spawn_error(&launch.program, &error))?;
    let (Some(mut stdin), Some(stdout), Some(mut stderr)) =
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        bail!("Claude Code was started without pipes");
    };

    // Written by a task of its own, so a long prompt cannot stop this side from reading.
    let (sender, mut outgoing) = mpsc::unbounded_channel::<Value>();
    spawn_local(async move {
        while let Some(message) = outgoing.recv().await {
            if stdin.write_all((json::stringify(&message) + "\n").as_bytes()).await.is_err() {
                return;
            }
        }
    });
    let stderr = spawn_local(async move {
        let mut tail = Vec::new();
        let mut chunk = [0; 4096];
        while let Ok(n @ 1..) = stderr.read(&mut chunk).await {
            tail.extend_from_slice(&chunk[..n]);
            let extra = tail.len().saturating_sub(STDERR_TAIL);
            tail.drain(..extra);
        }
        String::from_utf8_lossy(&tail).trim().to_string()
    });
    Ok(Process { child, lines: BufReader::new(stdout).lines(), stdin: Some(sender), stderr })
}

fn describe_spawn_error(program: &Path, error: &std::io::Error) -> Error {
    if error.kind() == std::io::ErrorKind::NotFound {
        return anyhow!(
            "Claude Code native binary not found at {}. Please ensure Claude Code is installed via native installer or specify a valid path with options.pathToClaudeCodeExecutable.",
            program.display()
        );
    }
    anyhow!("Failed to spawn Claude Code process: {error}")
}

impl Process {
    fn send(&self, message: Value) {
        if let Some(stdin) = &self.stdin {
            // Fails only when Claude Code has gone, which reading its output will show.
            let _ = stdin.send(message);
        }
    }

    async fn finish(mut self) -> Result<Option<Value>> {
        drop(self.stdin.take());
        let status = self.child.wait().await?;
        // A process it left behind can hold stderr open.
        let stderr = tokio::time::timeout(Duration::from_secs(1), &mut self.stderr).await;
        exit_error(status, stderr.ok().and_then(Result::ok).unwrap_or_default().as_str()).map_or(Ok(None), Err)
    }

    /// Ask it to stop, so it can finish writing its transcript.
    fn stop(mut self) {
        if let Some(pid) = self.child.id() {
            // SAFETY: kill has no memory effects, and the child has not been waited for, so the
            // id is still its own.
            unsafe { libc::kill(pid as i32, libc::SIGTERM) };
        }
        spawn_local(async move {
            if tokio::time::timeout(STOP_GRACE, self.child.wait()).await.is_err() {
                let _ = self.child.kill().await;
            }
        });
    }
}

fn exit_error(status: ExitStatus, stderr: &str) -> Option<Error> {
    let what = match (status.code(), status.signal()) {
        (Some(0), _) => return None,
        (Some(code), _) => format!("exited with code {code}"),
        (None, signal) => format!("terminated by signal {}", signal.unwrap_or_default()),
    };
    let stderr = if stderr.is_empty() { String::new() } else { format!(". stderr: {stderr}") };
    Some(anyhow!("Claude Code process {what}{stderr}"))
}

/// As the SDK has it: news about the session leaves the last error in place, anything else ends it.
fn ends_last_error(kind: &str, message: &Value) -> bool {
    const NEWS: [&str; 6] = [
        "post_turn_summary",
        "task_summary",
        "session_metadata",
        "session_state_changed",
        "session_writes_lost",
        "plugin_install",
    ];
    let subtype = message["subtype"].as_str().unwrap_or_default();
    match kind {
        "active_goal" | "autocompact_state" => false,
        "system" => !NEWS.contains(&subtype) && !(subtype.starts_with("ui_") && message.get("op").is_some()),
        _ => true,
    }
}

fn failed_result(message: &Value) -> Option<String> {
    if message["type"] != "result" || message["is_error"] != true {
        return None;
    }
    let text = match message["errors"].as_array() {
        None if message["subtype"] == "success" => message["result"].as_str().unwrap_or_default().to_string(),
        errors => {
            let errors = errors.into_iter().flatten().filter_map(Value::as_str).map(str::trim);
            errors.filter(|error| !error.is_empty()).collect::<Vec<_>>().join("; ")
        }
    };
    (!text.is_empty()).then_some(text)
}

impl Session {
    pub fn start(launch: &Launch, input: Rc<Input>, hooks: HookHandler) -> Self {
        let initialize_id = random_uuid();
        let state = match start(launch) {
            Ok(process) => {
                process.send(request(&initialize_id, launch.initialize()));
                State::Running(Box::new(process))
            }
            // Reported where the caller looks for errors: at the first message.
            Err(error) => State::Failed(Some(error)),
        };
        Self { state, input, hooks, initialize_id, initialized: false, is_answering: false, last_error: None }
    }

    /// The next message. `None` once Claude Code is done or the input was aborted.
    pub async fn next(&mut self) -> Result<Option<Value>> {
        loop {
            if self.input.aborted.get() {
                self.stop();
                return Ok(None);
            }
            self.send_input();
            let process = match &mut self.state {
                State::Running(process) => process,
                State::Failed(error) => return error.take().map_or(Ok(None), Err),
                State::Done => return Ok(None),
            };
            let line = tokio::select! {
                () = self.input.changed.notified() => continue,
                line = process.lines.next_line() => line?,
            };
            let Some(line) = line else { return self.finish().await };
            // Anything else on stdout is not for us.
            let Ok(message) = json::parse(&line) else { continue };
            if let Some(message) = self.receive(message)? {
                return Ok(Some(message));
            }
        }
    }

    /// Choose the model for the turns to come.
    pub fn set_model(&self, model: Option<&str>) {
        let mut set = jsrt::json!({ "subtype": "set_model" });
        if let Some(model) = model {
            set["model"] = model.into();
        }
        self.send(request(&random_uuid(), set));
    }

    fn send(&self, message: Value) {
        if let State::Running(process) = &self.state {
            process.send(message);
        }
    }

    fn send_input(&mut self) {
        let State::Running(process) = &mut self.state else { return };
        if self.initialized {
            for (id, text) in self.input.queue.borrow_mut().drain(..) {
                self.is_answering = true;
                process.send(jsrt::json!({
                    "type": "user",
                    "message": { "role": "user", "content": text },
                    "parent_tool_use_id": null,
                    "session_id": "",
                    "uuid": id,
                }));
            }
        }
        // Kept open while a turn runs: Claude Code still needs answers to its hooks.
        if self.input.is_closed() && !self.is_answering {
            process.stdin = None;
        }
    }

    /// Handles what is between the two programs; returns what is for the caller.
    fn receive(&mut self, message: Value) -> Result<Option<Value>> {
        match message["type"].as_str() {
            Some("control_response") => self.receive_response(&message["response"])?,
            Some("control_request") => self.answer(&message),
            Some("control_cancel_request" | "keep_alive" | "transcript_mirror") => {}
            Some(kind) => {
                if kind == "result" {
                    self.is_answering = false;
                }
                if ends_last_error(kind, &message) {
                    self.last_error = failed_result(&message);
                }
                return Ok(Some(message));
            }
            None => {}
        }
        Ok(None)
    }

    fn receive_response(&mut self, response: &Value) -> Result<()> {
        let error = (response["subtype"] == "error").then(|| response["error"].as_str().unwrap_or("unknown error"));
        if response["request_id"] != self.initialize_id.as_str() {
            if let Some(error) = error {
                super::log(&format!("Claude Code refused a request: {error}"));
            }
            return Ok(());
        }
        if let Some(error) = error {
            self.stop();
            bail!("{error}");
        }
        if !response["response"]["mcp_servers_applied"].is_boolean() {
            self.stop();
            bail!(
                "This Claude Code is too old to read MCP servers over stdin, so the session was ended and no prompt was sent. Update it to 2.1.326 or newer."
            );
        }
        self.initialized = true;
        Ok(())
    }

    fn answer(&self, message: &Value) {
        let asked = &message["request"];
        let hook = asked["callback_id"].as_str().and_then(|id| id.strip_prefix("hook_")?.parse::<usize>().ok());
        let hook = hook.and_then(|at| HOOKS.get(at)).filter(|_| asked["subtype"] == "hook_callback");
        let response = match hook {
            Some(name) => jsrt::json!({
                "subtype": "success",
                "request_id": message["request_id"],
                "response": (self.hooks)(name, &asked["input"]),
            }),
            None => jsrt::json!({
                "subtype": "error",
                "request_id": message["request_id"],
                "error": format!("Unsupported control request subtype: {}", json::to_text(&asked["subtype"])),
            }),
        };
        self.send(jsrt::json!({ "type": "control_response", "response": response }));
    }

    async fn finish(&mut self) -> Result<Option<Value>> {
        // From here on nothing is sent, so nothing may be taken either.
        self.input.end();
        let State::Running(process) = std::mem::replace(&mut self.state, State::Done) else { return Ok(None) };
        process.finish().await.map_err(|error| match self.last_error.take() {
            Some(text) => anyhow!("Claude Code returned an error result: {text}"),
            None => error,
        })
    }

    fn stop(&mut self) {
        if let State::Running(process) = std::mem::replace(&mut self.state, State::Done) {
            process.stop();
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn news_about_the_session_keeps_the_last_error() {
        let ends = |kind: &str, message| ends_last_error(kind, &message);
        assert!(!ends("system", jsrt::json!({"subtype": "session_state_changed", "state": "idle"})));
        assert!(!ends("system", jsrt::json!({"subtype": "ui_x", "op": "show"})));
        assert!(ends("system", jsrt::json!({"subtype": "ui_x"})));
        assert!(ends("system", jsrt::json!({"subtype": "init"})));
        assert!(ends("assistant", jsrt::json!({})) && ends("result", jsrt::json!({})));
    }
}
