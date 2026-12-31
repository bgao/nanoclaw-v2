use crate::cli::Args;
use crate::cli::resource::{Access, Column, Operation, Resource, Run};
use crate::host::Host;
use anyhow::{Result, ensure};
use jsrt::{Value, date, json};
use nanoclaw_core::cli::CallerContext;
use std::rc::Rc;

pub static RESOURCE: Resource = Resource {
    name: "member",
    plural: "members",
    table: "agent_group_members",
    description: r#"Agent group member — grants an unprivileged user permission to interact with an agent group. Users with admin or owner roles on the group are implicitly members and do not need a separate membership row. Membership is checked by the router when sender_scope is "known"."#,
    id_column: "user_id",
    scope_field: Some("agent_group_id"),
    columns: &[
        Column::text("user_id", "The user to grant membership. Must reference an existing user (users.id)."),
        Column::text(
            "agent_group_id",
            "The agent group to grant access to. Must reference an existing agent group (agent_groups.id).",
        ),
        Column::text("added_by", "User ID of whoever added this member. Informational — not enforced."),
        Column::text("added_at", "ISO 8601 timestamp of when the membership was granted."),
    ],
    list: Some(Access::Open),
    operations: &[
        Operation {
            verb: "add",
            access: Access::Approval,
            description: "Add a user as a member of an agent group. Use --user and --group.",
            run: Run::Now(add),
            ..Operation::BASE
        },
        Operation {
            verb: "remove",
            access: Access::Approval,
            description: "Remove a user from an agent group. Use --user and --group.",
            run: Run::Now(remove),
            ..Operation::BASE
        },
    ],
    ..Resource::BASE
};

fn add(host: &Rc<Host>, args: &Args, _: &CallerContext) -> Result<Value> {
    let (user, group) = (args.required("user")?, args.required("group")?);
    host.db.run(
        "INSERT INTO agent_group_members (user_id, agent_group_id, added_by, added_at)
         VALUES (?, ?, ?, ?)
         ON CONFLICT (user_id, agent_group_id) DO NOTHING",
        rusqlite::params![user, group, args.given("added_by"), date::now_iso()],
    )?;
    Ok(json!({"user_id": user, "agent_group_id": group}))
}

fn remove(host: &Rc<Host>, args: &Args, _: &CallerContext) -> Result<Value> {
    let (user, group) = (args.required("user")?, args.required("group")?);
    let sql = "DELETE FROM agent_group_members WHERE user_id = ? AND agent_group_id = ?";
    ensure!(host.db.run(sql, [&user, &group])? > 0, "member not found");
    Ok(json!({"removed": {"user_id": user, "agent_group_id": group}}))
}
