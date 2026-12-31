use jsrt::{Map, Value, string};
use std::collections::HashMap;
use std::io::Read;

/// ts: src/cli/stdin-json.ts#MAX_STDIN_JSON_BYTES
///
/// Maximum structured CLI input accepted from stdin (64 KiB, measured as UTF-8 bytes).
pub const MAX_STDIN_JSON_BYTES: usize = 64 * 1024;

/// ts: src/cli/stdin-json.ts#StdinJsonInputError
///
/// Expected validation failure caused by the contents of `--stdin-json`.
#[derive(Debug, PartialEq, Eq)]
pub struct StdinJsonInputError(pub String);

impl std::fmt::Display for StdinJsonInputError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for StdinJsonInputError {}

fn refuse<T>(message: impl Into<String>) -> anyhow::Result<T> {
    Err(StdinJsonInputError(message.into()).into())
}

/// ts: src/cli/stdin-json.ts#readStdinJsonArgs
///
/// Read one bounded JSON object from stdin and merge it with argv-derived args.
/// A key may come from exactly one source so shell-visible flags cannot be
/// silently replaced by piped data. An oversized or endless pipe is refused
/// without being read to the end.
pub fn read_stdin_json_args(input: impl Read, argv: &Map<String, Value>) -> anyhow::Result<Map<String, Value>> {
    let mut bytes = Vec::new();
    input.take(MAX_STDIN_JSON_BYTES as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > MAX_STDIN_JSON_BYTES {
        return refuse(format!("--stdin-json input exceeds {MAX_STDIN_JSON_BYTES} bytes"));
    }
    let source = String::from_utf8_lossy(&bytes);
    if string::trim(&source).is_empty() {
        return refuse("--stdin-json input is empty");
    }
    let stdin = match jsrt::json::parse(&source) {
        Err(_) => return refuse("--stdin-json input is not valid JSON"),
        Ok(Value::Object(map)) => map,
        Ok(_) => return refuse("--stdin-json input must be one JSON object"),
    };
    refuse_key_conflicts(&stdin, argv)?;
    let mut merged = argv.clone();
    merged.extend(stdin);
    Ok(merged)
}

/// Reject any stdin key that could collide with another arg after the merge.
///
/// Command parsers normalize `-` to `_` in arg keys, so `group-id` and `group_id` are
/// the same argument downstream. Two keys that are distinct here but identical after
/// normalization would silently overwrite each other past this point, so every such
/// alias is a hard conflict, whether the pair is stdin-vs-argv or two stdin keys.
fn refuse_key_conflicts(stdin: &Map<String, Value>, argv: &Map<String, Value>) -> anyhow::Result<()> {
    let canonical = |key: &str| key.replace('-', "_");
    let mut from_argv: HashMap<String, &str> = HashMap::new();
    for key in argv.keys() {
        from_argv.entry(canonical(key)).or_insert(key);
    }
    let mut from_stdin: HashMap<String, &str> = HashMap::new();
    for key in stdin.keys() {
        // The TypeScript side of the wire may still read these args.
        if key == "__proto__" {
            return refuse("--stdin-json key \"__proto__\" is not allowed");
        }
        if argv.contains_key(key) {
            return refuse(format!("--stdin-json key \"{key}\" is also supplied on argv"));
        }
        if let Some(other) = from_argv.get(&canonical(key)) {
            return refuse(format!(
                "--stdin-json key \"{key}\" conflicts with argv key \"{other}\" after CLI key normalization"
            ));
        }
        if let Some(prior) = from_stdin.insert(canonical(key), key) {
            return refuse(format!("--stdin-json keys \"{prior}\" and \"{key}\" conflict after CLI key normalization"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(input: &str, argv: Value) -> Result<Value, String> {
        let argv = argv.as_object().unwrap().clone();
        read_stdin_json_args(input.as_bytes(), &argv).map(Value::Object).map_err(|e| {
            assert!(e.downcast_ref::<StdinJsonInputError>().is_some());
            e.to_string()
        })
    }

    // verifies: src/cli/stdin-json.ts#{readStdinJsonArgs,StdinJsonInputError}
    #[test]
    fn stdin_is_bounded_and_never_overrides_argv() {
        use jsrt::json;
        assert_eq!(read(r#"{"b":2}"#, json!({"a": 1})), Ok(json!({"a": 1, "b": 2})));
        assert_eq!(read(" \n", json!({})).unwrap_err(), "--stdin-json input is empty");
        assert_eq!(read("{", json!({})).unwrap_err(), "--stdin-json input is not valid JSON");
        assert_eq!(read("[1]", json!({})).unwrap_err(), "--stdin-json input must be one JSON object");
        assert_eq!(read(r#"{"a":2}"#, json!({"a": 1})).unwrap_err(), "--stdin-json key \"a\" is also supplied on argv");
        assert!(read(r#"{"a-b":2}"#, json!({"a_b": 1})).unwrap_err().contains("conflicts with argv key \"a_b\""));
        assert!(read(r#"{"a-b":2,"a_b":1}"#, json!({})).unwrap_err().contains("keys \"a-b\" and \"a_b\" conflict"));
        assert!(read(r#"{"__proto__":2}"#, json!({})).unwrap_err().contains("is not allowed"));
        // The limit counts bytes, so 2-byte characters reach it at half the length.
        let long = format!("{{\"a\":\"{}\"}}", "ש".repeat(MAX_STDIN_JSON_BYTES / 2));
        assert_eq!(read(&long, json!({})).unwrap_err(), "--stdin-json input exceeds 65536 bytes");
    }
}
