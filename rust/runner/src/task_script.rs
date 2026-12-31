//! Scripts that run before a task and decide whether it needs the agent at all.
use crate::mailbox::SkipReason;
use crate::paths::touch_heartbeat;
use jsrt::{Value, json, string};
use nanoclaw_core::mailbox::{InboundKind, InboundRecord};
use std::cell::RefCell;
use std::collections::HashMap;
use std::os::unix::process::ExitStatusExt;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, copy, sink};
use tokio::process::Command;
use tokio::time::{Instant, sleep, timeout};

const TIMEOUT: Duration = Duration::from_secs(30);
const MAX_OUTPUT: usize = 1024 * 1024;
/// After SIGTERM, so a script can trap it and drop a lock or a temp folder.
const KILL_GRACE: Duration = Duration::from_secs(2);
/// SIGKILL is not synchronous: how long to wait for the group to vanish.
const KILL_REAP: Duration = Duration::from_secs(1);

fn log(message: &str) {
    eprintln!("[task-script] {message}");
}

#[derive(Clone, Debug, PartialEq)]
pub struct ScriptResult {
    pub wake_agent: bool,
    pub data: Option<Value>,
}

/// Bash forks the last command of a script file instead of replacing itself with it, so
/// killing bash alone would leave that child running and its side effects would still land.
/// The script has a process group of its own, and the whole group is stopped.
struct Group(i32);

impl Group {
    fn signal(&self, signal: i32) -> bool {
        // SAFETY: kill has no memory effects. The group is the script's: it is signalled only
        // while a member may be alive, so its id has not been given to another.
        unsafe { libc::kill(-self.0, signal) == 0 }
    }
    async fn gone(&self, within: Duration) -> bool {
        let deadline = Instant::now() + within;
        while self.signal(0) {
            if Instant::now() >= deadline {
                return false;
            }
            sleep(Duration::from_millis(100).min(within)).await;
        }
        true
    }
    async fn stop(&self, task_id: &str) {
        if !self.signal(libc::SIGTERM) || self.gone(KILL_GRACE).await {
            return;
        }
        self.signal(libc::SIGKILL);
        if !self.gone(KILL_REAP).await {
            log(&format!("[{task_id}] process group still alive {}ms after SIGKILL; moving on", KILL_REAP.as_millis()));
        }
    }
}

/// Reads to the end, or fails with the stream's name when a script prints too much.
async fn collect(
    from: &mut (impl AsyncRead + Unpin),
    into: &mut Vec<u8>,
    name: &'static str,
) -> Result<(), &'static str> {
    let mut chunk = [0; 8192];
    while let Ok(n @ 1..) = from.read(&mut chunk).await {
        into.extend_from_slice(&chunk[..n]);
        if into.len() > MAX_OUTPUT {
            return Err(name);
        }
    }
    Ok(())
}

/// ts: container/agent-runner/src/scheduling/task-script.ts#runScript
///
/// Runs one script. Its last line of output must be JSON with a `wakeAgent` boolean; anything
/// else is an error, which is logged and answered with `None`.
pub async fn run_script(script: &str, task_id: &str, limit: Duration) -> Option<ScriptResult> {
    let path = std::path::Path::new("/tmp").join(format!("task-script-{task_id}.sh"));
    let result = match std::fs::write(&path, script) {
        Ok(()) => run_file(&path, task_id, limit).await,
        Err(error) => Err(format!("error: {error}")),
    };
    let _ = std::fs::remove_file(&path);
    result.map_err(|problem| log(&format!("[{task_id}] {problem}"))).ok()
}

async fn run_file(path: &std::path::Path, task_id: &str, limit: Duration) -> Result<ScriptResult, String> {
    let mut child = Command::new("bash")
        .arg(path)
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("error: {error}"))?;
    let group = child.id().map(|id| Group(id as i32));
    let (Some(mut out), Some(mut err)) = (child.stdout.take(), child.stderr.take()) else {
        return Err("error: no output pipes".into());
    };

    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    // Background children of the script can hold the pipes open, and the script can close them and
    // go on, so the limit covers both.
    let all = async {
        let both = tokio::try_join!(collect(&mut out, &mut stdout, "stdout"), collect(&mut err, &mut stderr, "stderr"));
        both.map_err(|stream| format!("error: {stream} maxBuffer length exceeded"))?;
        child.wait().await.map_err(|error| format!("error: {error}"))
    };
    let ended = timeout(limit, all).await;
    let mut stop = async |child: &mut tokio::process::Child| {
        let Some(group) = &group else { return };
        // Reaped alongside: the group lasts until its leader has been waited for.
        let ended = async { drop(tokio::join!(group.stop(task_id), child.wait())) };
        // What it prints while it cleans up is thrown away. A closed pipe would end it halfway.
        let (mut nowhere, mut nowhere_too) = (sink(), sink());
        let drained = async { tokio::join!(copy(&mut out, &mut nowhere), copy(&mut err, &mut nowhere_too)) };
        tokio::pin!(ended);
        tokio::select! {
            () = &mut ended => {}
            _ = drained => ended.await,
        }
    };
    let printed = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    let show_errors = |stderr: &[u8]| {
        if !stderr.is_empty() {
            log(&format!("[{task_id}] stderr: {}", string::head(&printed(stderr), 500)));
        }
    };
    let status = match ended {
        Ok(Ok(status)) => status,
        Ok(Err(problem)) => {
            stop(&mut child).await;
            show_errors(&stderr);
            return Err(problem);
        }
        Err(_) => {
            stop(&mut child).await;
            show_errors(&stderr);
            // Told apart from a script that failed on its own.
            return Err(format!("timed out after {}ms and was killed; output discarded", limit.as_millis()));
        }
    };
    show_errors(&stderr);
    if !status.success() {
        let cause = match (status.code(), status.signal()) {
            (Some(code), _) => format!("exit code {code}"),
            (None, signal) => format!("signal {}", signal.unwrap_or_default()),
        };
        return Err(format!("error: Command failed ({cause}): bash {}", path.display()));
    }
    parse_output(&printed(&stdout))
}

