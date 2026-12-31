use crate::Shared;
use jsrt::probe::{Args, Probe, date, or_undefined, to_value};
use jsrt::{Value, json};
use nanoclaw_core::{
    approval_card, ask_question, attachments, card_parts, card_text, config, env, group_folder, install_slug,
    platform_id, slash_command, task_content, telegram_markdown, timezone,
};

pub fn register(p: &mut Probe) {
    p.call("src/attachment-naming.ts#extForMime", |a| {
        Ok(json!(attachments::ext_for_mime(&a.opt_text(0).unwrap_or_default())))
    });
    p.call("src/attachment-naming.ts#deriveAttachmentName", |a| {
        Ok(json!(attachments::derive_attachment_name(&a.value(0))))
    });
    p.call("src/attachment-safety.ts#isSafeAttachmentName", |a| {
        Ok(json!(a.opt_text(0).is_some_and(|name| attachments::is_safe_attachment_name(&name))))
    });
    p.call("src/attachment-safety.ts#inboxFolderName", |a| {
        Ok(json!(a.opt_text(0).and_then(|id| attachments::inbox_folder_name(&id))))
    });

    p.call("src/card-text.ts#escapeInvisibles", |a| Ok(json!(card_text::escape_invisibles(&a.text(0)?))));
    p.call("src/card-text.ts#quoteForCard", |a| Ok(json!(card_text::quote_for_card(&a.text(0)?))));
    p.call("src/card-text.ts#fenceForCard", |a| {
        let max = a.get(1).and_then(Value::as_u64).map(|max| max as usize);
        Ok(json!(card_text::fence_for_card(&a.text(0)?, max)))
    });

    let paths = ["src/channels/card-parts.ts", "container/agent-runner/src/mcp-tools/card-parts.ts"];
    p.both(paths, "isRecord", |a| Ok(json!(a.get(0).is_some_and(card_parts::is_record))));
    p.both(paths, "isCardPart", |a| Ok(json!(card_parts::is_card_part(&a.value(0)))));
    p.both(paths, "cardProblems", |a| Ok(json!(card_parts::card_problems(&a.value(0)))));

    p.call("src/channels/ask-question.ts#normalizeOption", |a| to_value(ask_question::normalize_option(&a.value(0))));
    p.call("src/channels/ask-question.ts#normalizeOptions", |a| {
        to_value(ask_question::normalize_options(a.value(0).as_array().map_or(&[], Vec::as_slice)))
    });
    p.call("src/channels/ask-question.ts#cardQuestionTooLong", |a| {
        let max = a.get(2).and_then(Value::as_u64).map_or(ask_question::MAX_CARD_QUESTION_LENGTH, |max| max as usize);
        Ok(or_undefined(ask_question::card_question_too_long(&a.text(0)?, &a.text(1)?, max)))
    });
    p.call("src/channels/telegram-markdown-sanitize.ts#sanitizeTelegramLegacyMarkdown", |a| {
        Ok(json!(telegram_markdown::sanitize_telegram_legacy_markdown(&a.text(0)?)))
    });
    p.call("src/platform-id.ts#namespacedPlatformId", |a| {
        Ok(json!(platform_id::namespaced_platform_id(&a.text(0)?, &a.text(1)?)))
    });

    p.call("src/gateway-approval-summary.ts#markedCut", |a| {
        Ok(json!(approval_card::marked_cut(&a.text(0)?, usize::try_from(a.integer(1)?).unwrap_or(0))))
    });
    p.call("src/gateway-approval-summary.ts#normalizeGatewayApprovalSummary", |a| {
        Ok(approval_card::normalize_gateway_approval_summary(&a.value(0), a.get(1)))
    });
    p.call("src/gateway-approval-presentation.ts#gatewayApprovalPresentation", |a| {
        to_value(approval_card::gateway_approval_presentation(&a.value(0))?)
    });

    p.call("src/group-folder.ts#isValidGroupFolder", |a| {
        Ok(json!(group_folder::is_valid_group_folder(&a.opt_text(0).unwrap_or_default())))
    });
    p.call("src/group-folder.ts#assertValidGroupFolder", |a| {
        let folder = a.text(0)?;
        group_folder::assert_valid_group_folder(&folder, &a.opt_text(1).unwrap_or_else(|| folder.clone()))?;
        Ok(jsrt::probe::undefined())
    });

    p.call("src/modules/scheduling/task-content.ts#parseTaskContent", |a| {
        to_value(task_content::parse_task_content(&a.text(0)?))
    });
    p.call("src/slash-command.ts#commandText", |a| Ok(json!(slash_command::command_text(&a.text(0)?))));
    p.call("src/slash-command.ts#slashCommandName", |a| Ok(json!(slash_command::slash_command_name(&a.text(0)?))));
    p.call("src/slash-command.ts#withoutBotSuffix", |a| Ok(json!(slash_command::without_bot_suffix(&a.text(0)?))));

    let paths = ["src/timezone.ts", "container/agent-runner/src/timezone.ts"];
    p.both(paths, "formatLocalStamp", |a| Ok(json!(timezone::format_local_stamp(a.date(0), &a.text(1)?))));
    p.both(paths, "formatLocalTime", |a| Ok(json!(timezone::format_local_time(&a.text(0)?, &a.text(1)?))));
    p.both(paths, "isIanaTimezone", |a| Ok(json!(a.opt_text(0).is_some_and(|tz| timezone::is_iana_timezone(&tz)))));
    p.both(paths, "isValidTimezone", |a| Ok(json!(a.opt_text(0).is_some_and(|tz| timezone::is_valid_timezone(&tz)))));
    p.both(paths, "normalizeStoredTimezone", |a| {
        Ok(or_undefined(a.opt_text(0).and_then(|tz| timezone::normalize_stored_timezone(&tz))))
    });
    p.both(paths, "parseZonedToUtc", |a| Ok(date(timezone::parse_zoned_to_utc(&a.text(0)?, &a.text(1)?))));
    p.both(paths, "resolveTimezone", |a| Ok(json!(timezone::resolve_timezone(&a.opt_text(0).unwrap_or_default()))));
    p.call("src/timezone.ts#hasExplicitOffset", |a| Ok(json!(timezone::has_explicit_offset(&a.text(0)?))));
    p.call("src/timezone.ts#isSameTimezone", |a| Ok(json!(timezone::is_same_timezone(&a.text(0)?, &a.text(1)?))));

    fn root(a: &Args) -> std::io::Result<std::path::PathBuf> {
        a.opt_text(1).map_or_else(std::env::current_dir, |root| Ok(root.into()))
    }
    p.call("src/env.ts#readEnvFile", |a| {
        let keys: Vec<String> = a.parse(0)?;
        let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
        to_value(env::read_env_file(&keys, &root(a)?))
    });
    p.call("src/env.ts#envValue", |a| Ok(or_undefined(env::env_value(&a.text(0)?, &root(a)?))));
    p.call("src/config.ts#getWebhookPort", |_| Ok(json!(config::Config::load()?.webhook_port()?)));
    p.call("src/config.ts#getWebhookHost", |_| Ok(json!(config::Config::load()?.webhook_host()?)));

    fn slug(p: &mut Probe, name: &str, read: fn(&std::path::Path) -> anyhow::Result<String>) {
        p.call(&format!("src/install-slug.ts#{name}"), move |a| {
            let root = a.opt_text(0).map_or_else(std::env::current_dir, |root| Ok(root.into()))?;
            Ok(json!(read(&root)?))
        });
    }
    slug(p, "getInstallSlug", install_slug::install_slug);
    slug(p, "getLaunchdLabel", install_slug::launchd_label);
    slug(p, "getSystemdUnit", install_slug::systemd_unit);
    slug(p, "getContainerImageBase", install_slug::container_image_base);
    slug(p, "getDefaultContainerImage", install_slug::default_container_image);
    config_values(p);
}

