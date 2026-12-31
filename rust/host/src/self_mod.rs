//! An agent's changes to its own container: packages to install and MCP servers to use.
use crate::approvals::Request;
use crate::db::container_configs::JsonColumn;
use crate::db::sessions::Session;
use crate::host::Host;
use anyhow::{Context, Result};
use jsrt::regex::{self, Regex};
use jsrt::{Map, Value, json};
use nanoclaw_core::card_text::{escape_invisibles, quote_for_card};
use nanoclaw_core::{id, log, mcp_server};
use sha2::{Digest, Sha256};
use std::rc::Rc;
use std::sync::LazyLock;

const MAX_PACKAGES: usize = 20;
const MAX_MCP_ARGS: usize = 32;
const MAX_MCP_ENV: usize = 32;
const MAX_MCP_CARD: usize = 1500;
const MAX_MCP_PAYLOAD: usize = 16384;

/// ts: src/modules/self-mod/request.ts#{SECRET_ENV_KEY_RE,SECRET_VALUE_RE}
pub(crate) fn is_secret_name(name: &str) -> bool {
    static NAME: LazyLock<Regex> = LazyLock::new(|| {
        regex::literal(r"(TOKEN|SECRET|PASSW(OR)?D|API_?KEY|APIKEY|CREDENTIAL|PRIVATE_?KEY|AUTH)", "i")
    });
    regex::test(&NAME, name)
}
pub(crate) fn is_secret(value: &str) -> bool {
    static VALUE: LazyLock<Regex> =
        LazyLock::new(|| regex::literal(r"^(sk-|ghp_|github_pat_|xox[a-z]-|AKIA|-----BEGIN )", ""));
    regex::test(&VALUE, value)
}
/// Enough to tell two secrets apart, and no more.
fn redacted(value: &str) -> String {
    let digest = id::hex(&Sha256::digest(value));
    format!("<redacted: {} bytes, sha256 {}>", value.len(), &digest[..8])
}
fn shown(value: &str) -> String {
    if is_secret(value) { redacted(value) } else { value.into() }
}
/// The variables or headers with their secrets redacted.
fn shown_map(values: &Value) -> Value {
    let show = |(name, value): (&String, &Value)| {
        let text = value.as_str().unwrap_or_default();
        let is_hidden = is_secret_name(name) || is_secret(text);
        (name.clone(), json!(if is_hidden { redacted(text) } else { text.into() }))
    };
    Value::Object(values.as_object().into_iter().flatten().map(show).collect())
}

fn names(payload: &Value, manager: &str) -> Vec<String> {
    let names = payload[manager].as_array().into_iter().flatten();
    names.map(|name| name.as_str().map_or_else(|| name.to_string(), String::from)).collect()
}

/// The server that a request describes.
fn server_of(payload: &Value) -> Result<Map<String, Value>> {
    mcp_server::parse(payload.as_object().context("args must be an object")?)
}

/// ts: src/modules/self-mod/request.ts#requestAddMcpServerHold
///
/// What the approver sees of a server: all of it, but no secrets.
fn describe(name: &str, server: &Map<String, Value>) -> Result<String> {
    let line = |key: &str, value: &Value| format!("{key}: {}", escape_invisibles(&jsrt::json::stringify(value)));
    let get = |key: &str| server.get(key).cloned().unwrap_or_default();
    let mut lines = vec![line("name", &json!(name))];
    if server.get("type").is_some_and(|kind| kind == "http") {
        let mut url = url::Url::parse(get("url").as_str().unwrap_or_default())?;
        let path: Vec<String> = url.path().split('/').map(shown).collect();
        let pairs: Vec<(String, String)> = url.query_pairs().into_owned().collect();
        let query = match url.query() {
            Some(_) if pairs.iter().any(|(_, value)| is_secret(value)) => {
                let pairs: Vec<String> = pairs.iter().map(|(key, value)| format!("{key}={}", shown(value))).collect();
                format!("?{}", pairs.join("&"))
            }
            Some(query) if !query.is_empty() => format!("?{query}"),
            _ => String::new(),
        };
        url.set_query(None);
        let origin = url.origin().ascii_serialization();
        lines.push(line("type", &json!("http")));
        lines.push(line("url", &json!(format!("{origin}{}{query}", path.join("/")))));
        if let Some(headers) = server.get("headers") {
            lines.push(line("headers", &shown_map(headers)));
        }
    } else {
        let args = get("args");
        let args: Vec<String> = args.as_array().into_iter().flatten().filter_map(Value::as_str).map(shown).collect();
        lines.push(line("command", &get("command")));
        lines.push(line("args", &json!(args)));
        lines.push(line("env", &shown_map(&get("env"))));
    }
    if let Some(instructions) = server.get("instructions") {
        lines.push(line("instructions", instructions));
    }
    Ok(lines.join("\n"))
}

