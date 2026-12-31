//! The Node program that runs the channels written for the original host.
//!
//! Both sides write one JSON object per line. The host calls a channel's method as
//! `{id, key, method, args}` and gets `{id, value}` or `{id, error: {message, kind}}`. The channels
//! say `{event: ...}`; an `action` wants an answer, which is `{action: id, outcome}`.
use super::defaults::ChannelDefaults;
use super::{Channel, InboundEvent, InboundMessage, Link, Outgoing, ThreadGone};
use crate::host::Host;
use crate::responses::Response;
use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use jsrt::{Value, json};
use nanoclaw_core::ask_question::CardTooLong;
use nanoclaw_core::log;
use serde::Deserialize;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::process::Stdio;
use std::rc::Rc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{Mutex, oneshot};
use tokio::task::spawn_local;
use tokio::time::timeout;

/// A channel can wait for its platform for minutes when the network is down.
const START_LIMIT: Duration = Duration::from_secs(180);
const STOP_LIMIT: Duration = Duration::from_secs(10);

/// ts: src/channels/channel-registry.ts#initChannelAdapters
///
/// Start the channels that the checkout imports, if there are any but the terminal.
pub async fn start(host: &Rc<Host>) -> Result<()> {
    // The community portal runs there too, once setup has signed this checkout in.
    let has_portal = host.config.root().join("data/community-portal.json").exists();
    if !imports_channels(host.config.root()) && !has_portal {
        return Ok(());
    }
    let program = host.config.root().join("rust/host/sidecar.mjs");
    let mut child = Command::new(node(host.config.root()))
        .arg(program)
        .current_dir(host.config.root())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("start the channels' Node program")?;
    let input = child.stdin.take().context("no input")?;
    let output = child.stdout.take().context("no output")?;
    let (ready, started) = oneshot::channel();
    let sidecar = Rc::new(Sidecar {
        input: Mutex::new(input),
        child: RefCell::new(Some(child)),
        calls: RefCell::default(),
        last_call: Cell::default(),
        disconnected: RefCell::default(),
        stopping: Cell::default(),
        ready: RefCell::new(Some(ready)),
    });
    spawn_local(sidecar.clone().listen(host.clone(), output));
    timeout(START_LIMIT, started).await.context("the channels did not start in time")??;
    Ok(())
}

/// The list the `/add-<channel>` skills append to.
fn imports_channels(root: &Path) -> bool {
    let list = std::fs::read_to_string(root.join("src/channels/index.ts")).unwrap_or_default();
    let mut imports = list.lines().map(str::trim).filter(|line| line.starts_with("import "));
    imports.any(|line| !line.contains("'./cli.js'"))
}

/// The Node that the installation was set up with, or else the one on the path.
fn node(root: &Path) -> String {
    nanoclaw_core::env::env_value("NANOCLAW_NODE", root).unwrap_or_else(|| "node".into())
}

type Answer = Result<Value>;

pub struct Sidecar {
    input: Mutex<ChildStdin>,
    child: RefCell<Option<Child>>,
    calls: RefCell<HashMap<u64, oneshot::Sender<Answer>>>,
    last_call: Cell<u64>,
    disconnected: RefCell<HashSet<String>>,
    stopping: Cell<bool>,
    ready: RefCell<Option<oneshot::Sender<()>>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", tag = "event")]
enum Event {
    /// A line of the program's own log.
    Output {
        text: String,
    },
    Declared {
        name: String,
        defaults: Option<ChannelDefaults>,
    },
    #[serde(rename_all = "camelCase")]
    Started {
        key: String,
        channel_type: String,
        supports_threads: bool,
        defaults: Option<ChannelDefaults>,
        abilities: Vec<String>,
    },
    Ready {},
    Webhook {
        status: Value,
    },
    #[serde(rename_all = "camelCase")]
    Connection {
        key: String,
        connected: bool,
    },
    #[serde(rename_all = "camelCase")]
    Message {
        key: String,
        channel_type: String,
        platform_id: String,
        thread_id: Option<String>,
        message: RawMessage,
    },
    #[serde(rename_all = "camelCase")]
    MessageFor {
        channel_type: String,
        inbound: InboundEvent,
    },
    #[serde(rename_all = "camelCase")]
    Metadata {
        channel_type: String,
        platform_id: String,
        name: Option<String>,
        is_group: Option<bool>,
    },
    #[serde(rename_all = "camelCase")]
    Action {
        id: u64,
        response: Response,
    },
}

/// A message whose content is not text yet.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawMessage {
    id: String,
    kind: String,
    content: Value,
    timestamp: String,
    is_mention: Option<bool>,
    is_group: Option<bool>,
}

#[derive(Deserialize)]
struct Reply {
    id: u64,
    #[serde(default)]
    value: Value,
    error: Option<Failure>,
}
#[derive(Deserialize)]
struct Failure {
    message: String,
    kind: Option<String>,
}