/// The settings of a folder and environment, read as `{"get": "src/config.ts#NAME"}`.
fn config_values(p: &mut Probe) {
    fn value(p: &mut Probe, name: &str, read: impl Fn(&config::Config) -> anyhow::Result<Value> + 'static) {
        p.call(&format!("src/config.ts#{name}"), move |_| read(&config::Config::load()?));
    }
    value(p, "DEFAULT_AGENT_PROVIDER", |c| Ok(json!(c.default_agent_provider())));
    value(p, "DEFAULT_MODEL", |c| Ok(json!(c.default_model())));
    value(p, "FAST_MODE", |c| Ok(json!(c.fast_mode())));
    value(p, "MOUNT_ALLOWLIST_PATH", |c| Ok(json!(c.mount_allowlist_path())));
    value(p, "SENDER_ALLOWLIST_PATH", |c| Ok(json!(c.sender_allowlist_path())));
    value(p, "STORE_DIR", |c| Ok(json!(c.store_dir())));
    value(p, "GROUPS_DIR", |c| Ok(json!(c.groups_dir())));
    value(p, "DATA_DIR", |c| Ok(json!(c.data_dir())));
    value(p, "CENTRAL_DB_PATH", |c| Ok(json!(c.central_db_path())));
    value(p, "TEMPLATES_DIR", |c| Ok(json!(c.templates_dir())));
    value(p, "CONTAINER_IMAGE_BASE", |c| Ok(json!(c.container_image_base()?)));
    value(p, "CONTAINER_IMAGE", |c| Ok(json!(c.container_image()?)));
    value(p, "INSTALL_SLUG", |c| Ok(json!(c.install_slug()?)));
    value(p, "CONTAINER_INSTALL_LABEL", |c| Ok(json!(c.container_install_label()?)));
    value(p, "CONTAINER_CPU_LIMIT", |c| Ok(json!(c.container_cpu_limit())));
    value(p, "CONTAINER_MEMORY_LIMIT", |c| Ok(json!(c.container_memory_limit())));
    value(p, "CONTAINER_PIDS_LIMIT", |c| Ok(json!(c.container_pids_limit())));
    value(p, "EGRESS_LOCKDOWN", |c| Ok(json!(c.egress_lockdown())));
    value(p, "EGRESS_NETWORK", |c| Ok(json!(c.egress_network())));
    value(p, "ABSOLUTE_CEILING_MS_RAW", |c| Ok(json!(c.absolute_ceiling_ms_raw())));
    value(p, "CLAIM_STUCK_MS_RAW", |c| Ok(json!(c.claim_stuck_ms_raw())));
    value(p, "TIMEZONE", |c| Ok(json!(c.timezone())));
}
