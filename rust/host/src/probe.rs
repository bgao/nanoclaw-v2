//! Lets rustport ask the host's own functions, under the names they have in TypeScript.
use crate::approvals::card_thread;
use crate::channels::defaults::{ChannelDefaults, ContextDefaults};
use crate::cli::resource::{Column, Fallback, Kind, check_args};
use crate::containers::spec::{memory_mb, merge_mounts, pids_limit};
use crate::db::messaging_groups::MessagingGroup;
use crate::db::sessions::{Session, is_task_thread, task_thread_id};
use crate::gateway::credentials::{self, Record};
use crate::gateway::login_stub;
use crate::responses::Response;
use crate::session_spec::{
    GROUP_FOLDER_LABEL, GatewayAddress, Mount, MountClass, MountPolicy, Resources, SessionKey, SessionSpec,
    is_legal_label, is_secret_shaped, looks_like_credential,
};
use crate::templates::plugin::{self, Spec};
use crate::{container_config, delivery, docker, echo, scheduling, templates};
use anyhow::{Context, Result, bail};
use jsrt::probe::{Args, Probe, or_undefined, undefined};
use jsrt::{Map, Value, json};
use nanoclaw_core::mcp_server;
use std::path::Path;

pub fn register(p: &mut Probe) {
    containers(p);
    gateway(p);
    template(p);
    channels(p);
    conversations(p);
    commands(p);
}

fn text(value: &Value, key: &str) -> Option<String> {
    value[key].as_str().map(String::from)
}
fn list(value: &Value) -> Vec<Value> {
    value.as_array().cloned().unwrap_or_default()
}
fn object(value: Value) -> Map<String, Value> {
    if let Value::Object(fields) = value { fields } else { Map::new() }
}
fn is_group(chat: &Value) -> bool {
    chat["is_group"] == 1
}

fn mount(raw: &Value) -> Result<Mount> {
    use MountClass::*;
    let classes = [GroupState, InstallSurface, IdentityMaterial, GatewayTrust, AllowlistedExtra];
    Ok(Mount {
        class: classes.into_iter().find(|class| raw["class"] == class.as_str()).context("unknown class")?,
        host_path: text(raw, "hostPath").context("no hostPath")?.into(),
        container_path: text(raw, "containerPath").context("no containerPath")?,
        read_only: raw["mode"] == "ro",
    })
}

fn key(raw: &Value) -> Result<SessionKey> {
    Ok(SessionKey {
        install: text(raw, "installSlug").context("no install")?,
        agent_group_id: text(raw, "agentGroupId").context("no agent group")?,
        session_id: text(raw, "sessionId").context("no session")?,
    })
}

fn group_folder(spec: &Value) -> Option<String> {
    text(&spec["labels"], GROUP_FOLDER_LABEL)
}

fn spec(raw: &Value) -> Result<SessionSpec> {
    let agent = &raw["containers"][0];
    let env = |key: &str| {
        let fields = agent[key].as_object().into_iter().flatten();
        fields.map(|(name, value)| (name.clone(), jsrt::json::to_text(value))).collect()
    };
    if raw["runtimeTier"].as_str().is_some_and(|tier| tier != "container") || raw["containers"][1].is_object() {
        bail!("the port runs one container, with Docker");
    }
    Ok(SessionSpec {
        key: key(&raw["key"])?,
        group_folder: group_folder(raw).unwrap_or_default(),
        label_name: String::new(),
        image: String::new(),
        env: env("env"),
        contributed_env: env("contributedEnv"),
        command: vec![],
        mounts: list(&agent["mounts"]).iter().map(mount).collect::<Result<_>>()?,
        gateway: GatewayAddress { endpoint: String::new(), container: String::new() },
        resources: Resources::default(),
        run_as: None,
    })
}

