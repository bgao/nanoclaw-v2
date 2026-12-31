//! The socket that `ncl` on this machine talks to. Whoever can open it is trusted.
use crate::host::Host;
use anyhow::{Result, bail};
use jsrt::{Value, json};
use nanoclaw_core::cli::{CallerContext, ErrorCode, FrameError, RequestFrame, ResponseFrame};
use nanoclaw_core::log;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::task::{JoinHandle, spawn_local};

const PROBE_LIMIT: std::time::Duration = std::time::Duration::from_secs(1);

pub struct Server {
    path: PathBuf,
    accepting: JoinHandle<()>,
}

/// Whether someone answers there. No answer in time counts as one: when unsure, never take over.
fn is_served(path: &Path) -> bool {
    let (tell, answer) = std::sync::mpsc::channel();
    let path = path.to_path_buf();
    // Connecting has no time limit of its own, and waits when the other side has stopped accepting.
    std::thread::spawn(move || tell.send(std::os::unix::net::UnixStream::connect(path).is_ok()));
    answer.recv_timeout(PROBE_LIMIT).unwrap_or(true)
}

impl Server {
    /// ts: src/cli/socket-server.ts#startCliServer
    pub fn start(host: &Rc<Host>) -> Result<Self> {
        let path = host.config.data_dir().join("ncl.sock");
        let shown = path.display().to_string();
        if path.exists() {
            if is_served(&path) {
                bail!(
                    "another host instance is already serving ncl at {shown} — refusing to take over its socket. Stop \
                     the other instance (or remove the file if you are certain none is running) and restart."
                );
            }
            if let Err(error) = std::fs::remove_file(&path) {
                let fields = json!({"socketPath": shown, "err": error.to_string()});
                log::warn("Failed to unlink stale ncl socket (will try to bind anyway)", fields);
            }
        }
        let listener = UnixListener::bind(&path)?;
        if let Err(error) = std::fs::set_permissions(&path, PermissionsExt::from_mode(0o600)) {
            let fields = json!({"socketPath": shown, "err": error.to_string()});
            log::warn("Failed to chmod ncl socket (continuing)", fields);
        }
        log::info("ncl CLI server listening", json!({"socketPath": shown}));
        let host = host.clone();
        let accepting = spawn_local(async move {
            loop {
                match listener.accept().await {
                    Ok((connection, _)) => drop(spawn_local(serve(host.clone(), connection))),
                    Err(error) => {
                        log::warn("ncl CLI server connection error", json!({"err": error.to_string()}));
                        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    }
                }
            }
        });
        Ok(Self { path, accepting })
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        self.accepting.abort();
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Answer the first request of a connection.
async fn serve(host: Rc<Host>, mut connection: UnixStream) {
    let talk = async {
        let (input, mut output) = connection.split();
        let mut lines = BufReader::new(input).lines();
        let line = loop {
            match lines.next_line().await? {
                None => return Ok(()),
                Some(line) if line.trim().is_empty() => {}
                Some(line) => break line,
            }
        };
        let response = match request(&line) {
            Ok(request) => host.dispatch(request, &CallerContext::Host, None).await,
            Err((id, code, message)) => {
                let error = FrameError { code: code.as_str().into(), message };
                ResponseFrame::Err { id, ok: false, error }
            }
        };
        output.write_all((jsrt::json::stringify(&json!(response)) + "\n").as_bytes()).await?;
        output.shutdown().await
    };
    let done: std::io::Result<()> = talk.await;
    if let Err(error) = done {
        log::warn("ncl CLI server connection error", json!({"err": error.to_string()}));
    }
}

/// The request, or what to answer instead.
fn request(line: &str) -> Result<RequestFrame, (String, ErrorCode, String)> {
    let bad = |problem: String| ("unknown".into(), ErrorCode::TransportError, format!("bad frame: {problem}"));
    let frame: Value = serde_json::from_str(line).map_err(|error| bad(error.to_string()))?;
    if let (Some(id), Some(_), Value::Array(_)) = (frame["id"].as_str(), frame["command"].as_str(), &frame["args"]) {
        return Err((id.into(), ErrorCode::InvalidArgs, "args must be an object".into()));
    }
    serde_json::from_value(frame).map_err(|_| bad("bad request shape".into()))
}
