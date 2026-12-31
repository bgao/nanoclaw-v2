use anyhow::{Result, bail};
use jsrt::probe::{Args, Probe, set, to_value, undefined};
use jsrt::{Value, date, json};
use nanoclaw_core::mailbox::paths::Side;
use nanoclaw_core::mailbox::{self as m, MailboxSession, session_db};
use nanoclaw_core::session_echo::prune_echo_backlog;
use serde::Serialize;
use std::path::PathBuf;

pub fn register(p: &mut Probe) {
    model(p);
    sessions(p);
}

fn model(p: &mut Probe) {
    fn parser<T: Serialize + 'static>(p: &mut Probe, name: &str, parse: fn(&Value) -> Result<T>) {
        p.call(&format!("src/mailbox/model.ts#{name}"), move |a| to_value(parse(a.get(0).unwrap_or(&Value::Null))?));
    }
    parser(p, "parseIsoTimestamp", m::parse_iso_timestamp);
    parser(p, "parseInboundWrite", m::parse_inbound_write);
    parser(p, "parseInboundRecord", m::parse_inbound_record);
    parser(p, "parseOutboundWrite", m::parse_outbound_write);
    parser(p, "parseDirectOutboundWrite", m::parse_direct_outbound_write);
    parser(p, "parseOutboundRecord", m::parse_outbound_record);
    parser(p, "parseOutboundDelivery", m::parse_outbound_delivery);
    parser(p, "parseProcessingAckRecord", m::parse_processing_ack_record);
    parser(p, "parseDeliveryRecord", m::parse_delivery_record);
    parser(p, "parseDestinationRecord", m::parse_destination_record);
    parser(p, "parseSessionRoutingRecord", m::parse_session_routing_record);
    parser(p, "parseStateRecord", m::parse_state_record);
    parser(p, "parseContainerRecord", m::parse_container_record);
    parser(p, "parseTaskRecord", m::parse_task_record);
    parser(p, "parseTaskWrite", m::parse_task_write);
    p.call("src/mailbox/model.ts#createInboundRecord", |a| {
        to_value(m::create_inbound_record(&m::parse_inbound_write(&a.value(0))?, a.integer(1)?)?)
    });
    p.call("src/mailbox/model.ts#createTaskInboundRecord", |a| {
        to_value(m::create_task_inbound_record(&m::parse_task_write(&a.value(0))?, a.integer(1)?, &a.text(2)?)?)
    });
    p.call("src/mailbox/model.ts#createOutboundRecord", |a| {
        to_value(m::create_outbound_record(&m::parse_outbound_write(&a.value(0))?, a.integer(1)?, &a.text(2)?)?)
    });
    p.call("src/mailbox/model.ts#createDirectOutboundRecord", |a| {
        let write = m::parse_direct_outbound_write(&a.value(0))?;
        to_value(m::create_direct_outbound_record(&write, a.integer(1)?, &a.text(2)?)?)
    });
    p.call("src/mailbox/model.ts#outboundDelivery", |a| {
        to_value(m::outbound_delivery(&m::parse_outbound_record(&a.value(0))?)?)
    });
}

