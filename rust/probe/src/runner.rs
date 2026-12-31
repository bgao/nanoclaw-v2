use jsrt::probe::{Args, Probe};
use jsrt::{Map, Value, json, string};
use nanoclaw_core::mailbox::{
    DestinationRecord, DestinationTarget, InboundKind, InboundRecord, InboundStatus, OutboundRecord,
};
use nanoclaw_runner::mcp_config::McpServer;
use nanoclaw_runner::poll_loop::delivery::{TaskBlock, unresolved_tail_start};
use nanoclaw_runner::poll_loop::nudges;
use nanoclaw_runner::provider::claude::{classify_rate_limit, config as claude, refusal};
use nanoclaw_runner::{compact, config::RunnerConfig, formatter, mcp_config, memory, upload_trace};

pub fn register(p: &mut Probe) {
    formatting(p);
    nudging(p);
    configuration(p);
    provider(p);
}

fn text(row: &Value, key: &str) -> Option<String> {
    row[key].as_str().map(String::from)
}

/// A row as the original's functions take it.
fn inbound(row: &Value) -> InboundRecord {
    InboundRecord {
        id: text(row, "id").unwrap_or_default(),
        sequence: row["seq"].as_i64(),
        kind: text(row, "kind").and_then(|kind| InboundKind::from_name(&kind)).unwrap_or(InboundKind::Chat),
        timestamp: text(row, "timestamp").unwrap_or_default(),
        status: InboundStatus::Pending,
        process_after: text(row, "process_after"),
        recurrence: text(row, "recurrence"),
        series_id: text(row, "series_id"),
        tries: 0,
        trigger: row["trigger"] == 1,
        platform_id: text(row, "platform_id"),
        channel_type: text(row, "channel_type"),
        thread_id: text(row, "thread_id"),
        content: text(row, "content").unwrap_or_default(),
        source_session_id: None,
        on_wake: false,
    }
}

fn items(args: &Args, at: usize) -> Vec<Value> {
    args.value(at).as_array().cloned().unwrap_or_default()
}

fn texts(args: &Args, at: usize) -> Vec<String> {
    items(args, at).iter().map(json::to_text).collect()
}

fn formatting(p: &mut Probe) {
    fn check(p: &mut Probe, symbol: &str, check: fn(&InboundRecord) -> bool) {
        p.call(&format!("container/agent-runner/src/{symbol}"), move |a| Ok(json!(check(&inbound(&a.value(0))))));
    }
    check(p, "formatter.ts#isSessionEcho", formatter::is_session_echo);
    check(p, "formatter.ts#isFailureNotice", formatter::is_failure_notice);
    check(p, "formatter.ts#isClearCommand", formatter::is_clear_command);
    check(p, "upload-trace.ts#isUploadTraceCommand", upload_trace::is_upload_trace_command);
    p.call("container/agent-runner/src/formatter.ts#extractRouting", |a| {
        let routing = formatter::extract_routing(&items(a, 0).iter().map(inbound).collect::<Vec<_>>());
        Ok(json!({
            "platformId": routing.route.platform_id,
            "channelType": routing.route.channel_type,
            "threadId": routing.route.thread_id,
            "inReplyTo": routing.route.in_reply_to,
            "taskRun": routing.task_run,
            "failureNoticeWake": routing.failure_notice_wake,
        }))
    });
    p.call("container/agent-runner/src/formatter.ts#stripInternalTags", |a| {
        Ok(json!(formatter::strip_internal_tags(&a.text(0)?)))
    });
    p.call("container/agent-runner/src/formatter.ts#stripLegacyTaskContract", |a| {
        Ok(json!(formatter::strip_legacy_task_contract(&a.text(0)?)))
    });
    p.call("container/agent-runner/src/harness-tag-strip.ts#stripHarnessTagArtifacts", |a| {
        Ok(json!(formatter::strip_harness_tags(&a.text(0)?)))
    });
}

