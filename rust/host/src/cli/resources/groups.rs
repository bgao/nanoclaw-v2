use crate::cli::resource::{Access, Column, Operation, Resource, Run, as_flag, as_number};
use crate::cli::{Answer, Args};
use crate::containers::provider_name;
use crate::db::agent_groups::AgentGroup;
use crate::db::container_configs::{ContainerConfigRow, JsonColumn, ScalarColumn};
use crate::gateway::Connection;
use crate::host::Host;
use crate::session_spec::MountClass;
use crate::templates::restamp;
use anyhow::{Context, Result, bail, ensure};
use jsrt::{Map, Value, date, json};
use nanoclaw_core::cli::CallerContext;
use nanoclaw_core::cli::flag_name;
use nanoclaw_core::cli::localize_iso_timestamps;
use nanoclaw_core::group_folder::{assert_valid_group_folder, group_folder_exists_on_disk};
use nanoclaw_core::{id, mcp_server, timezone};
use rusqlite::ToSql;
use std::rc::Rc;

pub static RESOURCE: Resource = Resource {
 name: "group",
 plural: "groups",
 table: "agent_groups",
 description: "Agent group — a logical agent identity. Each group has its own workspace folder (CLAUDE.md, skills, container config), conversation history, and container image. Multiple messaging groups can be wired to one agent group.",
 id_column: "id",
scope_field: Some("id"),
columns: &[Column::text("id", "UUID.").generated(),
Column::text("name", "Display name shown in logs, help output, and channel adapters. Does not need to be unique.").required().updatable(),
Column::text("folder", "Directory name under groups/ on the host. Must be unique. Contains CLAUDE.md, skills/, and container.json. Cannot be changed after creation.").required(),
Column::text("created_at", "Auto-set.").generated()],
list: Some(Access::Open),
get: Some(Access::Open),
update: Some(Access::Approval),
operations: &[Operation {
verb: "connect",
access: Access::Open,
description: "Get the selected gateway’s account-connection step for any --host. Does not grant credentials or change policy.",
run: Run::Now(connect),
..Operation::BASE
},
Operation {
verb: "create",
access: Access::Approval,
description: "Create (or return the existing) agent group with its container config. Idempotent on --folder (bare creates only; --folder cannot be combined with --template). With --template <ref>, stamp from a local agent plugin under templates/ (skills + MCP servers + optional persona, context, and paused recurring tasks). When a group already carries the plugin, this instead shows the in-place update plan for it — every plugin-owned surface that would change, flagging local customizations that would be lost; memory, plugin-data/, user-added MCP servers, wiring, and sessions are never touched. Pass --yes to apply the update (then run `ncl groups restart`), --id <group-id> to pick among several stamped groups, or --new to stamp another agent regardless. Without --template, use --folder <slug> (required) and --name <display name>; with --template the folder derives from the agent name (--name overrides the template's own). Optional --timezone <IANA id> sets the group timezone (template task schedules fire in it); like --name, it applies only when a group is created — both are ignored on the in-place update of an existing group.",
run: Run::Now(create),
human: Some(created),
..Operation::BASE
},
Operation {
verb: "delete",
access: Access::Approval,
description: "Delete an agent group and its dependent rows (sessions and their host bookkeeping, destinations, approvals, role grants, memberships, channel wirings). FK-ordered cascade in a single transaction. Use --id <group-id>. The host sweep stops the group's running containers within about a minute. Out of scope: on-disk cleanup of groups/<folder>/ and data/v2-sessions/<group-id>/. The leftover groups/<folder>/ blocks re-creating a group under the same folder name until it is moved or removed.",
run: Run::Now(delete),
..Operation::BASE
},
Operation {
verb: "restart",
access: Access::Approval,
description: "Restart containers for a group. Use --id <group-id> [--rebuild] [--message <text>]. From inside a container, --id is auto-filled and only the calling session is restarted; an explicit --id of another group (global scope only) restarts that group’s running containers. --rebuild rebuilds the container image first (required for package changes). --message sets an on-wake instruction for the fresh container to act on when it starts — use this when you need to continue after the restart (e.g. verify a new tool works, notify the user). Without --message, the container stops and only starts again on the next user message.",
run: Run::Later(restart),
..Operation::BASE
},
Operation {
verb: "config get",
access: Access::Open,
description: "Show the container config for a group. Use --id <group-id>.",
run: Run::Now(config_get),
..Operation::BASE
},
Operation {
verb: "config update",
access: Access::Approval,
description: r#"Update container config scalar fields. Changes are saved but do NOT take effect until you run `ncl groups restart`. Use --id <group-id> and any of: --provider, --model, --effort, --speed, --image-tag, --assistant-name, --max-messages-per-prompt, --cli-scope, --speed must be one of the speed tiers the group's provider declares (Claude: "standard", "fast"), or "" to follow the install default; a provider that declares none accepts only "". --timezone (IANA id like "Europe/Lisbon"; "" clears back to the install default; scheduled-task times follow it immediately, message display after restart)."#,
run: Run::Now(config_update),
..Operation::BASE
},
Operation {
verb: "config add-mcp-server",
access: Access::Approval,
description: "Add an MCP server to a group. Requires `ncl groups restart` to take effect. Use --id <group-id> --name <server-name> with either --command <cmd> [--args <json-array>] [--env <json-object>] or --url <url> [--headers <json-object>] (HTTPS, or plain HTTP for localhost / host.docker.internal).",
run: Run::Now(config_add_mcp_server),
..Operation::BASE
},
Operation {
verb: "config remove-mcp-server",
access: Access::Approval,
description: "Remove an MCP server from a group. Requires `ncl groups restart` to take effect. Use --id <group-id> --name <server-name>.",
run: Run::Now(config_remove_mcp_server),
..Operation::BASE
},
Operation {
verb: "config add-package",
access: Access::Approval,
description: "Add a package to a group. Requires `ncl groups restart --rebuild` to take effect. Use --id <group-id> and --apt <pkg> or --npm <pkg>.",
run: Run::Now(config_add_package),
..Operation::BASE
},
Operation {
verb: "config remove-package",
access: Access::Approval,
description: "Remove a package from a group. Requires `ncl groups restart --rebuild` to take effect. Use --id <group-id> and --apt <pkg> or --npm <pkg>.",
run: Run::Now(config_remove_package),
..Operation::BASE
},
Operation {
verb: "config add-env",
access: Access::Approval,
description: "Set an env var on a group container. Requires `ncl groups restart` to take effect. Use --id <group-id> --key <NAME> --value <VALUE>.",
run: Run::Now(config_add_env),
..Operation::BASE
},
Operation {
verb: "config remove-env",
access: Access::Approval,
description: "Remove an env var from a group container. Requires `ncl groups restart` to take effect. Use --id <group-id> --key <NAME>.",
run: Run::Now(config_remove_env),
..Operation::BASE
},
Operation {
verb: "config add-mount",
access: Access::Approval,
description: "Mount a host directory into a group's containers. OPERATOR-ONLY — never runnable from inside a container (mounting host paths is a filesystem-access boundary). Requires `ncl groups restart` to take effect. Use --id <group-id> --host <host-path> --container <container-path> [--ro | --rw]. Mounts are read-only by default; --ro states that explicitly. --rw requests read-write, which is granted only when the matched mount-allowlist root also has `allowReadWrite: true` — otherwise the mount is still created but forced read-only at spawn time.",
is_host_only: true,
run: Run::Now(config_add_mount),
..Operation::BASE
},
Operation {
verb: "config remove-mount",
access: Access::Approval,
description: "Remove a host mount from a group. OPERATOR-ONLY. Requires `ncl groups restart` to take effect. Use --id <group-id> --host <host-path> --container <container-path>.",
is_host_only: true,
run: Run::Now(config_remove_mount),
..Operation::BASE
}],
..Resource::BASE
};