/// Each check gives an error for the agent, if there is one.
impl Host {
    /// ts: src/modules/self-mod/request.ts#validateInstallPackages
    pub(crate) fn check_packages(&self, payload: &Value, session: &Session) -> Result<Result<(), String>> {
        static APT: LazyLock<Regex> = LazyLock::new(|| regex::literal(r"^[a-z0-9][a-z0-9._+-]*$", ""));
        static NPM: LazyLock<Regex> =
            LazyLock::new(|| regex::literal(r"^(@[a-z0-9][a-z0-9._-]*\/)?[a-z0-9][a-z0-9._-]*$", ""));
        let fail = |why: String| Ok(Err(format!("install_packages failed: {why}")));
        if self.db.agent_group(&session.agent_group_id)?.is_none() {
            return fail("agent group not found.".into());
        }
        let (apt, npm) = (names(payload, "apt"), names(payload, "npm"));
        let count = apt.len() + npm.len();
        if count == 0 {
            return fail("at least one apt or npm package is required.".into());
        }
        if count > MAX_PACKAGES {
            return fail(format!("max {MAX_PACKAGES} packages per request."));
        }
        for (manager, names, allowed) in [("apt", &apt, &APT), ("npm", &npm, &NPM)] {
            if let Some(name) = names.iter().find(|name| !regex::test(allowed, name)) {
                let what = format!("install_packages: invalid {manager} package rejected");
                log::warn(&what, json!({"pkg": name}));
                return fail(format!("invalid {manager} package name \"{name}\"."));
            }
        }
        Ok(Ok(()))
    }

    /// ts: src/modules/self-mod/request.ts#requestInstallPackagesHold
    pub(crate) async fn ask_for_packages(self: &Rc<Self>, payload: &Value, session: &Session) -> Result<()> {
        let Some(group) = self.db.agent_group(&session.agent_group_id)? else { return Ok(()) };
        let (apt, npm) = (names(payload, "apt"), names(payload, "npm"));
        let reason = payload["reason"].as_str().unwrap_or_default();
        let list: Vec<String> = apt
            .iter()
            .map(|name| format!("apt: {name}"))
            .chain(npm.iter().map(|name| format!("npm: {name}")))
            .collect();
        let mut question = format!(
            "Agent {} is attempting to install a package + rebuild container:\n{}",
            quote_for_card(&group.name),
            list.join(", ")
        );
        if !reason.is_empty() {
            question += &format!("\nReason: {}", quote_for_card(reason));
        }
        self.request_approval(Request {
            session,
            agent_name: &group.name,
            action: "install_packages",
            payload: json!({"apt": apt, "npm": npm, "reason": reason}),
            title: "Install Packages Request".into(),
            question,
            approver: None,
        })
        .await
    }

    /// ts: src/modules/self-mod/apply.ts#applyInstallPackages
    pub(crate) async fn install_packages(self: &Rc<Self>, payload: &Value, session: &Session) -> Result<()> {
        let id = &session.agent_group_id;
        let Some(config) = self.db.container_config(id)? else {
            return self.notify_agent(session, "install_packages approved but container config missing.").await;
        };
        for (manager, column, known) in [
            ("apt", JsonColumn::PackagesApt, &config.packages_apt),
            ("npm", JsonColumn::PackagesNpm, &config.packages_npm),
        ] {
            let mut known: Vec<String> = serde_json::from_str(known)?;
            for name in names(payload, manager) {
                if !known.contains(&name) {
                    known.push(name);
                }
            }
            self.db.set_container_config_json(id, column, &json!(known))?;
        }
        let packages = [names(payload, "apt"), names(payload, "npm")].concat().join(", ");
        log::info("Package install approved", json!({"agentGroupId": id}));
        let rebuild = async {
            self.build_group_image(id).await?;
            let note = format!(
                "Packages installed ({packages}) and container rebuilt. Verify the new packages are available \
                 (e.g. run them or check versions) and report the result to the user."
            );
            self.leave_wake_note(session, "appr-note", &note)
        };
        if let Err(error) = rebuild.await {
            let fields = json!({"agentGroupId": id, "err": log::err(&error)});
            log::error("Bundled rebuild failed after install approval", fields);
            let text = format!(
                "Packages added to config ({packages}) but rebuild failed: {error}. Tell the user — an admin will need \
                 to retry the install_packages request or inspect the build logs."
            );
            return self.notify_agent(session, &text).await;
        }
        self.restart_container(&session.id, "rebuild applied");
        log::info("Container rebuild completed (bundled with install)", json!({"agentGroupId": id}));
        Ok(())
    }

    /// The plugin that a server of this name belongs to, if it does.
    fn owning_plugin(&self, agent_group_id: &str, name: &str) -> Result<Option<String>> {
        let Some(config) = self.db.container_config(agent_group_id)? else { return Ok(None) };
        let servers: Value = serde_json::from_str(&config.mcp_servers)?;
        Ok(servers.get(name).and_then(mcp_server::plugin_owner).map(String::from))
    }

