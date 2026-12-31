//! Colored single-line logs: debug and info on stdout, the rest on stderr.
use jsrt::{Value, json};
use std::io::Write;
use std::sync::LazyLock;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Debug,
    Info,
    Warn,
    Error,
    Fatal,
}

const KEY_COLOR: &str = "\x1b[35m";
const MSG_COLOR: &str = "\x1b[36m";
const RESET: &str = "\x1b[39m";
const FULL_RESET: &str = "\x1b[0m";

impl Level {
    fn tag(self) -> String {
        let (name, color, reset) = match self {
            Level::Debug => ("DEBUG", "\x1b[34m", RESET),
            Level::Info => ("INFO", "\x1b[32m", RESET),
            Level::Warn => ("WARN", "\x1b[33m", RESET),
            Level::Error => ("ERROR", "\x1b[31m", RESET),
            Level::Fatal => ("FATAL", "\x1b[41m\x1b[37m", FULL_RESET),
        };
        format!("{color}{name}{reset}")
    }
}

static THRESHOLD: LazyLock<Level> = LazyLock::new(|| match std::env::var("LOG_LEVEL").as_deref() {
    Ok("debug") => Level::Debug,
    Ok("warn") => Level::Warn,
    Ok("error") => Level::Error,
    Ok("fatal") => Level::Fatal,
    _ => Level::Info,
});

/// One log line, in color: `[time] LEVEL message key=value`.
pub fn line(level: Level, time: &str, message: &str, data: &Value) -> String {
    let mut out = format!("[{time}] {} {MSG_COLOR}{message}{RESET}", level.tag());
    for (key, value) in data.as_object().into_iter().flatten() {
        out.push_str(&format!(" {KEY_COLOR}{key}{RESET}={}", jsrt::json::stringify(value)));
    }
    out
}

/// ts: src/log.ts#log
pub fn emit(level: Level, message: &str, data: Value) {
    if level < *THRESHOLD {
        return;
    }
    let text = line(level, &chrono::Local::now().format("%H:%M:%S%.3f").to_string(), message, &data) + "\n";
    // Logging must never fail the caller, so a closed stream is ignored.
    let _ = if level >= Level::Warn {
        std::io::stderr().write_all(text.as_bytes())
    } else {
        std::io::stdout().write_all(text.as_bytes())
    };
}

pub fn debug(message: &str, data: Value) {
    emit(Level::Debug, message, data);
}
pub fn info(message: &str, data: Value) {
    emit(Level::Info, message, data);
}
pub fn warn(message: &str, data: Value) {
    emit(Level::Warn, message, data);
}
pub fn error(message: &str, data: Value) {
    emit(Level::Error, message, data);
}
pub fn fatal(message: &str, data: Value) {
    emit(Level::Fatal, message, data);
}

/// An error as log data, with its causes.
pub fn err(error: &anyhow::Error) -> Value {
    json!(format!("{error:#}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    // verifies: src/log.ts#log
    #[test]
    fn a_line_has_time_level_message_and_data() {
        let text = line(Level::Warn, "01:02:03.004", "Slow", &json!({"id": "a", "n": 1.0}));
        assert_eq!(
            text,
            "[01:02:03.004] \x1b[33mWARN\x1b[39m \x1b[36mSlow\x1b[39m \x1b[35mid\x1b[39m=\"a\" \x1b[35mn\x1b[39m=1"
        );
    }
}