fn connect(host: &Rc<Host>, args: &Args, caller: &CallerContext) -> Result<Value> {
    let group = match caller {
        CallerContext::Agent { agent_group_id, .. } => agent_group_id.clone(),
        CallerContext::Host => args.text("id").context("--id is required on the host")?,
    };
    ensure!(host.db.agent_group(&group)?.is_some(), "Agent group not found");
    Ok(match host.gateway.connect(&args.given("host").unwrap_or_default())? {
        Connection::ActionRequired { action, connect_url, message } => {
            json!({"status": "action_required", "action": action, "connect_url": connect_url, "message": message})
        }
        Connection::Unsupported { message } => json!({"status": "unsupported", "message": message}),
    })
}

/// ts: src/cli/resources/groups.ts#parseTimezoneFlag
///
/// `Some(None)` follows the installation.
fn timezone_flag(args: &Args) -> Result<Option<Option<String>>> {
    let Some(zone) = args.get("timezone").map(jsrt::json::to_text) else { return Ok(None) };
    if zone.is_empty() {
        return Ok(Some(None));
    }
    ensure!(
        timezone::is_iana_timezone(&zone),
        "invalid --timezone: \"{zone}\" is not an IANA timezone id (e.g. \"Europe/Lisbon\"); pass \"\" to follow the \
         install default"
    );
    Ok(Some(Some(zone)))
}

