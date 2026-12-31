//! `ncl`, NanoClaw's admin command line.
//!
//! ```text
//! ncl <resource> <verb> [target] [--key value ...] [--stdin-json] [--json]
//! ```
//!
//! Run from the project root: the host's socket is `data/ncl.sock` there.
//! Exits 0 when the host said ok, 1 when it reported an error, and 2 when the
//! command never got an answer.
use anyhow::Result;
use jsrt::Value;
use nanoclaw_core::cli::{
    FormatMode, RequestFrame, StdinJsonInputError, format_response, format_transport_error, parse_argv,
    read_stdin_json_args, send_frame,
};
use nanoclaw_core::config::Config;
use nanoclaw_core::id::random_uuid;
use std::io::{IsTerminal, Write};
use std::process::ExitCode;

const USAGE: &str = "\
Usage: ncl <resource> <verb> [target] [--key value ...] [--stdin-json] [--json]

  --stdin-json  Read one bounded JSON object from stdin and merge it with argv flags.

Run `ncl help` to list available resources and commands.
";

fn main() -> ExitCode {
    match run() {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            eprintln!("ncl: unexpected error: {error}");
            ExitCode::from(2)
        }
    }
}

fn run() -> Result<u8> {
    let argv: Vec<String> = std::env::args_os().skip(1).map(|arg| arg.to_string_lossy().into_owned()).collect();
    if matches!(argv.first().map(String::as_str), None | Some("--help" | "-h")) {
        print(USAGE)?;
        return Ok(0);
    }
    let parsed = parse_argv(&argv);
    if parsed.command.is_empty() {
        eprintln!("ncl: missing command");
        print(USAGE)?;
        return Ok(2);
    }

    // Stdin is only a client-side encoding for args. The host receives the
    // same request frame it would receive if every value came from argv.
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

    let config = Config::load()?;
    let request = RequestFrame { id: random_uuid(), command: parsed.command, args };
    let response = match send_frame(&config.data_dir().join("ncl.sock"), &request) {
        Ok(response) => response,
        Err(error) => {
            eprint!("{}", format_transport_error(&error.to_string(), config.root())?);
            return Ok(2);
        }
    };
    let ok = jsrt::json::truthy(&response["ok"]);
    let mode = if parsed.json { FormatMode::Json } else { FormatMode::Human };
    match response.get("human").and_then(Value::as_str).filter(|_| ok && !parsed.json) {
        // The host's own rendering is printed as it is.
        Some(human) => print(&format!("{human}\n"))?,
        None => print(&format_response(&response, mode, &config.timezone()))?,
    }
    Ok(if ok { 0 } else { 1 })
}

fn print(text: &str) -> std::io::Result<()> {
    let mut out = std::io::stdout().lock();
    out.write_all(text.as_bytes())?;
    out.flush()
}