fn parse_output(stdout: &str) -> Result<ScriptResult, String> {
    let last = string::trim(stdout).rsplit('\n').next().unwrap_or("");
    if last.is_empty() {
        return Err("no output".into());
    }
    let shown = || string::head(last, 200);
    let result = json::parse(last).map_err(|_| format!("output is not valid JSON: {}", shown()))?;
    let Some(wake_agent) = result["wakeAgent"].as_bool() else {
        return Err(format!("output missing wakeAgent boolean: {}", shown()));
    };
    Ok(ScriptResult { wake_agent, data: result.get("data").cloned() })
}

/// The task's content, and the script in it.
fn scripted(message: &InboundRecord) -> Option<(Value, String)> {
    let content = (message.kind == InboundKind::Task).then(|| json::parse(&message.content).ok()).flatten()?;
    let script = content["script"].as_str().filter(|script| !script.is_empty())?.to_string();
    Some((content, script))
}

pub fn has_script(message: &InboundRecord) -> bool {
    scripted(message).is_some()
}

/// The answers of scripts whose tasks were given back before the agent saw them. A script can
/// change what it looks at, so it might not wake the agent a second time. They are kept for as
/// long as the process runs.
#[derive(Default)]
pub struct Finished(RefCell<HashMap<String, (String, Value)>>);

impl Finished {
    /// Remember the answers in messages that [`apply_pre_task_scripts`] has let through.
    pub fn keep(&self, messages: &[InboundRecord]) {
        for message in messages {
            if let Some((content, script)) = scripted(message) {
                self.0.borrow_mut().insert(message.id.clone(), (script, content["scriptOutput"].clone()));
            }
        }
    }
    /// The answer is used once, and only if the task still has the same script.
    fn take(&self, id: &str, script: &str) -> Option<ScriptResult> {
        let (ran, output) = self.0.borrow_mut().remove(id)?;
        (ran == script).then_some(ScriptResult { wake_agent: true, data: Some(output) })
    }
}

/// ts: container/agent-runner/src/scheduling/task-script.ts#applyPreTaskScripts
///
/// Runs the scripts of any tasks that have one, one after the other. A script that wakes the
/// agent has its data put in the task's content; one that doesn't, or that breaks, skips its
/// own task only. Everything else passes through unchanged.
pub async fn apply_pre_task_scripts(
    messages: Vec<InboundRecord>,
    finished: &Finished,
) -> (Vec<InboundRecord>, Vec<(String, SkipReason)>) {
    let mut keep = Vec::new();
    let mut skipped = Vec::new();
    for mut message in messages {
        let Some((mut content, script)) = scripted(&message) else {
            keep.push(message);
            continue;
        };
        let id = &message.id;
        let result = if let Some(result) = finished.take(id, &script) {
            log(&format!("script for task {id} has already run"));
            Some(result)
        } else {
            log(&format!("running script for task {id}"));
            touch_heartbeat();
            let result = run_script(&script, id, TIMEOUT).await;
            touch_heartbeat();
            result
        };
        let reason = match result {
            Some(ScriptResult { wake_agent: true, data }) => {
                log(&format!("task {id} wakeAgent=true, enriching prompt"));
                content["scriptOutput"] = data.unwrap_or_default();
                message.content = json::stringify(&content);
                keep.push(message);
                continue;
            }
            Some(_) => SkipReason::Gated,
            None => SkipReason::Error,
        };
        let why = match reason {
            SkipReason::Gated => "wakeAgent=false",
            SkipReason::Error => "script error, timeout, or no output",
        };
        log(&format!("task {id} skipped: {why}"));
        skipped.push((message.id, reason));
    }
    (keep, skipped)
}

#[cfg(test)]
mod tests {
    use super::*;

    // verifies: container/agent-runner/src/scheduling/task-script.ts#runScript
    #[tokio::test]
    async fn a_script_without_output_is_stopped_too() {
        let began = Instant::now();
        let script = "exec >/dev/null 2>&1; sleep 60";
        let id = nanoclaw_core::id::random_uuid();
        assert_eq!(run_script(script, &id, Duration::from_millis(300)).await, None);
        assert!(began.elapsed() < Duration::from_secs(10));
        assert!(began.elapsed() >= Duration::from_millis(300), "it never ran");
    }

    // verifies: container/agent-runner/src/scheduling/task-script.ts#runScript
    #[tokio::test]
    async fn a_script_may_print_while_it_cleans_up() {
        let id = nanoclaw_core::id::random_uuid();
        let lock = std::env::temp_dir().join(format!("{id}.lock"));
        let file = lock.display();
        let script = format!("trap 'echo bye; rm {file}; exit' TERM; touch {file}; while :; do sleep 0.05; done");
        assert_eq!(run_script(&script, &id, Duration::from_secs(1)).await, None);
        assert!(!lock.exists());
    }
}