fn create(host: &Rc<Host>, args: &Args, _: &CallerContext) -> Result<Value> {
    let zone = timezone_flag(args)?.flatten();
    if let Some(template) = args.text("template") {
        return create_from_template(host, args, &template, zone.as_deref());
    }
    let folder = args.required("folder")?;
    assert_valid_group_folder(&folder, &folder)?;
    if let Some(existing) = host.db.agent_group_by_folder(&folder)? {
        // It may miss something.
        host.init_group_files(&existing, None, None)?;
        return Ok(json!(existing));
    }
    ensure!(
        !group_folder_exists_on_disk(&host.config.groups_dir(), &folder)?,
        "group folder 'groups/{folder}' already exists on disk but no agent group claims it — deleting a group never \
         removes its folder, and creating a new group over it would silently adopt the old group's data under a new \
         identity. Move or remove the folder, or pick a different --folder."
    );
    let group = AgentGroup {
        id: format!("ag-{}", id::random_uuid()),
        name: args.given("name").unwrap_or_else(|| folder.clone()),
        folder,
        agent_provider: None,
        created_at: date::now_iso(),
    };
    host.db.create_agent_group(&group)?;
    host.init_group_files(&group, None, None)?;
    if zone.is_some() {
        host.db.set_container_config(&group.id, &[(ScalarColumn::Timezone, &zone)])?;
    }
    Ok(json!(group))
}

/// A new agent, or an update of the one that has the template already.
fn create_from_template(host: &Rc<Host>, args: &Args, template: &str, zone: Option<&str>) -> Result<Value> {
    ensure!(
        args.text("folder").is_none(),
        "--folder applies only to bare creates; a templated group's folder is derived from its name at first stamp and \
         never changes on update"
    );
    let is = |flag: &str| args.get(flag) == Some(&json!(true));
    if !is("new") {
        let target = match args.text("id") {
            Some(id) => Some(id),
            None => {
                let having = host.groups_with_template(template)?;
                if having.len() > 1 {
                    let names: Vec<String> =
                        having.iter().map(|group| format!("\"{}\" ({})", group.name, group.id)).collect();
                    bail!(
                        "{} groups already carry this plugin: {}. Pass --id <group-id> to update one, or --new to \
                         stamp another agent.",
                        having.len(),
                        names.join(", ")
                    );
                }
                having.into_iter().next().map(|group| group.id)
            }
        };
        if let Some(target) = target {
            let mut result = host.restamp(template, &target, is("yes"))?;
            if !result.applied {
                result.note += " Pass --new to stamp a separate agent instead.";
            }
            return Ok(result.to_json());
        }
    }
    let stamped = host.create_from_template(template, args.text("name").as_deref(), zone, None)?;
    let mut group = json!(stamped.group);
    if !stamped.report.is_empty() {
        group["templateReport"] = json!(stamped.report);
    }
    Ok(group)
}

fn created(host: &Host, result: &Value) -> String {
    if result.get("changes").is_some() && result.get("plugin").is_some() {
        return restamp::format(result);
    }
    jsrt::json::stringify_pretty(&localize_iso_timestamps(result, &host.config.timezone()), 2)
}