    /// ts: src/modules/self-mod/request.ts#validateAddMcpServer
    pub(crate) fn check_new_mcp_server(&self, payload: &Value, session: &Session) -> Result<Result<(), String>> {
        let fail = |why: String| Ok(Err(format!("add_mcp_server failed: {why}")));
        if self.db.agent_group(&session.agent_group_id)?.is_none() {
            return fail("agent group not found.".into());
        }
        let name = payload["name"].as_str().unwrap_or_default();
        if name.is_empty() {
            return fail("name is required.".into());
        }
        let server = match mcp_server::validate_name(name).and_then(|()| server_of(payload)) {
            Ok(server) => server,
            Err(error) => return fail(format!("{error}.")),
        };
        if let Some(owner) = self.owning_plugin(&session.agent_group_id, name)? {
            return fail(format!(
                "server \"{name}\" is owned by plugin \"{owner}\". Plugin servers can only be changed by updating the \
                 plugin and re-stamping (ncl groups create --template <ref> --yes)."
            ));
        }
        if server.contains_key("cwd") {
            return fail("cwd is only supported for plugin-shipped servers.".into());
        }
        if server.get("args").and_then(Value::as_array).is_some_and(|args| args.len() > MAX_MCP_ARGS) {
            return fail(format!("max {MAX_MCP_ARGS} args per server."));
        }
        if server.get("env").and_then(Value::as_object).is_some_and(|env| env.len() > MAX_MCP_ENV) {
            return fail(format!("max {MAX_MCP_ENV} env vars per server."));
        }
        if with_name(name, &server).to_string().len() > MAX_MCP_PAYLOAD {
            return fail(format!("payload exceeds {MAX_MCP_PAYLOAD} bytes."));
        }
        Ok(Ok(()))
    }

    pub(crate) async fn ask_for_mcp_server(self: &Rc<Self>, payload: &Value, session: &Session) -> Result<()> {
        let Some(group) = self.db.agent_group(&session.agent_group_id)? else { return Ok(()) };
        let name = payload["name"].as_str().unwrap_or_default();
        let server = server_of(payload)?;
        let question = format!(
            "Agent {} is attempting to add a new MCP server:\n```\n{}\n```",
            quote_for_card(&group.name),
            describe(name, &server)?
        );
        if question.len() > MAX_MCP_CARD {
            let text = format!(
                "add_mcp_server failed: rendered approval card exceeds {MAX_MCP_CARD} bytes — trim the MCP configuration."
            );
            return self.notify_agent(session, &text).await;
        }
        self.request_approval(Request {
            session,
            agent_name: &group.name,
            action: "add_mcp_server",
            payload: with_name(name, &server),
            title: "Add MCP Request".into(),
            question,
            approver: None,
        })
        .await
    }

    /// ts: src/modules/self-mod/apply.ts#applyAddMcpServer
    pub(crate) async fn add_mcp_server(self: &Rc<Self>, payload: &Value, session: &Session) -> Result<()> {
        let id = &session.agent_group_id;
        let Some(config) = self.db.container_config(id)? else {
            return self.notify_agent(session, "add_mcp_server approved but container config missing.").await;
        };
        let name = payload["name"].as_str().unwrap_or_default();
        let mut servers: Value = serde_json::from_str(&config.mcp_servers)?;
        servers[name] = Value::Object(server_of(payload)?);
        self.db.set_container_config_json(id, JsonColumn::McpServers, &servers)?;
        let note = format!(
            "MCP server \"{name}\" added. Verify it's available (e.g. list your tools) and report the result to the user."
        );
        self.leave_wake_note(session, "appr-note", &note)?;
        self.restart_container(&session.id, "mcp server added");
        log::info("MCP server add approved", json!({"agentGroupId": id}));
        Ok(())
    }
}

fn with_name(name: &str, server: &Map<String, Value>) -> Value {
    let mut fields = Map::from_iter([("name".to_string(), json!(name))]);
    fields.extend(server.clone());
    Value::Object(fields)
}

#[cfg(test)]
mod tests {
    use super::*;

    // verifies: src/modules/self-mod/request.ts#requestAddMcpServerHold
    #[test]
    fn a_card_shows_everything_but_secrets() {
        let server = json!({"command": "npx", "args": ["x", "sk-123"], "env": {"API_KEY": "abc", "MODE": "fast"}});
        let text = describe("tool", &server_of(&server).unwrap()).unwrap();
        assert!(!text.contains("sk-123") && !text.contains("abc"), "{text}");
        assert!(text.starts_with("name: \"tool\"\ncommand: \"npx\"\nargs: [\"x\",\"<redacted: 6 bytes, sha256 "));
        assert!(text.contains("\"MODE\":\"fast\""));
        let server = json!({"type": "http", "url": "https://x.test/a/ghp_1/b?k=1&t=xoxb-2",
            "headers": {"Authorization": "Bearer q"}});
        let text = describe("web", &server_of(&server).unwrap()).unwrap();
        assert!(!text.contains("ghp_1") && !text.contains("xoxb-2") && !text.contains("Bearer"), "{text}");
        assert!(text.contains("https://x.test/a/<redacted: 5 bytes"), "{text}");
    }
}
