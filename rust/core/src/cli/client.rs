//! The host-side transport: one request per connection over a Unix socket, one JSON object per line.
use super::RequestFrame;
use crate::install_slug;
use anyhow::{Result, anyhow, bail};
use jsrt::Value;
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;

/// ts: src/cli/socket-client.ts#SocketTransport
///
/// Waits as long as the host takes: a command held for approval can take minutes.
pub fn send_frame(socket: &Path, request: &RequestFrame) -> Result<Value> {
    let connect_error = |error: std::io::Error| {
        let code = match error.kind() {
            ErrorKind::NotFound => "ENOENT",
            ErrorKind::ConnectionRefused => "ECONNREFUSED",
            ErrorKind::PermissionDenied => "EACCES",
            _ => return anyhow!("connect {error} {}", socket.display()),
        };
        anyhow!("connect {code} {}", socket.display())
    };
    let mut stream = UnixStream::connect(socket).map_err(connect_error)?;
    stream.write_all((serde_json::to_string(request)? + "\n").as_bytes())?;
    let mut line = Vec::new();
    BufReader::new(&stream).read_until(b'\n', &mut line)?;
    if line.pop() != Some(b'\n') {
        bail!("host closed connection before sending response");
    }
    jsrt::json::parse(&String::from_utf8_lossy(&line)).map_err(|e| anyhow!("malformed response from host: {e}"))
}

/// ts: src/cli/transport-errors.ts#formatTransportError
///
/// `project_root` is where the per-install service names and the nohup launcher come from.
pub fn format_transport_error(message: &str, project_root: &Path) -> Result<String> {
    if !message.contains("ENOENT") && !message.contains("ECONNREFUSED") {
        return Ok(format!("ncl: transport error: {message}\n"));
    }
    Ok([
        format!("ncl: cannot reach NanoClaw host ({message})."),
        "Is the host running? Start it with: pnpm run dev".into(),
        "Or, if installed as a service:".into(),
        format!("  macOS:  launchctl kickstart -k gui/$(id -u)/{}", install_slug::launchd_label(project_root)?),
        format!("  Linux:  systemctl --user restart {}", install_slug::systemd_unit(project_root)?),
        format!("  Linux without systemd (e.g. WSL):  bash start-nanoclaw.sh (from {})", project_root.display()),
        String::new(),
    ]
    .join("\n"))
}