fn policy(raw: &Value) -> Result<MountPolicy> {
    let root = |key: &str| text(raw, key).map(Into::into).with_context(|| format!("no {key}"));
    Ok(MountPolicy {
        groups_root: root("groupsRoot")?,
        data_root: root("dataRoot")?,
        surface_roots: list(&raw["surfaceRoots"]).iter().map(|root| jsrt::json::to_text(root).into()).collect(),
        materials_root: root("materialsRoot")?,
        gateway_trust_root: root("gatewayTrustRoot")?,
    })
}

fn containers(p: &mut Probe) {
    const TYPES: &str = "src/drivers/types.ts";
    p.call(&format!("{TYPES}#labelValueLegal"), |a| Ok(json!(is_legal_label(&a.text(0)?))));
    p.call(&format!("{TYPES}#isSecretShaped"), |a| Ok(json!(is_secret_shaped(&a.text(0)?, &a.text(1)?))));
    p.call(&format!("{TYPES}#looksLikeCredential"), |a| Ok(json!(looks_like_credential(&a.text(0)?))));
    let class = |path: String, policy: MountPolicy, folder: Option<String>| {
        json!(policy.required_class(Path::new(&path), folder.as_deref()).map(MountClass::as_str))
    };
    p.call(&format!("{TYPES}#classRequiredByPath"), move |a| Ok(class(a.text(0)?, policy(&a.value(1))?, None)));
    p.call(&format!("{TYPES}#requiredMountClass"), move |a| {
        Ok(class(a.text(0)?, policy(&a.value(2))?, group_folder(&a.value(1))))
    });
    p.call(&format!("{TYPES}#stampedPluginsRoot"), |a| {
        Ok(json!(policy(&a.value(1))?.plugins_root(group_folder(&a.value(0)).as_deref())))
    });
    p.call(&format!("{TYPES}#validateSpec"), |a| {
        policy(&a.value(1))?.check(&spec(&a.value(0))?)?;
        Ok(undefined())
    });
    const DOCKER: &str = "src/drivers/docker-driver.ts";
    p.call(&format!("{DOCKER}#agentContainerName"), |a| Ok(json!(docker::container_name(&key(&a.value(0)["key"])?))));

    const RUNNER: &str = "src/container-runner.ts";
    p.call(&format!("{RUNNER}#mergeMounts"), |a| {
        let (ours, theirs) = (list(&a.value(0)), list(&a.value(1)));
        let mounts = |raw: &[Value]| raw.iter().map(mount).collect::<Result<Vec<_>>>();
        let merged = merge_mounts(mounts(&ours)?, mounts(&theirs)?);
        let is = |raw: &Value, wanted: &Mount| mount(raw).is_ok_and(|mount| mount == *wanted);
        let raw = |mount: &Mount| theirs.iter().chain(&ours).find(|raw| is(raw, mount)).cloned();
        Ok(merged.iter().filter_map(raw).collect())
    });
    p.call(&format!("{RUNNER}#parseMemoryMb"), |a| Ok(or_undefined(memory_mb(&a.opt_text(0).unwrap_or_default())?)));
    p.call(&format!("{RUNNER}#parsePidsLimit"), |a| Ok(or_undefined(pids_limit(&a.opt_text(0).unwrap_or_default()))));

    const CONFIG: &str = "src/container-config.ts";
    p.call(&format!("{CONFIG}#mcpServerPluginOwner"), |a| {
        Ok(or_undefined(mcp_server::plugin_owner(&a.value(0)).map(String::from)))
    });
    p.call(&format!("{CONFIG}#validateMcpServerName"), |a| {
        mcp_server::validate_name(&a.text(0)?)?;
        Ok(undefined())
    });
    p.call(&format!("{CONFIG}#parseMcpServerConfig"), |a| Ok(Value::Object(mcp_server::parse(&object(a.value(0)))?)));
    p.call(&format!("{CONFIG}#sanitizeStoredMcpServers"), |a| {
        Ok(Value::Object(container_config::valid_mcp_servers(&a.value(0), &a.text(1)?)))
    });
    p.call(&format!("{CONFIG}#parseSkillSelection"), |a| {
        let skills = container_config::selected_skills(a.opt_text(0).as_deref(), &a.text(1)?);
        Ok(skills.map_or(json!("all"), |skills| json!(skills)))
    });
}

