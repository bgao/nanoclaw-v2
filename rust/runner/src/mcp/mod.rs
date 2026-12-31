//! The agent's own tools, as an MCP server on stdin and stdout.
//!
//! It is a process of its own beside the runner, and both use the mailbox. The protocol is
//! JSON-RPC, one message per line.
mod interactive;
mod messages;
mod requests;

use crate::mailbox::Mailbox;
use anyhow::Result;
use jsrt::{Map, Value, json};
use std::cell::RefCell;
use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::rc::Rc;
use tokio::io::{AsyncBufRead, AsyncBufReadExt};
use tokio::task::{AbortHandle, spawn_local};

/// ts: container/agent-runner/src/mcp-tools/interactive.ts#LINK_ACTION_SCHEMA
///
/// What `tools/list` answers.
const TOOLS: &str = include_str!("tools.json");
/// Newest first.
const PROTOCOL_VERSIONS: [&str; 5] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05", "2024-10-07"];

const PARSE_ERROR: i32 = -32700;
const METHOD_NOT_FOUND: i32 = -32601;
const INVALID_PARAMS: i32 = -32602;
const INTERNAL_ERROR: i32 = -32603;

fn log(message: &str) {
    eprintln!("[mcp-tools] {message}");
}

pub struct Tools {
    pub mailbox: Rc<Mailbox>,
    /// Where relative paths start: the agent's folder.
    pub agent_dir: PathBuf,
    /// Files on their way to a chat.
    pub outbox: PathBuf,
}

/// What the agent reads: `Err` is a mistake it can put right.
type Answer = std::result::Result<String, String>;

impl Tools {
    /// ts: container/agent-runner/src/mcp-tools/server.ts#createMcpServer
    ///
    /// The result of one tool call. An error here is a fault of ours, not of the agent.
    pub async fn call(&self, name: &str, args: &Map<String, Value>) -> Result<Value> {
        let args = &Args(args);
        let answer = match name {
            "send_message" => self.send_message(args)?,
            "send_file" => self.send_file(args)?,
            "edit_message" => self.edit_message(args)?,
            "add_reaction" => self.add_reaction(args)?,
            "ask_user_question" => self.ask_user_question(args).await?,
            "send_card" => self.send_card(args)?,
            "create_agent" => self.create_agent(args)?,
            "install_packages" => self.install_packages(args)?,
            "add_mcp_server" => self.add_mcp_server(args)?,
            _ => Ok(format!("Unknown tool: {name}")),
        };
        let content = |text: String| jsrt::json!([{ "type": "text", "text": text }]);
        Ok(match answer {
            Ok(text) => jsrt::json!({ "content": content(text) }),
            Err(text) => jsrt::json!({ "content": content(format!("Error: {text}")), "isError": true }),
        })
    }
}

/// The arguments of a call. The client checks them against the schema.
struct Args<'a>(&'a Map<String, Value>);

impl Args<'_> {
    fn text(&self, name: &str) -> Option<&str> {
        self.0.get(name).and_then(Value::as_str).filter(|text| !text.is_empty())
    }
    /// The `id` of a message as the agent sees it.
    fn message(&self) -> Option<i64> {
        let id = self.0.get("messageId")?;
        id.as_i64().or_else(|| id.as_str()?.trim().parse().ok()).filter(|id| *id != 0)
    }
}

/// ts: container/agent-runner/src/mcp-tools/server.ts#startMcpServer
///
/// Answers requests until the input ends.
pub async fn serve(tools: Tools, input: impl AsyncBufRead + Unpin, output: impl Write + 'static) -> Result<()> {
    let tools = Rc::new(tools);
    let output = Rc::new(RefCell::new(output));
    let listed = json::parse(TOOLS)?;
    let names: Vec<&str> = listed.as_array().into_iter().flatten().filter_map(|t| t["name"].as_str()).collect();
    log(&format!("MCP server started with {} tools: {}", names.len(), names.join(", ")));

    let running: Rc<RefCell<HashMap<String, AbortHandle>>> = Rc::default();
    let mut lines = input.lines();
    while let Some(line) = lines.next_line().await? {
        let Ok(message) = json::parse(&line) else {
            log("Ignored a line that is not JSON");
            let error = failure(PARSE_ERROR, "Parse error");
            send(&output, &Value::Null, error)?;
            continue;
        };
        let (id, method) = (&message["id"], message["method"].as_str().unwrap_or(""));
        if id.is_null() {
            // The client waits no longer, so nobody gets an answer. A question stops polling.
            if method == "notifications/cancelled" {
                let call = running.borrow_mut().remove(&json::stringify(&message["params"]["requestId"]));
                call.inspect(AbortHandle::abort);
            }
            continue;
        }
        let params = &message["params"];
        let response = match method {
            "initialize" => jsrt::json!({ "result": initialize(params) }),
            "ping" => jsrt::json!({ "result": {} }),
            "tools/list" => jsrt::json!({ "result": { "tools": listed } }),
            "tools/call" => {
                let Some(name) = params["name"].as_str().map(String::from) else {
                    send(&output, id, failure(INVALID_PARAMS, "Invalid tools/call request: name is required"))?;
                    continue;
                };
                let args = params["arguments"].as_object().cloned().unwrap_or_default();
                let (tools, output, id) = (tools.clone(), output.clone(), id.clone());
                let key = json::stringify(&id);
                // On its own, because a question waits for minutes and other calls must not.
                let calls = running.clone();
                let own_key = key.clone();
                let call = spawn_local(async move {
                    let response = match tools.call(&name, &args).await {
                        Ok(result) => jsrt::json!({ "result": result }),
                        Err(error) => failure(INTERNAL_ERROR, &error.to_string()),
                    };
                    calls.borrow_mut().remove(&own_key);
                    // Fails only when the client has gone, and then the input ends too.
                    let _ = send(&output, &id, response);
                });
                running.borrow_mut().insert(key, call.abort_handle());
                continue;
            }
            _ => failure(METHOD_NOT_FOUND, "Method not found"),
        };
        send(&output, id, response)?;
    }
    Ok(())
}

fn initialize(params: &Value) -> Value {
    let asked = params["protocolVersion"].as_str();
    let version = PROTOCOL_VERSIONS.into_iter().find(|known| Some(*known) == asked).unwrap_or(PROTOCOL_VERSIONS[0]);
    jsrt::json!({
        "protocolVersion": version,
        "capabilities": { "tools": {} },
        "serverInfo": { "name": "nanoclaw", "version": "2.0.0" },
    })
}

fn failure(code: i32, message: &str) -> Value {
    jsrt::json!({ "error": { "code": code, "message": message } })
}

fn send(output: &RefCell<impl Write>, id: &Value, mut response: Value) -> std::io::Result<()> {
    response["jsonrpc"] = "2.0".into();
    response["id"] = id.clone();
    let mut output = output.borrow_mut();
    writeln!(output, "{}", json::stringify(&response))?;
    output.flush()
}
