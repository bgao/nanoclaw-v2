use crate::cli::Args;
use crate::cli::resource::{Access, Column, Operation, Resource, Run};
use crate::host::Host;
use anyhow::{Result, ensure};
use jsrt::{Value, date, json};
use nanoclaw_core::cli::CallerContext;
use nanoclaw_core::log;
use std::rc::Rc;

pub static RESOURCE: Resource = Resource {
    name: "destination",
    plural: "destinations",
    table: "agent_destinations",
    description: "Agent destination — per-agent routing entry and ACL. Each row authorizes an agent to send messages to a target (channel or another agent) and assigns a local name the agent uses to address it. Names are scoped to the source agent — two agents can have different local names for the same target. Created automatically when wiring channels or when agents create child agents.",
    id_column: "agent_group_id",
    scope_field: Some("agent_group_id"),
    columns: &[
        Column::text("agent_group_id", "The agent that owns this destination. References agent_groups.id."),
        Column::text(
            "local_name",
            r#"Name the agent uses to address this target (e.g. send_message({ to: "local_name", ... })). Unique per agent. Lowercase, dash-separated."#,
        ),
        Column::text("target_type", r#""channel" for messaging group targets, "agent" for agent-to-agent targets."#)
            .one_of(&["channel", "agent"]),
        Column::text("target_id", "The target's ID — messaging_groups.id for channels, agent_groups.id for agents."),
        Column::text("channel_type", "Resolved channel type for channel destinations."),
        Column::text("display_name", "Resolved chat title or agent name."),
        Column::text("created_at", "Auto-set."),
    ],
    operations: &[
        Operation {
            verb: "list",
            access: Access::Open,
            description: "List destinations with resolved channel/title labels.",
            run: Run::Now(list),
            ..Operation::BASE
        },
        Operation {
            verb: "add",
            access: Access::Approval,
            description: "Add a destination for an agent. Use --agent-group-id, --local-name, --target-type, --target-id.",
            run: Run::Now(add),
            ..Operation::BASE
        },
        Operation {
            verb: "remove",
            access: Access::Approval,
            description: "Remove a destination from an agent. Use --agent-group-id and --local-name.",
            run: Run::Now(remove),
            ..Operation::BASE
        },
    ],
    ..Resource::BASE
};

fn list(host: &Rc<Host>, args: &Args, _: &CallerContext) -> Result<Value> {
    let agent = args.text("agent_group_id").or_else(|| args.text("id"));
    let filter = if agent.is_some() { "WHERE ad.agent_group_id = ?" } else { "" };
    let sql = format!(
        "SELECT
           ad.agent_group_id, ad.local_name, ad.target_type, ad.target_id,
           CASE WHEN ad.target_type = 'channel' THEN mg.channel_type ELSE NULL END AS channel_type,
           CASE WHEN ad.target_type = 'channel' THEN mg.name ELSE ag.name END AS display_name,
           ad.created_at
         FROM agent_destinations ad
         LEFT JOIN messaging_groups mg ON ad.target_type = 'channel' AND ad.target_id = mg.id
         LEFT JOIN agent_groups ag ON ad.target_type = 'agent' AND ad.target_id = ag.id
         {filter}
         ORDER BY ad.agent_group_id, ad.local_name"
    );
    let rows = host.db.json(&sql, rusqlite::params_from_iter(agent))?;
    Ok(Value::Array(rows.into_iter().map(Value::Object).collect()))
}

fn add(host: &Rc<Host>, args: &Args, _: &CallerContext) -> Result<Value> {
    let (agent, name) = (args.required("agent_group_id")?, args.required("local_name")?);
    let kind = args.text("target_type").unwrap_or_default();
    ensure!(kind == "channel" || kind == "agent", "--target-type must be channel or agent");
    let target = args.required("target_id")?;
    host.db.run(
        "INSERT INTO agent_destinations (agent_group_id, local_name, target_type, target_id, created_at)
         VALUES (?, ?, ?, ?, ?)",
        [&agent, &name, &kind, &target, &date::now_iso()],
    )?;
    host.tell_sessions_destinations(&agent)?;
    Ok(json!({"agent_group_id": agent, "local_name": name, "target_type": kind, "target_id": target}))
}

fn remove(host: &Rc<Host>, args: &Args, _: &CallerContext) -> Result<Value> {
    let (agent, name) = (args.required("agent_group_id")?, args.required("local_name")?);
    let sql = "DELETE FROM agent_destinations WHERE agent_group_id = ? AND local_name = ?";
    ensure!(host.db.run(sql, [&agent, &name])? > 0, "destination not found");
    host.tell_sessions_destinations(&agent)?;
    Ok(json!({"removed": {"agent_group_id": agent, "local_name": name}}))
}

impl Host {
    /// ts: src/cli/resources/destinations.ts#projectDestinationsToSessions
    ///
    /// Give a group's running agents its current destinations.
    pub(crate) fn tell_sessions_destinations(&self, agent_group_id: &str) -> Result<()> {
        for session in self.db.sessions_of(agent_group_id)? {
            if let Err(error) = self.write_destinations(agent_group_id, &session.id) {
                let fields = json!({"agentGroupId": agent_group_id, "sessionId": session.id, "err": log::err(&error)});
                log::warn("Failed to project destinations to session mailbox", fields);
            }
        }
        Ok(())
    }
}
