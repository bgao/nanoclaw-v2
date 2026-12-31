use crate::cli::Args;
use crate::cli::resource::{Access, Column, Operation, Resource, Run};
use crate::host::Host;
use anyhow::{Result, ensure};
use jsrt::{Value, date, json};
use nanoclaw_core::cli::CallerContext;
use std::rc::Rc;

pub static RESOURCE: Resource = Resource {
    name: "role",
    plural: "roles",
    table: "user_roles",
    description: r#"User role — privilege grant. "owner" is always global and has full control. "admin" can be global (agent_group_id null) or scoped to a specific agent group. Admin at a group implies membership. Approval routing prefers admins/owners reachable on the same messaging platform as the request origin (e.g. a Telegram request routes the approval card to an admin on Telegram when possible)."#,
    id_column: "user_id",
    columns: &[
        Column::text("user_id", "User receiving the role. Must exist in users table."),
        Column::text(
            "role",
            r#""owner" has full control, always global. "admin" can manage groups and approve actions."#,
        )
        .one_of(&["owner", "admin"]),
        Column::text(
            "agent_group_id",
            "Null = global (all groups). A specific ID limits the role to that group. Owner must always be null.",
        ),
        Column::text("granted_by", "Who granted this role. Informational."),
        Column::text("granted_at", "Auto-set."),
    ],
    list: Some(Access::Open),
    operations: &[
        Operation {
            verb: "grant",
            access: Access::Approval,
            description: "Grant a role. Use --user, --role, and optionally --group for scoped admin.",
            run: Run::Now(grant),
            ..Operation::BASE
        },
        Operation {
            verb: "revoke",
            access: Access::Approval,
            description: "Revoke a role. Use --user, --role, and --group if scoped.",
            run: Run::Now(revoke),
            ..Operation::BASE
        },
    ],
    ..Resource::BASE
};

fn grant(host: &Rc<Host>, args: &Args, _: &CallerContext) -> Result<Value> {
    let (user, group) = (args.required("user")?, args.given("group"));
    let role = args.text("role").unwrap_or_default();
    ensure!(role == "owner" || role == "admin", "--role must be owner or admin");
    let is_scoped = group.as_ref().is_some_and(|group| !group.is_empty());
    ensure!(role != "owner" || !is_scoped, "owner role is always global (do not pass --group)");
    host.db.run(
        "INSERT INTO user_roles (user_id, role, agent_group_id, granted_by, granted_at)
         VALUES (?, ?, ?, ?, ?)
         ON CONFLICT DO NOTHING",
        rusqlite::params![user, role, group, args.given("granted_by"), date::now_iso()],
    )?;
    Ok(json!({"user_id": user, "role": role, "agent_group_id": group}))
}

fn revoke(host: &Rc<Host>, args: &Args, _: &CallerContext) -> Result<Value> {
    let (user, role, group) = (args.required("user")?, args.required("role")?, args.given("group"));
    let sql = "DELETE FROM user_roles WHERE user_id = ? AND role = ? AND agent_group_id IS NOT DISTINCT FROM ?";
    ensure!(host.db.run(sql, rusqlite::params![user, role, group])? > 0, "role not found");
    Ok(json!({"revoked": {"user_id": user, "role": role, "agent_group_id": group}}))
}