/// The group's folder stays.
fn delete(host: &Rc<Host>, args: &Args, _: &CallerContext) -> Result<Value> {
    let id = args.required("id")?;
    let db = &host.db;
    ensure!(db.agent_group(&id)?.is_some(), "group not found: {id}");
    let mut destination_owners: Vec<String> = Vec::new();
    let removed = db.transaction(|| {
        let of_group = |table: &str| db.run(&format!("DELETE FROM {table} WHERE agent_group_id = ?"), [&id]);
        let of_sessions = |table: &str| {
            let sessions = "SELECT id FROM sessions WHERE agent_group_id = ?";
            db.run(&format!("DELETE FROM {table} WHERE session_id IN ({sessions})"), [&id])
        };
        let owned = of_group("agent_destinations")?;
        let pointing = "FROM agent_destinations WHERE target_type = 'agent' AND target_id = ?";
        let owners = db.json(&format!("SELECT DISTINCT agent_group_id {pointing}"), [&id])?;
        destination_owners.extend(owners.iter().filter_map(|row| row["agent_group_id"].as_str().map(String::from)));
        let pointing = db.run(&format!("DELETE {pointing}"), [&id])?;
        let questions = of_sessions("pending_questions")?;
        let approvals = of_sessions("pending_approvals")? + of_group("pending_approvals")?;
        let (claims, attempts) = (of_sessions("session_claims")?, of_sessions("delivery_attempts")?);
        let signals = of_sessions("wake_signals")?;
        let removed = json!({
            "sessions": of_group("sessions")?,
            "pending_questions": questions,
            "pending_approvals": approvals,
            "session_claims": claims,
            "delivery_attempts": attempts,
            "wake_signals": signals,
            "agent_destinations_owned": owned,
            "agent_destinations_pointing": pointing,
            "pending_sender_approvals": of_group("pending_sender_approvals")?,
            "pending_channel_approvals": of_group("pending_channel_approvals")?,
            "messaging_group_agents": of_group("messaging_group_agents")?,
            "agent_group_members": of_group("agent_group_members")?,
            "user_roles": of_group("user_roles")?,
            "container_configs": of_group("container_configs")?,
        });
        db.delete_agent_group(&id)?;
        Ok(removed)
    })?;
    for agent in destination_owners {
        host.tell_sessions_destinations(&agent)?;
    }
    Ok(json!({"deleted": id, "removed": removed}))
}

fn restart<'a>(host: &'a Rc<Host>, args: &'a Args, caller: &'a CallerContext) -> Answer<'a> {
    Box::pin(async move {
        let own = match caller {
            CallerContext::Agent { agent_group_id, session_id, .. } => Some((agent_group_id, session_id)),
            CallerContext::Host => None,
        };
        let id = args.text("id").or_else(|| own.map(|(group, _)| group.clone())).context("--id is required")?;
        let rebuild = args.get("rebuild").is_some_and(jsrt::json::truthy);
        if rebuild {
            host.build_group_image(&id).await?;
        }
        let message = args.text("message");
        let restarted = match own.filter(|(group, _)| **group == id) {
            // An agent restarts only itself.
            Some((_, session_id)) => {
                match message.zip(host.db.session(session_id)?) {
                    Some((message, session)) => {
                        host.leave_wake_note(&session, "restart", &message)?;
                        host.restart_container(session_id, "restarted via ncl");
                    }
                    None => host.stop_container(session_id, "restarted via ncl", None),
                }
                1
            }
            None => host.restart_group(&id, None, "restarted via ncl", message.as_deref())?,
        };
        Ok(json!({"restarted": restarted, "rebuilt": rebuild}))
    })
}

fn config(host: &Host, id: &str) -> Result<ContainerConfigRow> {
    host.db.container_config(id)?.with_context(|| format!("No container config for group: {id}"))
}