fn gateway(p: &mut Probe) {
    const STUB: &str = "src/gateway-providers/onecli-chatgpt-stub.ts";
    p.call(&format!("{STUB}#stubNeedsAccountId"), |a| Ok(json!(login_stub::needs_account_id(&a.text(0)?))));
    p.call(&format!("{STUB}#withAccountId"), |a| Ok(json!(login_stub::with_account_id(&a.text(0)?, &a.text(1)?))));
    p.call(&format!("{STUB}#withoutPlanClaim"), |a| Ok(json!(login_stub::without_plan_claim(&a.text(0)?))));
    p.call(&format!("{STUB}#storedAccountId"), |a| {
        let (id, logins) = login_stub::stored_account_id(&a.value(0));
        let mut found = object(json!({"logins": logins}));
        found.extend(id.map(|id| ("accountId".into(), json!(id))));
        Ok(Value::Object(found))
    });
    const SECRETS: &str = "src/gateway-providers/onecli-provider-credentials.ts";
    fn record(raw: &Value) -> Record {
        let texts = |value: &Value| list(value).iter().map(jsrt::json::to_text).collect();
        let providers = raw["providers"].as_object().into_iter().flatten();
        Record {
            providers: providers.map(|(name, ids)| (name.clone(), texts(ids))).collect(),
            matched: texts(&raw["matched"]),
        }
    }
    p.call(&format!("{SECRETS}#hasSavedProviderNames"), |a| Ok(json!(credentials::has_saved_names(&a.text(0)?))));
    p.call(&format!("{SECRETS}#isSavedProviderCredential"), |a| {
        Ok(json!(credentials::is_saved(&a.text(0)?, &a.value(1))))
    });
    p.call(&format!("{SECRETS}#unrecordedModelKeys"), |a| {
        let keys = credentials::unrecorded_model_keys(&record(&a.value(0)), &a.text(1)?, &list(&a.value(2)));
        Ok(keys.into_iter().map(|(id, name)| json!({"id": id, "name": name})).collect())
    });
    p.call(&format!("{SECRETS}#savedProviderCredentials"), |a| {
        let found = credentials::saved(&a.text(0)?, &list(&a.value(1)));
        Ok(match found {
            Ok(ids) => json!({"ids": ids, "duplicates": []}),
            Err(duplicates) => json!({"ids": [], "duplicates": duplicates}),
        })
    });
    p.call(&format!("{SECRETS}#adoptSavedProviderCredentials"), |a| {
        credentials::adopt_saved(&mut record(&a.value(0)), &a.text(1)?, &list(&a.value(2)))?;
        Ok(undefined())
    });
}

