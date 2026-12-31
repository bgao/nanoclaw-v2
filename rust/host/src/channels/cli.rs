//! The terminal channel: one client at a time on a socket in the data folder.
use super::defaults::{ChannelDefaults, ContextDefaults};
use super::{Address, InboundEvent, InboundMessage, Outgoing};
use crate::host::Host;
use anyhow::Result;
use jsrt::{Value, date, json};
use nanoclaw_core::{id, log};
use std::cell::{Cell, RefCell};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::rc::Rc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use tokio::task::{AbortHandle, spawn_local};

pub const NAME: &str = "cli";
const PLATFORM_ID: &str = "local";
/// ts: src/channels/cli.ts#FAILURE_NOTICE_FIELD
pub const FAILURE_NOTICE_FIELD: &str = "failureNotice";

pub fn defaults() -> ChannelDefaults {
    let context = ContextDefaults {
        engage_mode: "pattern".into(),
        engage_pattern: Some(".".into()),
        threads: false,
        session_mode: None,
        unknown_sender_policy: "public".into(),
    };
    ChannelDefaults { dm: context.clone(), group: context, mentions: "never".into() }
}

/// ts: src/channels/channel-registry.ts#INSTANCE_KEY_RE
pub fn is_instance_key(key: &str) -> bool {
    !key.is_empty() && key.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

/// The client that chats. Dropping its sender closes the connection.
struct Client {
    number: usize,
    lines: UnboundedSender<Value>,
}

pub struct Terminal {
    socket: PathBuf,
    client: RefCell<Option<Client>>,
    clients: Cell<usize>,
    listener: RefCell<Option<AbortHandle>>,
}

impl Terminal {
    pub fn start(host: &Rc<Host>) -> Result<Rc<Self>> {
        let socket = host.config.data_dir().join("cli.sock");
        match std::fs::remove_file(&socket) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => log::warn(
                "Failed to unlink stale CLI socket (will try to bind anyway)",
                json!({"sock": socket.to_string_lossy(), "err": log::err(&error.into())}),
            ),
            _ => {}
        }
        let listener = UnixListener::bind(&socket)?;
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))?;
        log::info("CLI channel listening", json!({"sock": socket.to_string_lossy()}));
        let terminal = Rc::new(Self {
            socket,
            client: RefCell::default(),
            clients: Cell::default(),
            listener: RefCell::default(),
        });
        let (this, host) = (terminal.clone(), host.clone());
        let listening = spawn_local(async move {
            while let Ok((stream, _)) = listener.accept().await {
                spawn_local(this.clone().serve(host.clone(), stream));
            }
        });
        *terminal.listener.borrow_mut() = Some(listening.abort_handle());
        Ok(terminal)
    }

    pub fn is_connected(&self) -> bool {
        self.listener.borrow().is_some()
    }

    pub fn stop(&self) {
        self.client.take();
        if let Some(listener) = self.listener.take() {
            listener.abort();
        }
        let _ = std::fs::remove_file(&self.socket);
    }

    /// Without a client the message is gone: a terminal keeps no history.
    pub fn deliver(&self, platform_id: &str, message: &Outgoing) {
        let text = message.content.as_str().or_else(|| message.content["text"].as_str());
        let (Some(text), Some(client)) = (text, &*self.client.borrow()) else { return };
        if platform_id != PLATFORM_ID {
            return;
        }
        let mut line = json!({"text": text});
        if message.content[FAILURE_NOTICE_FIELD] == true {
            line[FAILURE_NOTICE_FIELD] = json!(true);
        }
        let _ = client.lines.send(line);
    }

    async fn serve(self: Rc<Self>, host: Rc<Host>, stream: UnixStream) {
        let (input, mut output) = stream.into_split();
        let (lines, mut outgoing) = unbounded_channel::<Value>();
        let mut lines = Some(lines);
        let writer = async move {
            while let Some(line) = outgoing.recv().await {
                if output.write_all(format!("{line}\n").as_bytes()).await.is_err() {
                    break;
                }
            }
            let _ = output.shutdown().await;
        };
        let number = self.clients.get() + 1;
        self.clients.set(number);
        let is_current = || self.client.borrow().as_ref().is_some_and(|client| client.number == number);
        let reader = async {
            let mut input = BufReader::new(input).split(b'\n');
            loop {
                let line = match input.next_segment().await {
                    Ok(Some(line)) => line,
                    Ok(None) => break,
                    Err(error) => {
                        log::warn("CLI client socket error", json!({"err": log::err(&error.into())}));
                        break;
                    }
                };
                let line = String::from_utf8_lossy(&line);
                let line = line.trim();
                if line.is_empty() || !self.handle(&host, line) {
                    continue;
                }
                // A plain chat line makes this the client that gets the answers.
                if let Some(lines) = lines.take() {
                    if let Some(old) = self.client.replace(Some(Client { number, lines })) {
                        let _ = old.lines.send(json!({"text": "[superseded by a newer client]"}));
                    }
                    log::info("CLI client connected", json!({}));
                }
            }
            if is_current() {
                self.client.take();
            }
            if lines.take().is_none() {
                log::info("CLI client disconnected", json!({}));
            }
        };
        tokio::join!(reader, writer);
    }

    /// Whether the line was a chat with this channel, and not a message for another.
    fn handle(&self, host: &Rc<Host>, line: &str) -> bool {
        let Ok(payload) = serde_json::from_str::<Value>(line) else {
            log::warn("CLI: ignoring non-JSON line from client", json!({"line": line}));
            return false;
        };
        let Some(text) = payload["text"].as_str().filter(|text| !text.is_empty()) else { return false };
        let to = parse_address(&payload["to"]);
        let own_id = format!("{NAME}:{PLATFORM_ID}");
        let name = |key: &str, fallback: &str| match &to {
            Some(_) => payload[key].as_str().unwrap_or(fallback).to_string(),
            None => fallback.to_string(),
        };
        let content = json!({"text": text, "sender": name("sender", NAME), "senderId": name("senderId", &own_id)});
        let message = InboundMessage {
            id: id::stamped(NAME),
            kind: "chat".into(),
            content: content.to_string(),
            timestamp: date::now_iso(),
            is_mention: None,
            is_group: None,
        };
        let is_chat = to.is_none();
        let own = Address { channel_type: NAME.into(), platform_id: PLATFORM_ID.into(), thread_id: None };
        let (address, instance) = to.unwrap_or_else(|| (own, Some(NAME.into())));
        let event = InboundEvent {
            channel_type: address.channel_type,
            instance,
            platform_id: address.platform_id,
            thread_id: address.thread_id,
            message,
            reply_to: parse_address(&payload["reply_to"]).filter(|_| !is_chat).map(|(address, _)| address),
        };
        host.receive(NAME, event);
        is_chat
    }
}

fn parse_address(raw: &Value) -> Option<(Address, Option<String>)> {
    let text = |key: &str| raw[key].as_str().map(String::from);
    let address =
        Address { channel_type: text("channelType")?, platform_id: text("platformId")?, thread_id: text("threadId") };
    let instance = text("instance").filter(|instance| {
        let is_key = is_instance_key(instance);
        if !is_key {
            let fields = json!({"instance": instance});
            log::warn("CLI: ignoring non-URL-safe to.instance, routing to the default instance", fields);
        }
        is_key
    });
    Some((address, instance))
}
