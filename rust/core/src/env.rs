use crate::log;
use jsrt::{json, string::trim};
use std::collections::HashMap;
use std::path::Path;

/// ts: src/env.ts#readEnvFile
///
/// Parse the .env file and return values for the requested keys.
/// Does NOT load anything into the process environment: callers decide what to
/// do with the values. This keeps secrets from leaking to child processes.
pub fn read_env_file(keys: &[&str], project_root: &Path) -> HashMap<String, String> {
    let content = match std::fs::read(project_root.join(".env")) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(error) => {
            log::debug(".env file not found, using defaults", json!({ "err": error.to_string() }));
            return HashMap::new();
        }
    };
    let mut result = HashMap::new();
    for line in content.split('\n').map(trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else { continue };
        let key = trim(key);
        if !keys.contains(&key) {
            continue;
        }
        let mut value = trim(value);
        for quote in ['"', '\''] {
            if let Some(inner) = value.strip_prefix(quote).and_then(|v| v.strip_suffix(quote)) {
                value = inner;
                break;
            }
        }
        if !value.is_empty() {
            result.insert(key.to_string(), value.to_string());
        }
    }
    result
}

/// ts: src/env.ts#envValue
///
/// Read one key from the .env file. Same parser, same rules as `read_env_file`.
pub fn env_value(key: &str, project_root: &Path) -> Option<String> {
    read_env_file(&[key], project_root).remove(key)
}