fn template(p: &mut Probe) {
    p.call("src/templates/local-dir.ts#isValidTemplateRef", |a| Ok(json!(templates::is_ref(&a.text(0)?))));
    p.call("src/templates/manifest.ts#schemaUrl", |a| {
        let spec = if a.text(1)? == "1.0.0" { Spec::V1_0 } else { Spec::V1_1 };
        Ok(json!(spec.schema(&a.text(0)?)))
    });
    p.call("src/templates/manifest.ts#isValidPluginName", |a| Ok(json!(plugin::is_valid_name(&a.text(0)?))));
    p.call("src/templates/manifest.ts#isExtensionData", |a| Ok(json!(plugin::is_extension_data(&a.value(0)))));
    p.call("src/templates/manifest.ts#parsePluginManifest", |a| {
        let (raw, mut notices) = (a.value(0), vec![]);
        let manifest = plugin::parse_manifest(&raw, &mut notices)?;
        let is_new = manifest.spec == Spec::V1_1;
        let fields = if is_new { vec!["displayName", "privacyPolicyUrl", "termsOfServiceUrl"] } else { vec![] };
        let mut found = object(json!({
            "spec": {"version": if is_new { "1.1.0" } else { "1.0.0" }, "extraFields": fields,
                "strictExtensions": is_new, "serverExtensions": is_new, "hooks": is_new},
            "name": manifest.name, "extensions": manifest.extensions, "report": notices,
        }));
        // The port has no use for the version.
        found.extend(text(&raw, "version").map(|version| ("version".into(), json!(version))));
        found.extend(manifest.description.map(|text| ("description".into(), json!(text))));
        Ok(Value::Object(found))
    });
    p.call("src/templates/mcp.ts#pluginDataCwdSubpaths", |a| Ok(json!(plugin::data_folders(&object(a.value(0))))));
    p.call("src/templates/library.ts#parseTemplateIndex", |a| {
        let entries = templates::library::parse_index(&a.value(0))?;
        let shown = |entry: templates::library::Entry| {
            json!({"ref": entry.reference, "name": entry.name, "description": entry.description})
        };
        Ok(entries.into_iter().map(shown).collect())
    });
    p.call("src/templates/restamp.ts#formatRestampResult", |a| Ok(json!(templates::restamp::format(&a.value(0)))));
}

fn channels(p: &mut Probe) {
    p.call("src/channels/channel-registry.ts#fallbackChannelDefaults", |a| {
        let ChannelDefaults { dm, group, mentions } = ChannelDefaults::fallback(a.flag(0));
        let context = |context: ContextDefaults| {
            let mut shown = object(json!({"engageMode": context.engage_mode, "threads": context.threads,
                "unknownSenderPolicy": context.unknown_sender_policy}));
            shown.extend(context.engage_pattern.map(|pattern| ("engagePattern".into(), json!(pattern))));
            Value::Object(shown)
        };
        Ok(json!({"dm": context(dm), "group": context(group), "mentions": mentions}))
    });
    p.call("src/channels/channel-defaults.ts#resolveThreadPolicy", |a| {
        let wiring = a.value(0).as_i64().map(|flag| flag != 0);
        Ok(json!(a.parse::<ChannelDefaults>(1)?.honors_threads(wiring, a.flag(2), a.flag(3))))
    });
    p.call("src/modules/approvals/response-handler.ts#namespacedUserId", |a| {
        let raw = a.value(0);
        let response = Response {
            question_id: String::new(),
            instance: None,
            message_id: None,
            value: String::new(),
            user_id: text(&raw, "userId"),
            channel_type: text(&raw, "channelType").unwrap_or_default(),
            platform_id: String::new(),
            thread_id: None,
        };
        Ok(json!(response.user()))
    });
    p.call("src/modules/agent-to-agent/agent-route.ts#buildGateQuestion", |a| {
        Ok(json!(crate::agents::messages::gate_question(&a.text(0)?, &a.text(1)?, &a.text(2)?)))
    });
    p.call("src/delivery.ts#withPlatformMessageId", |a| {
        let sent = delivery::with_platform_message_id(&a.value(0), &a.text(2)?);
        // The original takes the text it was parsed from too, and gives that back if nothing changed.
        Ok(if sent == a.value(0) { a.value(1) } else { json!(jsrt::json::stringify(&sent)) })
    });
}

fn chat(raw: &Value) -> MessagingGroup {
    let field = |key: &str| text(raw, key).unwrap_or_default();
    MessagingGroup {
        id: field("id"),
        channel_type: field("channel_type"),
        platform_id: field("platform_id"),
        instance: field("instance"),
        name: text(raw, "name"),
        is_group: is_group(raw),
        unknown_sender_policy: field("unknown_sender_policy"),
        denied_at: None,
        detached_at: None,
        created_at: String::new(),
    }
}

fn session(raw: &Value) -> Session {
    let field = |key: &str| text(raw, key).unwrap_or_default();
    Session {
        id: field("id"),
        agent_group_id: field("agent_group_id"),
        messaging_group_id: text(raw, "messaging_group_id"),
        thread_id: text(raw, "thread_id"),
        agent_provider: None,
        status: field("status"),
        container_status: String::new(),
        last_active: text(raw, "last_active"),
        created_at: String::new(),
    }
}