/// `openInboundDb` and the rest keep the path. The wrappers open a session on it.
fn sessions(p: &mut Probe) {
    const DB: &str = "src/mailbox/sqlite/session-db.ts";
    p.call(&format!("{DB}#ensureSchema"), |a| {
        let side = if a.text(1)? == "inbound" { Side::Inbound } else { Side::Outbound };
        session_db::ensure_schema(&PathBuf::from(a.text(0)?), side)?;
        Ok(undefined())
    });
    for (name, is_writable) in [("openInboundDb", true), ("openOutboundDb", false), ("openOutboundDbRw", true)] {
        p.call(&format!("{DB}#{name}"), move |a| {
            let path = PathBuf::from(a.text(0)?);
            drop(if is_writable { session_db::open_rw(&path) } else { session_db::open_read_only(&path) }?);
            a.keep(path)
        });
    }
    p.call(&format!("{DB}#migrateMessagesInTable"), |a| {
        session_db::migrate_messages_in_table(&session_db::open_rw(&a.handle::<PathBuf>(0)?)?)?;
        Ok(undefined())
    });
    p.call(&format!("{DB}#migrateDeliveredTable"), |a| {
        session_db::migrate_delivered_table(&session_db::open_rw(&a.handle::<PathBuf>(0)?)?)?;
        Ok(undefined())
    });
    p.call("src/mailbox/sqlite/index.ts#wrapSqliteInbound", |a| {
        a.keep(MailboxSession::open(&a.handle::<PathBuf>(0)?, "unused".as_ref())?)
    });
    p.call("src/mailbox/sqlite/index.ts#wrapSqliteOutbound", |a| {
        a.keep(MailboxSession::open(&a.handle::<PathBuf>(3)?, &a.handle::<PathBuf>(0)?)?)
    });
    p.call("src/modules/cross-session-context/prune.ts#pruneEchoBacklog", |a| {
        let now = a.value(1)["now"].as_i64().unwrap_or_else(date::now);
        Ok(json!(prune_echo_backlog(&*a.handle::<MailboxSession>(0)?, now)?))
    });
    inbound(p);
    outbound(p);
}

type Method = fn(&MailboxSession, &Args) -> Result<Value>;

/// Methods take their object first, so their own arguments start at 1.
fn methods(p: &mut Probe, list: &[(&str, Method)]) {
    for &(name, method) in list {
        p.call(name, move |a| method(&*a.handle::<MailboxSession>(0)?, a));
    }
}

fn done(result: Result<()>) -> Result<Value> {
    result.map(|()| undefined())
}

fn opt(value: Option<impl Serialize>) -> Result<Value> {
    value.map_or_else(|| Ok(undefined()), to_value)
}

fn task_update(value: &Value) -> m::TaskUpdate {
    let text = |key: &str| value.get(key).and_then(Value::as_str).map(String::from);
    let nullable = |key: &str| value.get(key).map(|v| v.as_str().map(String::from));
    m::TaskUpdate {
        prompt: text("prompt"),
        script: nullable("script"),
        schedule_timezone: text("scheduleTimezone"),
        recurrence: nullable("recurrence"),
        process_after: text("processAfter"),
    }
}

