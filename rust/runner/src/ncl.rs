//! `ncl` inside the container: the same commands as on the host, sent through the mailbox.
//!
//! Exits 0 when the host said ok, 1 when it reported an error, and 2 when the command never
//! got an answer.
use crate::mailbox::{Mailbox, draft};
use crate::paths;
use crate::session::reply_route;
use anyhow::Result;
use jsrt::json::{parse, stringify_pretty, to_text, truthy};
use jsrt::{Map, Value, string};
use nanoclaw_core::cli::{StdinJsonInputError, localize_iso_timestamps, parse_argv, read_stdin_json_args};
use nanoclaw_core::mailbox::ProcessingStatus;
use std::io::{IsTerminal, Write};
use std::time::{Duration, Instant};

const USAGE: &str = "\
Usage: ncl <command> [--key value ...] [--stdin-json] [--json]

  --stdin-json  Read one bounded JSON object from stdin and merge it with argv flags.

Run `ncl help` to list available commands.
";
const TIMEOUT: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_millis(500);

pub fn run(argv: &[String]) -> Result<u8> {
    let mut out = std::io::stdout().lock();
    if matches!(argv.first().map(String::as_str), None | Some("--help" | "-h")) {
        out.write_all(USAGE.as_bytes())?;
        return Ok(0);
    }
    let parsed = parse_argv(argv);
    if parsed.command.is_empty() {
        eprintln!("ncl: missing command");
        out.write_all(USAGE.as_bytes())?;
        return Ok(2);
    }
    let mut args = parsed.args;
    if parsed.stdin_json {
        let stdin = std::io::stdin();
        if stdin.is_terminal() {
            // Reading a TTY would silently block until the user types Ctrl-D.
            eprintln!("ncl: --stdin-json requires piped stdin (e.g. `echo {{...}} | ncl ...`)");
            return Ok(2);
        }
        args = match read_stdin_json_args(stdin.lock(), &args) {
            Err(error) if error.is::<StdinJsonInputError>() => {
                eprintln!("ncl: {error}");
                return Ok(2);
            }
            result => result?,
        };
    }

    crate::mailbox::check_session_context(&paths::session_context())?;
    let Some(response) = ask(&Mailbox::in_dir(&paths::workspace()), &parsed.command, args)? else {
        eprintln!("ncl: command timed out after 30s");
        return Ok(2);
    };
    let ok = truthy(&response["ok"]);
    if parsed.json {
        writeln!(out, "{}", stringify_pretty(&response, 2))?;
        return Ok(0);
    }
    if !ok {
        let error = &response["error"];
        eprintln!("error ({}): {}", to_text(&error["code"]), to_text(&error["message"]));
        return Ok(1);
    }
    match response["human"].as_str() {
        // The host's own rendering is printed as it is.
        Some(human) => writeln!(out, "{human}")?,
        None => out.write_all(render(&response["data"], &crate::clock::Clock::from_env().timezone).as_bytes())?,
    }
    Ok(0)
}

fn ask(mailbox: &Mailbox, command: &str, args: Map<String, Value>) -> Result<Option<Value>> {
    let id = nanoclaw_core::id::stamped("cli");
    // The host checks it and takes the caller's thread from it. Without one, only that is lost.
    let in_reply_to = reply_route(mailbox).ok().flatten().and_then(|route| route.in_reply_to);
    let content = jsrt::json!({
        "action": "cli_request",
        "requestId": id,
        "command": command,
        "args": args,
        "inReplyTo": in_reply_to,
    });
    let commits = mailbox.host_commits();
    mailbox.write_message_out(&draft(id.clone(), "system", &content))?;
    let started = Instant::now();
    while started.elapsed() < TIMEOUT {
        if let Some(row) = mailbox.find_cli_response(&id)? {
            mailbox.mark([&row.id], ProcessingStatus::Completed)?;
            return Ok(Some(parse(&row.content)?["frame"].take()));
        }
        commits.wait(POLL);
    }
    Ok(None)
}

/// Records become a table, anything else JSON.
fn render(data: &Value, timezone: &str) -> String {
    let data = localize_iso_timestamps(data, timezone);
    let json = || stringify_pretty(&data, 2) + "\n";
    let is_flat = |record: &&Map<String, Value>| !record.values().any(|v| v.is_object() || v.is_array());
    let Some(items) = data.as_array().filter(|items| !items.is_empty()) else { return json() };
    let rows: Vec<&Map<String, Value>> = items.iter().filter_map(Value::as_object).filter(is_flat).collect();
    if rows.len() < items.len() {
        return json();
    }
    let keys: Vec<&String> = rows[0].keys().collect();
    let cell = |row: &Map<String, Value>, key: &str| {
        row.get(key).filter(|value| !value.is_null()).map_or_else(String::new, to_text)
    };
    let widths: Vec<usize> = keys
        .iter()
        .map(|key| rows.iter().map(|row| string::len(&cell(row, key))).fold(string::len(key), usize::max))
        .collect();
    let line = |cells: Vec<String>| {
        let cells: Vec<String> =
            cells.iter().zip(&widths).map(|(cell, width)| string::pad_end(cell, *width, ' ')).collect();
        cells.join("  ") + "\n"
    };
    let mut text = line(keys.iter().map(|key| key.to_string()).collect());
    text += &line(widths.iter().map(|width| "-".repeat(*width)).collect());
    text.extend(rows.iter().map(|row| line(keys.iter().map(|key| cell(row, key)).collect())));
    text
}