fn conversations(p: &mut Probe) {
    p.call("src/db/sessions.ts#taskThreadId", |a| Ok(json!(task_thread_id(&a.text(0)?))));
    p.call("src/db/sessions.ts#isTaskThread", |a| Ok(json!(is_task_thread(a.opt_text(0).as_deref()))));
    p.call("src/modules/approvals/primitive.ts#approvalCardThread", |a| {
        Ok(json!(card_thread(&session(&a.value(0)), &chat(&a.value(1)))))
    });
    p.call("src/modules/agent-to-agent/db/agent-destinations.ts#normalizeName", |a| {
        Ok(json!(crate::db::destinations::normalize_name(&a.text(0)?)))
    });
    p.call("src/modules/scheduling/create.ts#taskNameSlug", |a| {
        Ok(json!(scheduling::name_slug(&a.opt_text(0).unwrap_or_default())))
    });
    p.call("src/modules/scheduling/recurrence.ts#scriptBackoffMinutes", |a| {
        Ok(json!(scheduling::backoff_minutes(usize::try_from(a.integer(0)?)?)))
    });

    const FAN: &str = "src/modules/cross-session-context/fan.ts";
    p.call(&format!("{FAN}#truncateEchoText"), |a| Ok(json!(echo::truncated(&a.text(0)?))));
    p.call(&format!("{FAN}#echoRowId"), |a| Ok(json!(echo::echo_id(&a.text(0)?, &a.text(1)?))));
    let label = |label: fn(&MessagingGroup, Option<&str>) -> String| {
        move |a: &Args| Ok(json!(label(&chat(&a.value(0)), a.opt_text(1).as_deref())))
    };
    p.call(&format!("{FAN}#buildEchoLabel"), label(echo::chat_label));
    p.call(&format!("{FAN}#buildSiblingEchoLabel"), label(echo::sibling_label));
    p.call(&format!("{FAN}#buildDeliveredEchoLabel"), |a| {
        Ok(json!(echo::delivered_label(&chat(&a.value(0)), a.flag(1))))
    });
    p.call(&format!("{FAN}#selectHotSessions"), |a| {
        let raw = list(&a.value(0));
        let Some(chat_id) = a.opt_text(1) else { return Ok(json!([])) };
        let now = a.get(2).map_or_else(|| Ok(jsrt::date::now()), |_| a.integer(2))?;
        let hot = echo::hot_sessions(raw.iter().map(session).collect(), &chat_id, now);
        let same = |session_: &Session| raw.iter().find(|raw| session(raw) == *session_).cloned();
        Ok(hot.iter().filter_map(same).collect())
    });
}

/// Definitions live as long as the program, as they do in the host.
fn fixed(text: String) -> &'static str {
    text.leak()
}

fn column(raw: &Value) -> Column {
    let name = fixed(text(raw, "name").unwrap_or_default());
    let mut column = match raw["type"].as_str() {
        Some("number") => Column::number(name, ""),
        Some("boolean") => Column::flag(name, ""),
        Some("json") => Column::json(name, ""),
        _ => Column::text(name, ""),
    };
    column.is_required = raw["required"] == true;
    column.fallback = match column.kind {
        Kind::Number => raw["default"].as_i64().map(Fallback::Number),
        _ => text(raw, "default").map(|text| Fallback::Text(fixed(text))),
    };
    column.choices = list(&raw["enum"]).iter().map(|c| fixed(jsrt::json::to_text(c))).collect::<Vec<_>>().leak();
    column
}

fn commands(p: &mut Probe) {
    p.call("src/cli/crud.ts#validateArgs", |a| {
        let columns: Vec<Column> = list(&a.value(0)).iter().map(column).collect();
        Ok(Value::Object(check_args(&columns, object(a.value(1)))?))
    });
}
