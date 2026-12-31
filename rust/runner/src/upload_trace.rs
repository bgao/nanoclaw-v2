//! `/upload-trace`: puts the session's transcript into the user's own private Hugging Face
//! dataset, where the Agent Trace Viewer shows it.
//!
//! The credential gateway adds the user's token to what `curl` sends. It is never seen here,
//! and a refused `whoami` means that there is none.
use crate::provider::Provider;
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use jsrt::json::{parse, stringify};
use jsrt::regex::{Regex, literal};
use nanoclaw_core::mailbox::InboundRecord;
use nanoclaw_core::slash_command::{command_text, slash_command_name};
use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::LazyLock;

/// ts: container/agent-runner/src/upload-trace.ts#isUploadTraceCommand
///
/// The exact name, never a prefix: the host only checks for an admin on `/upload-trace`.
pub fn is_upload_trace_command(message: &InboundRecord) -> bool {
    slash_command_name(&command_text(&message.content)).as_deref() == Some("/upload-trace")
}

/// Whether it worked, and what it printed.
fn curl(args: &[&str], input: &str) -> (bool, String) {
    let run = || {
        let mut child = Command::new("curl")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            // A curl that stops early says why.
            let _ = stdin.write_all(input.as_bytes());
        }
        child.wait_with_output()
    };
    run().map_or((false, String::new()), |out| {
        let text = String::from_utf8_lossy(&out.stdout) + String::from_utf8_lossy(&out.stderr);
        (out.status.success(), text.into_owned())
    })
}

/// `body` is what the gateway answered. It may name the page where the token can be added,
/// which depends on the gateway, so that is the link to show.
fn not_signed_in(body: &str) -> String {
    static PATH: LazyLock<Regex> = LazyLock::new(|| literal(r"([?&]path=)[^&]*", ""));
    let url = parse(body).ok().and_then(|error| {
        let link = |key: &str| error[key].as_str().filter(|url| !url.is_empty()).map(String::from);
        // It comes filled in with the path that failed. Blank, the token goes to the upload too.
        link("secret_url")
            .map(|url| PATH.replace(&url, "$1").into_owned())
            .or_else(|| link("connect_url"))
            .or_else(|| link("manage_url"))
    });
    let add = match url {
        Some(url) => format!("2. Add it to your credential gateway here: {url}"),
        None => "2. Add it to your credential gateway for host huggingface.co".into(),
    };
    format!(
        "Can't upload — no Hugging Face token is available to this agent. To set it up:\n\n1. Create a token with WRITE access at https://huggingface.co/settings/tokens\n   (New token → type \"Write\" → copy it).\n\n{add}\n\nThen run /upload-trace again."
    )
}

/// ts: container/agent-runner/src/upload-trace.ts#uploadTrace
///
/// What to tell the user.
pub fn upload_trace(provider: &dyn Provider) -> String {
    let Some(file) = provider.trace() else { return "No transcript to upload for this session yet.".into() };
    // Without -f, so the gateway's explanation is kept.
    let (_, out) = curl(&["-s", "-w", "\n%{http_code}", "https://huggingface.co/api/whoami-v2"], "");
    let (body, status) = out.rsplit_once('\n').unwrap_or(("", &out));
    if status.trim() != "200" {
        return not_signed_in(body);
    }
    let who = parse(body).unwrap_or_default();
    let Some(user) = who["name"].as_str().filter(|name| !name.is_empty()) else {
        return "Could not resolve your Hugging Face username.".into();
    };
    let repo = format!("{user}/nanoclaw-traces");
    // Fails when it exists already.
    let dataset = stringify(&jsrt::json!({ "type": "dataset", "name": "nanoclaw-traces", "private": true }));
    let create = "https://huggingface.co/api/repos/create";
    curl(&["-sf", "-X", "POST", create, "-H", "Content-Type: application/json", "-d", &dataset], "");

    let Ok(content) = std::fs::read(&file) else { return "No transcript to upload for this session yet.".into() };
    let path = format!("sessions/{}", file.file_name().unwrap_or_default().to_string_lossy());
    let header = jsrt::json!({ "key": "header", "value": { "summary": "add session trace" } });
    let content = BASE64_STANDARD.encode(content);
    let upload = jsrt::json!({ "key": "file", "value": { "path": path, "encoding": "base64", "content": content } });
    let commit = format!("https://huggingface.co/api/datasets/{repo}/commit/main");
    let (is_uploaded, _) = curl(
        &["-sf", "-X", "POST", &commit, "-H", "Content-Type: application/x-ndjson", "--data-binary", "@-"],
        &format!("{}\n{}\n", stringify(&header), stringify(&upload)),
    );
    if !is_uploaded {
        return "Upload to Hugging Face failed (the transcript may be too large for an inline commit).".into();
    }
    format!("Uploaded → https://huggingface.co/datasets/{repo}/blob/main/{path}")
}