fn nudging(p: &mut Probe) {
    const LOOP: &str = "container/agent-runner/src/poll-loop.ts";
    p.call(&format!("{LOOP}#unresolvedTailStart"), |a| {
        let input = a.text(0)?;
        Ok(json!(string::len(&input[..unresolved_tail_start(&input)])))
    });
    p.call(&format!("{LOOP}#buildNoAnswerNudge"), |a| Ok(json!(nudges::no_answer(&a.text(0)?))));
    p.call(&format!("{LOOP}#buildTaskBlockNudge"), |a| {
        let blocks = items(a, 0);
        let blocks = blocks.iter().map(|block| TaskBlock {
            to: text(block, "to").unwrap_or_default(),
            body: text(block, "body").unwrap_or_default(),
        });
        Ok(json!(nudges::task_blocks(&blocks.collect::<Vec<_>>(), &a.text(1)?)))
    });
    p.call(&format!("{LOOP}#buildInformedWrapNudge"), |a| {
        let rows = items(a, 0);
        let rows = rows.iter().map(|row| OutboundRecord {
            id: text(row, "id").unwrap_or_default(),
            sequence: row["seq"].as_i64(),
            in_reply_to: None,
            timestamp: String::new(),
            deliver_after: None,
            recurrence: None,
            kind: "chat".into(),
            platform_id: text(row, "platform_id"),
            channel_type: text(row, "channel_type"),
            thread_id: None,
            content: text(row, "content").unwrap_or_default(),
        });
        let destinations = items(a, 2);
        let destinations = destinations.iter().map(|destination| DestinationRecord {
            name: text(destination, "name").unwrap_or_default(),
            display_name: text(destination, "displayName"),
            target: match text(destination, "agentGroupId") {
                Some(agent_group_id) => DestinationTarget::Agent { agent_group_id },
                None => DestinationTarget::Channel {
                    channel_type: text(destination, "channelType").unwrap_or_default(),
                    platform_id: text(destination, "platformId").unwrap_or_default(),
                },
            },
        });
        Ok(json!(nudges::informed_wrap(&rows.collect::<Vec<_>>(), &a.text(1)?, &destinations.collect::<Vec<_>>())))
    });

    const COMPACT: &str = "container/agent-runner/src/compact-instructions.ts";
    p.call(&format!("{COMPACT}#buildDeliverySentences"), |a| {
        Ok(json!(compact::delivery_sentences(&texts(a, 0), a.opt_text(1).as_deref())))
    });
    p.call(&format!("{COMPACT}#buildPostCompactionReminder"), |a| {
        Ok(json!(compact::post_compaction_reminder(&texts(a, 0), a.opt_text(1).as_deref())))
    });
    p.call(&format!("{COMPACT}#buildCompactInstructions"), |a| {
        Ok(json!(compact::compact_instructions(&texts(a, 0), a.opt_text(1).as_deref())))
    });
    p.call("container/agent-runner/src/memory/context-files.ts#composeMemorySection", |a| {
        Ok(json!(memory::files::compose_section(&a.text(0)?, &a.text(1)?)))
    });
    p.call("container/agent-runner/src/memory/session-hook.ts#withMemoryBudget", |a| {
        let hook = memory::MemoryHook {
            command: text(&a.value(0), "command").unwrap_or_default(),
            replaces: a.value(0)["legacyCommands"].as_array().into_iter().flatten().map(json::to_text).collect(),
        };
        let hook = hook.with_budget(a.get(1).and_then(Value::as_u64).map(|budget| budget as usize));
        Ok(json!({ "command": hook.command, "legacyCommands": hook.replaces, "sources": a.value(0)["sources"] }))
    });
}

fn servers(value: &Value) -> Vec<(String, McpServer)> {
    let servers = value.as_object().into_iter().flatten();
    servers.map(|(name, server)| (name.clone(), McpServer::from_value(server))).collect()
}

/// The port writes out empty `args` and `env` that the original leaves away. They mean the same.
fn without_blanks(given: &Value, mut server: Value) -> Value {
    for (key, blank) in [("args", json!([])), ("env", json!({}))] {
        if given.get(key).is_none() && server.get(key) == Some(&blank) {
            server.as_object_mut().map(|server| server.shift_remove(key));
        }
    }
    server
}

