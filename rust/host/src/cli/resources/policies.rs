use crate::cli::Args;
use crate::cli::resource::{Access, Column, Operation, Resource, Run};
use crate::db::destinations::AgentMessagePolicy;
use crate::host::Host;
use anyhow::{Result, ensure};
use jsrt::{Value, date, json};
use nanoclaw_core::cli::CallerContext;
use std::rc::Rc;

pub static RESOURCE: Resource = Resource {
    name: "policy",
    plural: "policies",
    table: "agent_message_policies",
    description: "Agent-to-agent approval policy. A row requires every message from one agent to another to be approved by a human before delivery — without un-wiring the connection. No row = free flow. Directed and per-pair: gate both directions with two policies. Operator-only (agents cannot manage their own gates).",
    id_column: "from_agent_group_id",
    columns: &[
        Column::text("from_agent_group_id", "Source agent group. References agent_groups.id."),
        Column::text("to_agent_group_id", "Target agent group. References agent_groups.id."),
        Column::text(
            "approver",
            "User-id who approves each gated message (required). Only this user (or an owner) can approve.",
        ),
        Column::text("created_at", "Auto-set."),
    ],
    list: Some(Access::Open),
    operations: &[
        Operation {
            verb: "set",
            access: Access::Approval,
            description: "Require approval for messages from one agent to another. Use --from <agent-group-id> --to <agent-group-id> --approver <user-id>. Only the named approver (or an owner) can approve.",
            run: Run::Now(set),
            ..Operation::BASE
        },
        Operation {
            verb: "remove",
            access: Access::Approval,
            description: "Remove an approval policy (back to free flow). Use --from <agent-group-id> --to <agent-group-id>.",
            run: Run::Now(remove),
            ..Operation::BASE
        },
    ],
    ..Resource::BASE
};

fn set(host: &Rc<Host>, args: &Args, _: &CallerContext) -> Result<Value> {
    let (from, to, approver) = (args.required("from")?, args.required("to")?, args.required("approver")?);
    ensure!(from != to, "--from and --to must differ (self-messages are never gated)");
    ensure!(host.db.agent_group(&from)?.is_some(), "source agent group not found: {from}");
    ensure!(host.db.agent_group(&to)?.is_some(), "target agent group not found: {to}");
    host.db.set_message_policy(&AgentMessagePolicy {
        from_agent_group_id: from.clone(),
        to_agent_group_id: to.clone(),
        approver: approver.clone(),
        created_at: date::now_iso(),
    })?;
    Ok(json!({"from_agent_group_id": from, "to_agent_group_id": to, "approver": approver}))
}

fn remove(host: &Rc<Host>, args: &Args, _: &CallerContext) -> Result<Value> {
    let (from, to) = (args.required("from")?, args.required("to")?);
    ensure!(host.db.remove_message_policy(&from, &to)?, "policy not found");
    Ok(json!({"removed": {"from_agent_group_id": from, "to_agent_group_id": to}}))
}
