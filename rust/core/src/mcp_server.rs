//! MCP server settings, checked where they come in: from `ncl`, an agent, or a template.
use anyhow::{Result, bail};
use jsrt::regex::{Regex, literal, test};
use jsrt::{Map, Value, json, string};
use std::sync::LazyLock;
use url::{Host, Url};

/// ts: src/container-config.ts#mcpServerPluginOwner
///
/// The plugin a stored server came with. Such a server is changed only with its plugin.
pub fn plugin_owner(server: &Value) -> Option<&str> {
    server["plugin"].as_str().filter(|name| !name.is_empty())
}

/// ts: src/container-config.ts#validateMcpServerName
///
/// Names end up in the configuration files of providers, which have a syntax of their own.
pub fn validate_name(name: &str) -> Result<()> {
    let is_valid = (1..=64).contains(&name.len())
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        // In the TypeScript runner this one would set an object's prototype.
        && name != "__proto__";
    if !is_valid {
        bail!(r#"server name must be 1-64 characters of letters, digits, "_" or "-""#);
    }
    Ok(())
}

/// ts: src/container-config.ts#parseMcpServerConfig
/// The settings to store, or what is wrong with them.
pub fn parse(input: &Map<String, Value>) -> Result<Map<String, Value>> {
    let text = |key: &str| input.get(key).and_then(Value::as_str).filter(|text| !string::trim(text).is_empty());
    let (command, url) = (text("command"), text("url").map(string::trim));

    // Without a type, what is given decides.
    match input.get("type") {
        None => {}
        Some(kind) => match kind.as_str() {
            Some("sse") => bail!(r#"unsupported transport "sse""#),
            Some("stdio") if command.is_none() => bail!(r#"type "stdio" requires command"#),
            Some("http" | "streamable-http") if url.is_none() => bail!(r#"type "http" requires url"#),
            Some("stdio" | "http" | "streamable-http") => {}
            _ => bail!(r#"type must be "stdio", "http", or "streamable-http""#),
        },
    }
    let instructions = input.get("instructions");
    if instructions.is_some_and(|instructions| !instructions.is_string()) {
        bail!("MCP instructions must be a string");
    }

    let mut out = Map::new();
    match (command, url) {
        (Some(_), Some(_)) | (None, None) => bail!("Provide exactly one of command or url"),
        (None, Some(url)) => {
            if ["args", "env", "cwd"].iter().any(|key| input.contains_key(*key)) {
                bail!("args, env, and cwd are only valid with command");
            }
            check_url(url)?;
            out.insert("type".into(), "http".into());
            out.insert("url".into(), url.into());
            out.extend(string_record(input, "headers")?.map(|headers| ("headers".into(), headers.into())));
        }
        (Some(command), None) => {
            if input.contains_key("headers") {
                bail!("headers is only valid with url");
            }
            let args = input.get("args").filter(|args| !args.is_null()).cloned().unwrap_or_else(|| jsrt::json!([]));
            if !args.as_array().is_some_and(|args| args.iter().all(Value::is_string)) {
                bail!("args must be a JSON array of strings");
            }
            let env = string_record(input, "env")?.unwrap_or_default();
            if let Some(key) = env.keys().find(|key| !is_env_name(key)) {
                bail!("env key {} must be a valid environment variable name", json::quote(key));
            }
            out.insert("command".into(), command.into());
            out.insert("args".into(), args);
            out.insert("env".into(), env.into());
            out.extend(
                input.get("cwd").map(|cwd| Ok::<_, anyhow::Error>(("cwd".into(), parse_cwd(cwd)?))).transpose()?,
            );
        }
    }
    out.extend(instructions.map(|text| ("instructions".into(), text.clone())));
    Ok(out)
}

/// Whether a query key names a credential. Matched as whole words, so `author` is not `auth`,
/// while `authToken` and `x-auth` are.
fn names_secret(key: &str) -> bool {
    static CAMEL: LazyLock<Regex> = LazyLock::new(|| literal(r"([a-z0-9])([A-Z])", "g"));
    static SECRET: LazyLock<Regex> = LazyLock::new(|| {
        literal(
            r"(^|[_.-])(o?auth(orization)?|(auth|access|api|session|id)?[_-]?token|secret|passw(or)?d|pwd|api[_-]?key|private[_-]?key|credentials?|bearer|jwt|sig(nature)?)([_.-]|$)",
            "i",
        )
    });
    test(&SECRET, &CAMEL.replace_all(key, "${1}_${2}"))
}

/// The URL is stored, and shown when an admin is asked, so it must hold no secret. Those come
/// from the credential gateway.
fn check_url(url: &str) -> Result<()> {
    let Ok(url) = Url::parse(url) else { bail!("url must be a valid HTTP(S) URL") };
    let is_local = match url.host() {
        Some(Host::Domain(name)) => matches!(name, "localhost" | "host.docker.internal"),
        Some(Host::Ipv4(ip)) => ip == std::net::Ipv4Addr::LOCALHOST,
        Some(Host::Ipv6(ip)) => ip == std::net::Ipv6Addr::LOCALHOST,
        None => false,
    };
    if url.scheme() != "https" && !(url.scheme() == "http" && is_local) {
        bail!("url must use HTTPS (plain HTTP is allowed only for localhost and host.docker.internal)");
    }
    if !url.username().is_empty()
        || url.password().is_some_and(|password| !password.is_empty())
        || url.fragment().is_some_and(|fragment| !fragment.is_empty())
    {
        bail!("url must not contain credentials or fragments; use the credential gateway");
    }
    if let Some((key, _)) = url.query_pairs().find(|(key, _)| names_secret(key)) {
        bail!(r#"url query parameter "{key}" looks like a credential; use the credential gateway"#);
    }
    Ok(())
}

fn is_env_name(key: &str) -> bool {
    !key.starts_with(|c: char| c.is_ascii_digit())
        && !key.is_empty()
        && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn string_record(input: &Map<String, Value>, key: &str) -> Result<Option<Map<String, Value>>> {
    let Some(value) = input.get(key) else { return Ok(None) };
    match value.as_object().filter(|record| record.values().all(Value::is_string)) {
        Some(record) => Ok(Some(record.clone())),
        None => bail!("{key} must be a JSON object with string values"),
    }
}

/// A folder of the plugin, or in its data folder. It must not lead out of there.
fn parse_cwd(cwd: &Value) -> Result<Value> {
    let rest = cwd.as_str().and_then(|text| {
        let under = |root: &str| match text.strip_prefix(root)? {
            "" => Some(""),
            rest => rest.strip_prefix('/'),
        };
        text.strip_prefix("./").or_else(|| under("${PLUGIN_ROOT}")).or_else(|| under("${PLUGIN_DATA}"))
    });
    let Some(rest) = rest else { bail!("cwd must be ./path, ${{PLUGIN_ROOT}}[/path], or ${{PLUGIN_DATA}}[/path]") };
    let leads_out = !rest.is_empty() && rest.split('/').any(|part| part.is_empty() || part == "..");
    if leads_out || rest.contains("${") || rest.contains('\\') {
        bail!("cwd escapes the plugin root");
    }
    Ok(cwd.clone())
}