fn configuration(p: &mut Probe) {
    p.call("container/agent-runner/src/config.ts#runnerConfigFromRaw", |a| {
        let raw = a.value(0);
        let config = RunnerConfig::from_raw(&raw);
        let mcp_servers: Map<String, Value> = (config.mcp_servers.iter())
            .map(|(name, server)| (name.clone(), without_blanks(&raw["mcpServers"][name], server.to_value())))
            .collect();
        let mut out = json!({
            "provider": config.provider,
            "assistantName": config.assistant_name.unwrap_or_default(),
            // The port reads neither of these: nothing uses them.
            "groupName": raw["groupName"].as_str().unwrap_or(""),
            "agentGroupId": raw["agentGroupId"].as_str().unwrap_or(""),
            "maxMessagesPerPrompt": config.max_messages_per_prompt,
            "mcpServers": mcp_servers,
        });
        for (key, value) in [("model", config.model), ("effort", config.effort), ("speed", config.speed)] {
            if let Some(value) = value {
                out[key] = value.into();
            }
        }
        Ok(out)
    });
    p.call("container/agent-runner/src/plugin-mcp.ts#resolvePluginServer", |a| {
        let (given, resolved) = (a.value(0), McpServer::from_value(&a.value(0)).resolve_plugin().to_value());
        Ok(if given.get("pluginRoot").is_some() { resolved } else { without_blanks(&given, resolved) })
    });
    p.call("container/agent-runner/src/providers/cwd-shim.ts#shimCwd", |a| {
        Ok(without_blanks(&a.value(0), McpServer::from_value(&a.value(0)).without_cwd().to_value()))
    });
    p.call("container/agent-runner/src/providers/cwd-shim.ts#cwdWrappedArgv", |a| {
        Ok(json!(mcp_config::cwd_wrapped_argv(&a.text(0)?, &a.text(1)?, &texts(a, 2))))
    });
}

fn provider(p: &mut Probe) {
    const CONFIG: &str = "container/agent-runner/src/providers/claude-config.ts";
    p.call(&format!("{CONFIG}#mcpAllowPattern"), |a| Ok(json!(claude::mcp_allow_pattern(&a.text(0)?))));
    p.call(&format!("{CONFIG}#resolveClaudeMcpServers"), |a| {
        let input = a.value(0);
        let (mut servers, allowed) = claude::mcp_servers(servers(&input));
        for (name, server) in &mut servers {
            *server = without_blanks(&input[name], server.take());
        }
        Ok(json!({ "mcpServers": servers, "allowedTools": allowed }))
    });
    // The port has one function for the settings of both.
    p.call(&format!("{CONFIG}#resolveClaudeInference"), |a| {
        let input = a.value(0);
        let mut out = Map::new();
        for key in ["model", "effort"] {
            out.extend(input.get(key).map(|value| (key.to_string(), value.clone())));
        }
        let mut settings = claude::settings(input["speed"].as_str());
        settings.retain(|key, _| key == "fastMode");
        if !settings.is_empty() {
            out.insert("settings".into(), settings.into());
        }
        Ok(out.into())
    });
    p.call(&format!("{CONFIG}#resolveClaudeExecutionPolicy"), |_| {
        Ok(json!({
            "permissionMode": "bypassPermissions",
            "allowDangerouslySkipPermissions": true,
            "disallowedTools": claude::DISALLOWED_TOOLS,
            "settings": claude::settings(None),
        }))
    });
    p.call("container/agent-runner/src/providers/claude.ts#classifyRateLimitEvent", |a| {
        Ok(classify_rate_limit(&a.value(0)).map_or(
            Value::Null,
            |(message, classification)| json!({ "message": message, "classification": classification }),
        ))
    });
    const REFUSAL: &str = "container/agent-runner/src/providers/claude-refusal.ts";
    p.call(&format!("{REFUSAL}#isSafeguardRefusalText"), |a| {
        Ok(json!(a.opt_text(0).is_some_and(|text| refusal::is_refusal_text(&text))))
    });
    p.call(&format!("{REFUSAL}#isResumeRejectedText"), |a| {
        Ok(json!(a.opt_text(0).is_some_and(|text| refusal::is_resume_rejected(&text))))
    });
}