/// ts: src/cli/resources/groups.ts#presentConfig
fn shown(row: &ContainerConfigRow) -> Result<Value> {
    let parse = |text: &str| serde_json::from_str::<Value>(text);
    Ok(json!({
        "agent_group_id": row.agent_group_id,
        "provider": row.provider,
        "model": row.model,
        "effort": row.effort,
        "speed": row.speed,
        "image_tag": row.image_tag,
        "assistant_name": row.assistant_name,
        "max_messages_per_prompt": row.max_messages_per_prompt,
        "skills": parse(&row.skills)?,
        "mcp_servers": parse(&row.mcp_servers)?,
        "packages_apt": parse(&row.packages_apt)?,
        "packages_npm": parse(&row.packages_npm)?,
        "additional_mounts": parse(&row.additional_mounts)?,
        "cli_scope": row.cli_scope,
        "env_vars": parse(&row.env_vars)?,
        "timezone": row.timezone,
        "updated_at": row.updated_at,
    }))
}

fn config_get(host: &Rc<Host>, args: &Args, _: &CallerContext) -> Result<Value> {
    shown(&config(host, &args.required("id")?)?)
}

/// What a provider can be asked to be: only Claude has a faster mode.
const CLAUDE_SPEEDS: [&str; 2] = ["standard", "fast"];

/// ts: src/cli/resources/groups.ts#assertDeclaredSpeedTier
fn check_speed(speed: &str, provider: &str) -> Result<()> {
    if provider != "claude" {
        bail!("provider \"{provider}\" declares no speed tiers; --speed accepts only \"\" (clear)");
    }
    ensure!(
        CLAUDE_SPEEDS.contains(&speed),
        "--speed \"{speed}\" is not a speed tier of provider \"{provider}\" (declared: {})",
        CLAUDE_SPEEDS.join(", ")
    );
    Ok(())
}

fn config_update(host: &Rc<Host>, args: &Args, _: &CallerContext) -> Result<Value> {
    let id = args.required("id")?;
    let row = config(host, &id)?;
    let mut updates: Vec<(ScalarColumn, Box<dyn ToSql>)> = Vec::new();
    if let Some(zone) = timezone_flag(args)? {
        updates.push((ScalarColumn::Timezone, Box::new(zone)));
    }
    let texts = [
        ScalarColumn::Provider,
        ScalarColumn::Model,
        ScalarColumn::Effort,
        ScalarColumn::ImageTag,
        ScalarColumn::AssistantName,
    ];
    for column in texts {
        if let Some(text) = args.given(column.as_str()) {
            updates.push((column, Box::new(text)));
        }
    }
    if let Some(speed) = args.given("speed") {
        let provider = provider_name(args.given("provider").as_deref(), row.provider.as_deref());
        if !speed.is_empty() {
            check_speed(&speed, &provider)?;
        }
        updates.push((ScalarColumn::Speed, Box::new(Some(speed).filter(|speed| !speed.is_empty()))));
    }
    if let Some(count) = args.get("max_messages_per_prompt") {
        updates.push((ScalarColumn::MaxMessagesPerPrompt, Box::new(as_number(count).as_f64())));
    }
    if let Some(scope) = args.get("cli_scope").map(jsrt::json::to_text) {
        let is_known = ["disabled", "group", "global"].contains(&scope.as_str());
        ensure!(is_known, "--cli-scope must be one of: disabled, group, global");
        updates.push((ScalarColumn::CliScope, Box::new(scope)));
    }
    ensure!(
        !updates.is_empty(),
        "Nothing to update — provide at least one of: --provider, --model, --effort, --speed, --image-tag, \
         --assistant-name, --max-messages-per-prompt, --cli-scope, --timezone"
    );
    let updates: Vec<(ScalarColumn, &dyn ToSql)> =
        updates.iter().map(|(column, value)| (*column, value.as_ref())).collect();
    host.db.set_container_config(&id, &updates)?;
    shown(&config(host, &id)?)
}

/// The id, the name of a server, and the group's servers.
fn servers(host: &Host, args: &Args) -> Result<(String, String, Map<String, Value>)> {
    let (id, name) = (args.required("id")?, args.required("name")?);
    let servers = serde_json::from_str(&config(host, &id)?.mcp_servers)?;
    Ok((id, name, servers))
}

