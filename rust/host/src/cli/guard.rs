//! Which commands an agent may run. The owner's terminal may run all.
use super::dispatch::Command;
use super::resource::Access;
use crate::guard::Decision;
use crate::host::Host;
use anyhow::Result;
use jsrt::{Map, Value};
use nanoclaw_core::cli::CallerContext;

/// ts: src/cli/registry.ts#GROUP_SCOPE_RESOURCES
///
/// What an agent that is limited to its own group can work on.
pub const GROUP_RESOURCES: [&str; 6] = ["groups", "sessions", "destinations", "members", "tasks", "templates"];

impl Host {
    /// `disabled`, `group` or `global`.
    pub(super) fn cli_scope(&self, agent_group_id: &str) -> Result<String> {
        Ok(self.db.container_config(agent_group_id)?.map_or_else(|| "group".into(), |config| config.cli_scope))
    }

    /// ts: src/cli/guard.ts#commandDecide
    pub(super) fn may_run(
        &self,
        command: &Command,
        args: &Map<String, Value>,
        caller: &CallerContext,
    ) -> Result<Decision> {
        let CallerContext::Agent { agent_group_id: own, .. } = caller else { return Ok(Decision::Allow) };
        let name = command.name();
        if command.is_host_only() {
            let why = format!("\"{name}\" is operator-only and cannot be run from inside a container.");
            return Ok(Decision::Deny(why));
        }
        let resource = command.resource().map(|resource| resource.plural);
        match self.cli_scope(own)?.as_str() {
            "disabled" => return Ok(Decision::deny("CLI access is disabled for this agent group.")),
            "group" => {
                let is_own_wiring = is_own_wiring(&name);
                if let Some(resource) = resource.filter(|name| !GROUP_RESOURCES.contains(name) && !is_own_wiring) {
                    let why = format!("CLI access is scoped to this agent group. Cannot access \"{resource}\".");
                    return Ok(Decision::Deny(why));
                }
                let is_of_group = |key: &str| args.get(key).is_some_and(|value| value == own.as_str());
                let is_group_id = matches!(resource, Some("groups" | "destinations"));
                if !is_of_group("agent_group_id") || !is_of_group("group") || is_group_id && !is_of_group("id") {
                    return Ok(Decision::deny("CLI access is scoped to this agent group."));
                }
                let allowed = ["id", "agent_group_id", "group", "help", "engage_mode", "engage_pattern"];
                if name == "wirings-update" && args.keys().any(|key| !allowed.contains(&key.as_str())) {
                    let why = "Group-scoped wiring updates may only change engage_mode or engage_pattern.";
                    return Ok(Decision::deny(why));
                }
                if args.contains_key("cli_scope") {
                    return Ok(Decision::deny("Cannot change cli_scope from a group-scoped agent."));
                }
            }
            _ => {}
        }
        Ok(if command.access() == Access::Approval { Decision::HOLD } else { Decision::Allow })
    }
}

/// The wiring of the agent's own chat is the one wiring it can work on.
pub fn is_own_wiring(command: &str) -> bool {
    command == "wirings-get" || command == "wirings-update"
}
