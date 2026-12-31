//! Tools that ask the host for something. Each writes a request and returns at once: the host
//! asks an admin where that is needed, and tells the agent how it went.
use super::{Answer, Args, Tools, log};
use crate::mailbox::draft;
use crate::message_id;
use anyhow::Result;
use jsrt::json::{stringify, to_text};
use jsrt::regex::{Regex, literal, test};
use jsrt::{Map, Value};
use nanoclaw_core::mcp_server;
use std::sync::LazyLock;

const MAX_PACKAGES: usize = 20;

impl Tools {
    fn request(&self, id: String, content: &Value) -> Result<()> {
        self.mailbox.write_message_out(&draft(id.clone(), "system", content))?;
        log(&format!("{}: {id}", to_text(&content["action"])));
        Ok(())
    }

    /// ts: container/agent-runner/src/mcp-tools/agents.ts#createAgent
    pub(super) fn create_agent(&self, args: &Args) -> Result<Answer> {
        let Some(name) = args.text("name") else { return Ok(Err("name is required".into())) };
        let id = message_id();
        let mut content = jsrt::json!({
            "action": "create_agent",
            "requestId": id,
            "name": name,
            "instructions": args.text("instructions"),
        });
        if let Some(template) = args.text("template") {
            content["template"] = template.into();
        }
        self.request(id, &content)?;
        Ok(Ok(format!(r#"Creating agent "{name}". You will be notified when it is ready."#)))
    }

    /// ts: container/agent-runner/src/mcp-tools/self-mod.ts#installPackages
    pub(super) fn install_packages(&self, args: &Args) -> Result<Answer> {
        static APT: LazyLock<Regex> = LazyLock::new(|| literal(r"^[a-z0-9][a-z0-9._+-]*$", ""));
        static NPM: LazyLock<Regex> =
            LazyLock::new(|| literal(r"^(@[a-z0-9][a-z0-9._-]*\/)?[a-z0-9][a-z0-9._-]*$", ""));
        let packages = |key: &str| -> Vec<String> {
            args.0.get(key).and_then(Value::as_array).into_iter().flatten().map(to_text).collect()
        };
        let (apt, npm) = (packages("apt"), packages("npm"));
        if apt.is_empty() && npm.is_empty() {
            return Ok(Err("At least one apt or npm package is required".into()));
        }
        if apt.len() + npm.len() > MAX_PACKAGES {
            return Ok(Err(format!("Maximum {MAX_PACKAGES} packages per request")));
        }
        if let Some(name) = apt.iter().find(|name| !test(&APT, name)) {
            return Ok(Err(format!(
                r#"Invalid apt package name: "{name}". Only lowercase letters, digits, and ._+- allowed."#
            )));
        }
        if let Some(name) = npm.iter().find(|name| !test(&NPM, name)) {
            return Ok(Err(format!(r#"Invalid npm package name: "{name}". No version specs or shell characters."#)));
        }
        let reason = args.text("reason").unwrap_or("");
        let content = jsrt::json!({ "action": "install_packages", "apt": apt, "npm": npm, "reason": reason });
        self.request(message_id(), &content)?;
        Ok(Ok("Package install request submitted. You will be notified when admin approves or rejects.".into()))
    }

    /// ts: container/agent-runner/src/mcp-tools/self-mod.ts#addMcpServer
    pub(super) fn add_mcp_server(&self, args: &Args) -> Result<Answer> {
        let Some(name) = args.text("name") else { return Ok(Err("name is required".into())) };
        // Only what the schema offers. The host would refuse the rest.
        let given = ["command", "url", "args", "env"].into_iter().filter_map(|key| {
            let value = args.0.get(key).filter(|value| !value.is_null())?;
            Some((key.to_string(), value.clone()))
        });
        let given: Map<String, Value> = given.collect();
        let server = match mcp_server::validate_name(name).and_then(|()| mcp_server::parse(&given)) {
            Ok(server) => server,
            Err(problem) => return Ok(Err(problem.to_string())),
        };
        let mut content = jsrt::json!({ "action": "add_mcp_server", "name": name });
        if let Some(content) = content.as_object_mut() {
            content.extend(server);
        }
        log(&format!("add_mcp_server: {name} {}", stringify(&content["url"])));
        self.request(message_id(), &content)?;
        Ok(Ok("MCP server request submitted. You will be notified when admin approves or rejects.".into()))
    }
}