fn config_add_mcp_server(host: &Rc<Host>, args: &Args, _: &CallerContext) -> Result<Value> {
    args.required("id")?;
    mcp_server::validate_name(&args.required("name")?)?;
    let (id, name, mut servers) = servers(host, args)?;
    if let Some(owner) = servers.get(&name).and_then(mcp_server::plugin_owner) {
        bail!(
            "MCP server \"{name}\" is owned by plugin \"{owner}\" — update the plugin and restamp it (`ncl groups create \
             --template <ref> --yes`) instead of editing it directly"
        );
    }
    let mut given = Map::new();
    for name in ["command", "url"] {
        given.extend(args.get(name).map(|value| (name.to_string(), value.clone())));
    }
    for name in ["args", "env", "headers"] {
        if let Some(value) = args.get(name) {
            given.insert(name.into(), jsrt::json::parse(&jsrt::json::to_text(value))?);
        }
    }
    servers.insert(name.clone(), Value::Object(mcp_server::parse(&given)?));
    let servers = Value::Object(servers);
    host.db.set_container_config_json(&id, JsonColumn::McpServers, &servers)?;
    Ok(json!({"added": name, "servers": servers}))
}

fn config_remove_mcp_server(host: &Rc<Host>, args: &Args, _: &CallerContext) -> Result<Value> {
    let (id, name, mut servers) = servers(host, args)?;
    let server = servers.get(&name).with_context(|| format!("MCP server \"{name}\" not found"))?;
    if let Some(owner) = mcp_server::plugin_owner(server) {
        bail!(
            "MCP server \"{name}\" is owned by plugin \"{owner}\" — it would reappear on the next restamp; remove it \
             from the plugin instead"
        );
    }
    servers.shift_remove(&name);
    host.db.set_container_config_json(&id, JsonColumn::McpServers, &Value::Object(servers))?;
    Ok(json!({"removed": name}))
}

/// Change the lists of packages, and say which were named.
fn change_packages(host: &Host, args: &Args, change: fn(&mut Vec<Value>, &str)) -> Result<Value> {
    let id = args.required("id")?;
    let row = config(host, &id)?;
    let (apt, npm) = (args.text("apt"), args.text("npm"));
    ensure!(apt.is_some() || npm.is_some(), "Provide --apt <pkg> or --npm <pkg>");
    let lists =
        [(&apt, &row.packages_apt, JsonColumn::PackagesApt), (&npm, &row.packages_npm, JsonColumn::PackagesNpm)];
    for (name, list, column) in lists {
        let Some(name) = name else { continue };
        let before: Vec<Value> = serde_json::from_str(list)?;
        let mut packages = before.clone();
        change(&mut packages, name);
        if packages != before {
            host.db.set_container_config_json(&id, column, &json!(packages))?;
        }
    }
    Ok(json!({"apt": apt, "npm": npm}))
}

fn config_add_package(host: &Rc<Host>, args: &Args, _: &CallerContext) -> Result<Value> {
    let added = change_packages(host, args, |packages, name| {
        if !packages.contains(&json!(name)) {
            packages.push(json!(name));
        }
    })?;
    let note = "Image rebuild required for packages to take effect. Use install_packages from the agent or rebuild \
                manually.";
    Ok(json!({"added": added, "note": note}))
}

fn config_remove_package(host: &Rc<Host>, args: &Args, _: &CallerContext) -> Result<Value> {
    let removed = change_packages(host, args, |packages, name| packages.retain(|package| package != name))?;
    Ok(json!({"removed": removed, "note": "Image rebuild required for package changes to take effect."}))
}

const NEEDS_RESTART: &str = "Restart required for env var change to take effect.";

fn config_add_env(host: &Rc<Host>, args: &Args, _: &CallerContext) -> Result<Value> {
    let (id, key) = (args.required("id")?, args.required("key")?);
    let value = args.given("value").context("--value is required")?;
    let mut variables: Map<String, Value> = serde_json::from_str(&config(host, &id)?.env_vars)?;
    variables.insert(key.clone(), json!(value));
    host.db.set_container_config_json(&id, JsonColumn::EnvVars, &Value::Object(variables))?;
    Ok(json!({"set": key, "note": NEEDS_RESTART}))
}

fn config_remove_env(host: &Rc<Host>, args: &Args, _: &CallerContext) -> Result<Value> {
    let (id, key) = (args.required("id")?, args.required("key")?);
    let mut variables: Map<String, Value> = serde_json::from_str(&config(host, &id)?.env_vars)?;
    ensure!(variables.shift_remove(&key).is_some(), "Env var \"{key}\" not set");
    host.db.set_container_config_json(&id, JsonColumn::EnvVars, &Value::Object(variables))?;
    Ok(json!({"removed": key, "note": NEEDS_RESTART}))
}

