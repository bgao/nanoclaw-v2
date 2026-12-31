use jsrt::probe::Probe;
use jsrt::{Value, date, json};
use nanoclaw_core::cli::{self, FormatMode};
use nanoclaw_core::config::Config;

pub fn register(p: &mut Probe) {
    p.call("src/cli/parse-argv.ts#parseArgv", |a| {
        let parsed = cli::parse_argv(&a.parse::<Vec<String>>(0)?);
        Ok(json!({
            "command": parsed.command, "args": parsed.args, "json": parsed.json, "stdinJson": parsed.stdin_json,
        }))
    });
    p.call("src/cli/args.ts#normalizeArgs", |a| Ok(Value::Object(cli::normalize_args(&a.value(0))?)));
    p.call("src/cli/help-render.ts#flagName", |a| {
        Ok(json!(cli::flag_name(a.value(0)["name"].as_str().unwrap_or_default())))
    });
    p.call("src/cli/help-render.ts#summaryLine", |a| Ok(json!(cli::summary_line(&a.text(0)?))));
    p.call("src/cli/help-render.ts#indent", |a| Ok(json!(cli::indent(&a.text(0)?, &a.text(1)?))));
    p.call("src/cli/format-tasks.ts#formatTasksTable", |a| {
        let now = a.get(1).and_then(Value::as_i64).unwrap_or_else(date::now);
        Ok(json!(cli::format_tasks_table(&a.parse::<Vec<Value>>(0)?, now)))
    });
    p.call("src/cli/format.ts#localizeIsoTimestamps", |a| {
        Ok(cli::localize_iso_timestamps(&a.value(0), &Config::load()?.timezone()))
    });
    p.call("src/cli/format.ts#formatResponse", |a| {
        let mode = if a.text(1)? == "json" { FormatMode::Json } else { FormatMode::Human };
        Ok(json!(cli::format_response(&a.value(0), mode, &Config::load()?.timezone())))
    });
}
