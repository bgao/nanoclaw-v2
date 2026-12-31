use anyhow::{Result, bail};
use jsrt::{Map, Value};
use std::collections::HashMap;

#[derive(Debug, Default)]
pub struct ParsedArgv {
    pub command: String,
    pub args: Map<String, Value>,
    pub json: bool,
    pub stdin_json: bool,
}

/// ts: src/cli/parse-argv.ts#parseArgv
pub fn parse_argv(argv: &[String]) -> ParsedArgv {
    let mut out = ParsedArgv::default();
    let mut positional = Vec::new();
    let mut rest = argv.iter().peekable();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--json" => out.json = true,
            "--stdin-json" => out.stdin_json = true,
            _ => match arg.strip_prefix("--") {
                Some(key) => {
                    let value = rest.next_if(|next| !next.starts_with("--"));
                    out.args.insert(key.into(), value.map_or(Value::Bool(true), |v| v.as_str().into()));
                }
                None => positional.push(arg.as_str()),
            },
        }
    }
    // Join all positionals with dashes to form the command name.
    // If the full name isn't a command, the dispatcher will try trimming
    // the last segment and using it as the target ID (e.g. `groups get abc`
    // is command "groups-get", id "abc").
    out.command = positional.join("-");
    out
}

/// ts: src/cli/args.ts#normalizeArgs
///
/// Canonical CLI arg keys: `--agent-group-id` and `--agent_group_id` are the
/// same flag. Dispatch canonicalizes once, before the group-scope auto-fill
/// and the guard, so the guard decides on exactly the keys and values the
/// handler will read.
pub fn normalize_args(raw: &Value) -> Result<Map<String, Value>> {
    let Some(raw) = raw.as_object() else { bail!("args must be an object") };
    let mut out = Map::new();
    let mut seen: HashMap<String, &str> = HashMap::new();
    for (key, value) in raw {
        let canonical = key.replace('-', "_");
        if canonical == "__proto__" {
            bail!("flag --{key} is not allowed");
        }
        // Two spellings of one flag must agree; never let key order pick one.
        // (Frames queued for approval by older hosts can carry both, equal.)
        if let Some(prior) = seen.get(&canonical) {
            let is_same = match (out.get(&canonical), value) {
                // 1 and 1.0 are one number.
                (Some(Value::Number(prior)), Value::Number(value)) => prior.as_f64() == value.as_f64(),
                (_, Value::Object(_) | Value::Array(_)) => false,
                (prior, value) => prior == Some(value),
            };
            if !is_same {
                bail!("--{prior} and --{key} are the same flag; pass it once");
            }
        }
        seen.insert(canonical.clone(), key);
        out.insert(canonical, value.clone());
    }
    Ok(out)
}