impl Sidecar {
    pub fn is_connected(&self, key: &str) -> bool {
        self.child.borrow().is_some() && !self.disconnected.borrow().contains(key)
    }

    async fn write(&self, line: Value) -> Result<()> {
        let mut input = self.input.lock().await;
        input.write_all(format!("{line}\n").as_bytes()).await?;
        Ok(input.flush().await?)
    }

    pub async fn call(&self, key: &str, method: &str, args: Value) -> Answer {
        let id = self.last_call.get() + 1;
        self.last_call.set(id);
        let (reply, answer) = oneshot::channel();
        self.calls.borrow_mut().insert(id, reply);
        self.write(json!({"id": id, "key": key, "method": method, "args": args})).await?;
        answer.await.map_err(|_| anyhow!("the channels stopped"))?
    }

    pub async fn deliver(
        &self,
        key: &str,
        platform_id: &str,
        thread_id: Option<&str>,
        message: Outgoing,
    ) -> Result<Option<String>> {
        let mut outgoing = json!({"kind": message.kind, "content": message.content});
        if !message.files.is_empty() {
            let encoded = message
                .files
                .iter()
                .map(|file| json!({"filename": file.filename, "data": BASE64_STANDARD.encode(&file.data)}));
            outgoing["files"] = encoded.collect();
        }
        if let Some(id) = message.delivery_id {
            outgoing["deliveryId"] = json!(id);
        }
        let sent = self.call(key, "deliver", json!([platform_id, thread_id, outgoing])).await?;
        Ok(sent.as_str().map(String::from))
    }

    pub async fn stop(&self) {
        self.stopping.set(true);
        let Some(mut child) = self.child.take() else { return };
        // It may have stopped reading too, so the limit covers asking.
        let ended = async {
            let _ = self.write(json!({"stop": true})).await;
            child.wait().await
        };
        if timeout(STOP_LIMIT, ended).await.is_err() {
            let _ = child.kill().await;
        }
    }

    async fn listen(self: Rc<Self>, host: Rc<Host>, output: ChildStdout) {
        let mut lines = BufReader::new(output).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if let Err(error) = self.handle(&host, &line) {
                log::error("Unreadable message from the channels", json!({"err": log::err(&error)}));
            }
        }
        if !self.stopping.get() {
            // As when a channel took the original host down: the service starts it again.
            log::error("The channels' program stopped, so the host stops too", json!({}));
            std::process::exit(1);
        }
    }

    fn handle(self: &Rc<Self>, host: &Rc<Host>, line: &str) -> Result<()> {
        let raw: Value = serde_json::from_str(line)?;
        if raw.get("event").is_none() {
            let reply: Reply = serde_json::from_value(raw)?;
            let Some(call) = self.calls.borrow_mut().remove(&reply.id) else { bail!("reply to no call") };
            let _ = call.send(match reply.error {
                None => Ok(reply.value),
                Some(Failure { message, kind }) => Err(match kind.as_deref() {
                    Some("thread-gone") => ThreadGone(message).into(),
                    Some("too-long") => CardTooLong(message).into(),
                    _ => anyhow!(message),
                }),
            });
            return Ok(());
        }
        match serde_json::from_value(raw)? {
            Event::Output { text } => print!("{text}"),
            Event::Declared { name, defaults } => host.channels.declare(&name, defaults),
            Event::Started { key, channel_type, supports_threads, defaults, abilities } => {
                let link = Link::Sidecar(self.clone());
                host.channels.add(Channel { channel_type, key, supports_threads, defaults, abilities, link });
            }
            Event::Ready {} => {
                if let Some(ready) = self.ready.take() {
                    let _ = ready.send(());
                }
            }
            Event::Webhook { status } => host.channels.set_webhook(status),
            Event::Connection { key, connected } => {
                let mut disconnected = self.disconnected.borrow_mut();
                if connected {
                    disconnected.remove(&key)
                } else {
                    disconnected.insert(key)
                };
            }
            Event::Message { key, channel_type, platform_id, thread_id, message } => {
                let source = channel_type.clone();
                let message = InboundMessage {
                    id: message.id,
                    kind: message.kind,
                    content: message.content.to_string(),
                    timestamp: message.timestamp,
                    is_mention: message.is_mention,
                    is_group: message.is_group,
                };
                let event =
                    InboundEvent { channel_type, instance: Some(key), platform_id, thread_id, message, reply_to: None };
                host.receive(&source, event);
            }
            Event::MessageFor { channel_type, inbound } => host.receive(&channel_type, inbound),
            Event::Metadata { channel_type, platform_id, name, is_group } => log::info(
                "Channel metadata discovered",
                json!({"channelType": channel_type, "platformId": platform_id, "name": name, "isGroup": is_group}),
            ),
            Event::Action { id, response } => {
                let (this, host) = (self.clone(), host.clone());
                spawn_local(async move {
                    let outcome = host.dispatch_response(response).await;
                    let _ = this.write(json!({"action": id, "outcome": outcome.as_str()})).await;
                });
            }
        }
        Ok(())
    }
}
