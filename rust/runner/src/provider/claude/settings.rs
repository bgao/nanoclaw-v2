//! The memory hook in Claude Code's `settings.json`.
use crate::memory::{HOOK_SOURCES, MemoryHook};
use anyhow::{Context, Result, bail};
use jsrt::{Map, Value, json};
use nanoclaw_core::id::random_uuid;
use std::fs::OpenOptions;
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

/// Claude Code's own default. With any named style it adds a message to every request, and the
/// conversation is then not read back from the prompt cache.
const OUTPUT_STYLE: &str = "default";

/// Never lets a bad `settings.json` stop the session: Claude Code skips one too.
pub fn write_memory_hook(file: &Path, hook: &MemoryHook) {
    if let Err(error) = update(file, hook) {
        eprintln!("[claude] Not registering the memory hook: {error}");
    }
}

fn update(file: &Path, hook: &MemoryHook) -> Result<()> {
    std::fs::create_dir_all(file.parent().context("settings.json has no folder")?)?;
    let text = read(file)?;
    let settings = text.as_deref().map(json::parse).transpose()?.unwrap_or_else(|| Map::new().into());
    let Value::Object(mut settings) = settings else { bail!("{} must contain a JSON object", file.display()) };

    let hooks = settings.entry("hooks").or_insert_with(|| jsrt::json!({}));
    let Some(hooks) = hooks.as_object_mut() else { bail!("{} hooks must be a JSON object", file.display()) };
    let starts = hooks.entry("SessionStart").or_insert_with(|| jsrt::json!([]));
    let Some(starts) = starts.as_array_mut() else {
        bail!("{} hooks.SessionStart must be an array", file.display());
    };
    let is_ours = |entry: &Value| {
        let command = entry["command"].as_str();
        command.is_some_and(|command| command == hook.command || hook.replaces.iter().any(|old| old == command))
    };
    starts.retain_mut(|start| {
        let Some(commands) = start.get_mut("hooks").and_then(Value::as_array_mut) else { return true };
        commands.retain(|command| !is_ours(command));
        !commands.is_empty()
    });
    starts.push(jsrt::json!({
        "matcher": HOOK_SOURCES.join("|"),
        "hooks": [{ "type": "command", "command": hook.command, "timeout": 10 }],
    }));

    // Only when the user has not chosen one.
    if !settings.contains_key("outputStyle") {
        settings.shift_insert(0, "outputStyle".into(), OUTPUT_STYLE.into());
    }
    let next = json::stringify_pretty(&Value::Object(settings), 2) + "\n";
    if text.as_deref() != Some(&next) {
        replace(file, &next)?;
    }
    Ok(())
}

/// The file is in a folder the agent can write to, so it can be anything. A symlink is not
/// followed, and a FIFO, which would block for ever, is not read.
fn read(file: &Path) -> Result<Option<String>> {
    let opened = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(file);
    let mut opened = match opened {
        Ok(opened) => opened,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) if error.raw_os_error() != Some(libc::ELOOP) => return Err(error.into()),
        Err(_) => return refuse(file),
    };
    if !opened.metadata()?.is_file() {
        return refuse(file);
    }
    let mut bytes = Vec::new();
    opened.read_to_end(&mut bytes)?;
    Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
}

fn refuse(file: &Path) -> Result<Option<String>> {
    bail!("{} is not a regular file. Remove it so it can be recreated.", file.display())
}

/// Written beside it and moved over the name, so nobody reads half a file and no link is followed.
fn replace(file: &Path, content: &str) -> Result<()> {
    let temporary = file.with_extension(format!("json.{}.tmp", random_uuid()));
    let written = std::fs::File::create_new(&temporary)
        .and_then(|mut to| to.write_all(content.as_bytes()))
        .and_then(|()| std::fs::rename(&temporary, file));
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    Ok(written?)
}