fn inbound(p: &mut Probe) {
    methods(
        p,
        &[
            ("setRouting", |s, a| done(s.set_routing(&m::parse_session_routing_record(&a.value(1))?))),
            ("replaceDestinations", |s, a| {
                let entries = a.parse::<Vec<Value>>(1)?;
                let entries: Vec<_> = entries.iter().map(m::parse_destination_record).collect::<Result<_>>()?;
                done(s.replace_destinations(&entries))
            }),
            ("insertMessage", |s, a| done(s.insert_message(&m::parse_inbound_write(&a.value(1))?))),
            ("countDueMessages", |s, _| Ok(json!(s.count_due_messages()?))),
            ("getDueInboundMessages", |s, _| to_value(s.due_inbound_messages()?)),
            ("markMessageFailed", |s, a| done(s.mark_message_failed(&a.text(1)?))),
            ("retryWithBackoff", |s, a| done(s.retry_with_backoff(&a.text(1)?, a.integer(2)?))),
            ("getMessageForRetry", |s, a| {
                let Some(status) = m::InboundStatus::from_name(&a.text(2)?) else { bail!("unknown status") };
                opt(s.message_for_retry(&a.text(1)?, status)?)
            }),
            ("getInboundRoute", |s, a| opt(s.inbound_route(&a.text(1)?)?)),
            ("applyProcessingAcks", |s, a| {
                let acks = a.parse::<Vec<Value>>(1)?;
                let acks: Vec<_> = acks.iter().map(m::parse_processing_ack_record).collect::<Result<_>>()?;
                done(s.apply_processing_acks(&acks))
            }),
            ("getDeliveredIds", |s, _| {
                let mut ids: Vec<_> = s.delivered_ids()?.into_iter().collect();
                ids.sort();
                Ok(set(ids))
            }),
            ("markDelivered", |s, a| done(s.mark_delivered(&a.text(1)?, a.opt_text(2).as_deref()))),
            ("markDeliveryFailed", |s, a| done(s.mark_delivery_failed(&a.text(1)?))),
            ("getInboundSourceSessionId", |s, a| Ok(json!(s.inbound_source_session_id(&a.text(1)?)?))),
            ("getMostRecentPeerSourceSessionId", |s, a| Ok(json!(s.most_recent_peer_source_session_id(&a.text(1)?)?))),
            ("hasMessagesFromOtherAgents", |s, a| Ok(json!(s.has_messages_from_other_agents(&a.text(1)?)?))),
            ("wakeEvidence", |s, _| to_value(s.wake_evidence()?)),
            ("insertTask", |s, a| done(s.insert_task(&m::parse_task_write(&a.value(1))?))),
            ("armNextTask", |s, a| done(s.arm_next_task(&a.text(1)?, &m::parse_task_write(&a.value(2))?))),
            ("cancelTask", |s, a| Ok(json!(s.cancel_task(a.opt_text(1).as_deref())?))),
            ("pauseTask", |s, a| Ok(json!(s.pause_task(&a.text(1)?)?))),
            ("resumeTask", |s, a| Ok(json!(s.resume_task(&a.text(1)?)?))),
            ("deleteTask", |s, a| Ok(json!(s.delete_task(&a.text(1)?)?))),
            ("updateTask", |s, a| Ok(json!(s.update_task(&a.text(1)?, &task_update(&a.value(2)))?))),
            ("listLiveTasks", |s, a| {
                let status = a.opt_text(1).and_then(|name| m::LiveTaskStatus::from_name(&name));
                to_value(s.list_live_tasks(status)?)
            }),
            ("getTask", |s, a| opt(s.get_task(&a.text(1)?)?)),
            ("getTaskStats", |s, a| to_value(s.task_stats(&a.text(1)?)?)),
            ("getCompletedRecurring", |s, _| to_value(s.completed_recurring()?)),
            ("trailingFailedRuns", |s, a| Ok(json!(s.trailing_failed_runs(&a.text(1)?)?))),
            ("clearRecurrence", |s, a| done(s.clear_recurrence(&a.text(1)?))),
            ("countLiveTasks", |s, _| Ok(json!(s.count_live_tasks()?))),
            ("prunePendingMessages", |s, a| {
                Ok(json!(s.prune_pending_messages(&a.text(1)?, &a.text(2)?, a.integer(3)?)?))
            }),
            ("getInboundHistory", |s, a| to_value(s.inbound_history(a.integer(1)?)?)),
            ("getConversationRoot", |s, _| opt(s.conversation_root()?)),
            ("findTaskBySeriesSlug", |s, a| opt(s.find_task_by_series_slug(&a.text(1)?)?)),
        ],
    );
}

fn outbound(p: &mut Probe) {
    methods(
        p,
        &[
            ("getTerminalProcessingAcks", |s, _| to_value(s.terminal_processing_acks()?)),
            ("getProcessingClaims", |s, _| to_value(s.processing_claims()?)),
            ("deleteOrphanProcessingClaims", |s, _| Ok(json!(s.delete_orphan_processing_claims()?))),
            ("getContainerState", |s, _| to_value(s.container_state()?)),
            ("getDueMessages", |s, a| {
                let exclude = a.value(1)["v"].as_array().cloned().unwrap_or_default();
                let exclude = exclude.iter().filter_map(Value::as_str).map(String::from).collect();
                to_value(s.due_messages(&exclude)?)
            }),
            ("writeDirect", |s, a| done(s.write_direct(&m::parse_direct_outbound_write(&a.value(1))?))),
            ("getOutboundHistory", |s, a| to_value(s.outbound_history(a.integer(1)?)?)),
            ("getTopLevelOutbound", |s, a| to_value(s.top_level_outbound(a.integer(1)?)?)),
            ("hasMessagesToOtherAgents", |s, a| Ok(json!(s.has_messages_to_other_agents(&a.text(1)?)?))),
        ],
    );
}