/// The id, and the folders on the host and in the container.
fn mount_paths(args: &Args) -> Result<(String, String, String)> {
    let id = args.required("id")?;
    let either = |name: &str, other: &str| args.given(name).or_else(|| args.given(other)).filter(|p| !p.is_empty());
    match (either("host", "host_path"), either("container", "container_path")) {
        (Some(host), Some(container)) => Ok((id, host, container)),
        _ => bail!("Provide --host <host-path> and --container <container-path>"),
    }
}

/// ts: src/cli/resources/groups.ts#parseMountFlag
fn mount_flag(args: &Args, name: &str) -> Result<bool> {
    let Some(value) = args.get(name) else { return Ok(false) };
    as_flag(value).filter(|_| !value.is_number()).with_context(|| {
        let value = jsrt::json::to_text(value);
        format!("{} is a flag; pass it on its own, without a value (got \"{value}\")", flag_name(name))
    })
}

fn config_add_mount(host: &Rc<Host>, args: &Args, _: &CallerContext) -> Result<Value> {
    let (id, host_path, container_path) = mount_paths(args)?;
    let row = config(host, &id)?;
    match host.reserved_mount_class(&id, &host_path)? {
        Some(MountClass::InstallSurface) => {
            bail!("{host_path} is NanoClaw's own install-surface content; only NanoClaw mounts it. Mount a copy.")
        }
        Some(class) => {
            let class = class.as_str();
            bail!("{host_path} holds NanoClaw's {class} keys or certificates; only NanoClaw mounts it.")
        }
        None => {}
    }
    let (ro, writes, readonly) = (mount_flag(args, "ro")?, mount_flag(args, "rw")?, mount_flag(args, "readonly")?);
    let read_only = ro || readonly;
    ensure!(!(writes && read_only), "--ro (or --readonly) and --rw are mutually exclusive");
    let mut mount = json!({"hostPath": host_path, "containerPath": container_path});
    if writes || read_only {
        mount["readonly"] = json!(read_only);
    }
    let mut mounts: Vec<Value> = serde_json::from_str(&row.additional_mounts)?;
    let gate = "Read-write requested. It is granted only if the matched mount-allowlist root has `allowReadWrite: \
                true`; otherwise the mount is forced read-only.";
    let is_same = |mount: &&mut Value| is_mount(mount, &host_path, &container_path);
    let what = match mounts.iter_mut().find(is_same) {
        Some(before) if (before["readonly"] == false) == writes => {
            return Ok(if writes { json!({"unchanged": before, "note": gate}) } else { json!({"unchanged": before}) });
        }
        Some(before) => {
            *before = mount.clone();
            "updated"
        }
        None => {
            mounts.push(mount.clone());
            "added"
        }
    };
    host.db.set_container_config_json(&id, JsonColumn::AdditionalMounts, &json!(mounts))?;
    let restart = format!("Run `ncl groups restart --id {id}`");
    let note =
        if writes { format!("{gate} {restart} to apply.") } else { format!("{restart} for the mount to take effect.") };
    Ok(json!({what: mount, "note": note}))
}

fn is_mount(mount: &Value, host_path: &str, container_path: &str) -> bool {
    mount["hostPath"] == host_path && mount["containerPath"] == container_path
}

fn config_remove_mount(host: &Rc<Host>, args: &Args, _: &CallerContext) -> Result<Value> {
    let (id, host_path, container_path) = mount_paths(args)?;
    let mut mounts: Vec<Value> = serde_json::from_str(&config(host, &id)?.additional_mounts)?;
    mounts.retain(|mount| !is_mount(mount, &host_path, &container_path));
    host.db.set_container_config_json(&id, JsonColumn::AdditionalMounts, &json!(mounts))?;
    let note = format!("Run `ncl groups restart --id {id}` to apply.");
    Ok(json!({"removed": {"hostPath": host_path, "containerPath": container_path}, "note": note}))
}
