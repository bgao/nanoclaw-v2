//! The contract for every record kept in an agent mailbox. Every value that
//! crosses a process boundary goes through one of these parsers.
use anyhow::{Result, anyhow, bail};
use jsrt::{Map, Value, date};
use serde::Serialize;

/// A closed set of names, stored and compared as text.
macro_rules! names {
    ($(#[$doc:meta])* $name:ident { $($variant:ident = $text:literal),+ $(,)? }) => {
        $(#[$doc])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum $name { $($variant),+ }
        impl $name {
            pub fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $text),+ }
            }
            pub fn from_name(name: &str) -> Option<Self> {
                match name { $($text => Some(Self::$variant),)+ _ => None }
            }
        }
        impl Serialize for $name {
            fn serialize<S: serde::Serializer>(&self, to: S) -> Result<S::Ok, S::Error> {
                to.serialize_str(self.as_str())
            }
        }
    };
}
pub(crate) use names;

names!(InboundKind { Chat = "chat", ChatSdk = "chat-sdk", Task = "task", Webhook = "webhook", System = "system" });
names!(InboundStatus {
    Pending = "pending",
    Paused = "paused",
    Processing = "processing",
    Completed = "completed",
    Failed = "failed",
    Cancelled = "cancelled",
});
names!(TaskStatus {
    Pending = "pending",
    Paused = "paused",
    Completed = "completed",
    Failed = "failed",
    Cancelled = "cancelled",
});
names!(LiveTaskStatus { Pending = "pending", Paused = "paused" });
names!(ProcessingStatus {
    Processing = "processing",
    Completed = "completed",
    Failed = "failed",
    ScriptSkipError = "script-skip:error",
});
names!(DeliveryStatus { Delivered = "delivered", Failed = "failed" });

/// ts: src/mailbox/model.ts#parseIsoTimestamp
///
/// Accepts only the exact shape `Date.prototype.toISOString()` writes.
pub fn parse_iso_timestamp(value: &Value) -> Result<String> {
    let text =
        value.as_str().filter(|text| date::parse(text).is_some_and(|ms| date::to_iso(ms).as_deref() == Some(*text)));
    text.map(String::from).ok_or_else(|| anyhow!("invalid ISO-8601 UTC timestamp"))
}

/// A field a writer may leave out (`None`) or set to null (`Some(None)`).
pub type Maybe<T> = Option<Option<T>>;

macro_rules! record {
    ($(#[$doc:meta])* $name:ident { $($(#[$meta:meta])* $field:ident: $type:ty),+ $(,)? }) => {
        $(#[$doc])*
        #[derive(Clone, Debug, PartialEq, Serialize)]
        #[serde(rename_all = "camelCase")]
        pub struct $name { $($(#[$meta])* pub $field: $type),+ }
    };
}

record!(InboundWrite {
    id: String,
    kind: InboundKind,
    timestamp: String,
    platform_id: Option<String>,
    channel_type: Option<String>,
    thread_id: Option<String>,
    content: String,
    process_after: Option<String>,
    recurrence: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    trigger: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_session_id: Maybe<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    on_wake: Option<bool>,
});
record!(InboundRecord {
    id: String,
    sequence: Option<i64>,
    kind: InboundKind,
    timestamp: String,
    status: InboundStatus,
    process_after: Option<String>,
    recurrence: Option<String>,
    series_id: Option<String>,
    tries: i64,
    trigger: bool,
    platform_id: Option<String>,
    channel_type: Option<String>,
    thread_id: Option<String>,
    content: String,
    source_session_id: Option<String>,
    on_wake: bool,
});
record!(OutboundWrite {
    id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    in_reply_to: Maybe<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    deliver_after: Maybe<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    recurrence: Maybe<String>,
    kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    platform_id: Maybe<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    channel_type: Maybe<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thread_id: Maybe<String>,
    content: String,
});
record!(DirectOutboundWrite {
    id: String,
    kind: String,
    platform_id: Option<String>,
    channel_type: Option<String>,
    thread_id: Option<String>,
    content: String,
});
record!(OutboundRecord {
    id: String,
    sequence: Option<i64>,
    in_reply_to: Option<String>,
    timestamp: String,
    deliver_after: Option<String>,
    recurrence: Option<String>,
    kind: String,
    platform_id: Option<String>,
    channel_type: Option<String>,
    thread_id: Option<String>,
    content: String,
});
record!(OutboundDelivery {
    id: String,
    kind: String,
    platform_id: Option<String>,
    channel_type: Option<String>,
    thread_id: Option<String>,
    content: String,
    in_reply_to: Option<String>,
});
record!(ProcessingAckRecord { message_id: String, status: ProcessingStatus, status_changed: String });
record!(DeliveryRecord {
    message_out_id: String,
    platform_message_id: Option<String>,
    status: DeliveryStatus,
    delivered_at: String,
});
record!(SessionRoutingRecord { channel_type: Option<String>, platform_id: Option<String>, thread_id: Option<String> });
record!(StateRecord { key: String, value: String, updated_at: String });
record!(ContainerRecord {
    current_tool: Option<String>,
    tool_declared_timeout_ms: Option<i64>,
    tool_started_at: Option<String>,
    updated_at: String,
});
record!(TaskWrite {
    id: String,
    series_id: String,
    process_after: Option<String>,
    recurrence: Option<String>,
    content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<LiveTaskStatus>,
});
record!(TaskRecord {
    id: String,
    series_id: Option<String>,
    status: TaskStatus,
    process_after: Option<String>,
    recurrence: Option<String>,
    content: String,
    timestamp: String,
    tries: i64,
    sequence: i64,
});

/// Where a named destination leads.
#[derive(Clone, Debug, PartialEq)]
pub enum DestinationTarget {
    Channel { channel_type: String, platform_id: String },
    Agent { agent_group_id: String },
}

#[derive(Clone, Debug, PartialEq)]
pub struct DestinationRecord {
    pub name: String,
    pub display_name: Option<String>,
    pub target: DestinationTarget,
}

impl DestinationRecord {
    /// `type`, `channel_type`, `platform_id`, `agent_group_id`, as every store keeps them.
    pub fn columns(&self) -> (&'static str, Option<&str>, Option<&str>, Option<&str>) {
        match &self.target {
            DestinationTarget::Channel { channel_type, platform_id } => {
                ("channel", Some(channel_type), Some(platform_id), None)
            }
            DestinationTarget::Agent { agent_group_id } => ("agent", None, None, Some(agent_group_id)),
        }
    }
}

impl Serialize for DestinationRecord {
    fn serialize<S: serde::Serializer>(&self, to: S) -> Result<S::Ok, S::Error> {
        let (kind, channel_type, platform_id, agent_group_id) = self.columns();
        jsrt::json!({
            "name": self.name, "displayName": self.display_name, "type": kind,
            "channelType": channel_type, "platformId": platform_id, "agentGroupId": agent_group_id,
        })
        .serialize(to)
    }
}

/// Reads the fields of one untrusted record, with the errors every reader shares.
struct Fields<'a>(&'a Map<String, Value>);

const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;

impl<'a> Fields<'a> {
    fn strict(value: &'a Value, name: &str, keys: &[&str]) -> Result<Self> {
        let Some(record) = value.as_object() else { bail!("invalid {name}: expected object") };
        if let Some(key) = record.keys().find(|key| !keys.contains(&key.as_str())) {
            bail!("invalid {name}: unknown field {key}");
        }
        if let Some((key, _)) = record.iter().find(|(_, field)| nested(field)) {
            bail!("invalid {name}: nested field {key}");
        }
        Ok(Self(record))
    }
    fn get(&self, key: &str) -> Option<&'a Value> {
        self.0.get(key).filter(|value| !is_undefined(value))
    }
    fn text(&self, key: &str) -> Result<String> {
        let value = self.get(key).and_then(Value::as_str);
        value.map(String::from).ok_or_else(|| anyhow!("invalid mailbox field {key}: expected string"))
    }
    fn nullable_text(&self, key: &str) -> Result<Option<String>> {
        match self.get(key) {
            Some(Value::Null) => Ok(None),
            Some(Value::String(text)) => Ok(Some(text.clone())),
            _ => bail!("invalid mailbox field {key}: expected string or null"),
        }
    }
    fn maybe_text(&self, key: &str) -> Result<Maybe<String>> {
        self.get(key).map(|_| self.nullable_text(key)).transpose()
    }
    fn timestamp(&self, key: &str) -> Result<String> {
        parse_iso_timestamp(&Value::String(self.text(key)?))
            .map_err(|_| anyhow!("invalid mailbox field {key}: expected ISO-8601 UTC timestamp"))
    }
    fn nullable_timestamp(&self, key: &str) -> Result<Option<String>> {
        if self.get(key) == Some(&Value::Null) { Ok(None) } else { self.timestamp(key).map(Some) }
    }
    fn maybe_timestamp(&self, key: &str) -> Result<Maybe<String>> {
        self.get(key).map(|_| self.nullable_timestamp(key)).transpose()
    }
    fn integer(&self, key: &str) -> Result<i64> {
        let value = self.get(key).and_then(Value::as_i64).filter(|n| (0..=MAX_SAFE_INTEGER).contains(n));
        value.ok_or_else(|| anyhow!("invalid mailbox field {key}: expected nonnegative integer"))
    }
    fn nullable_integer(&self, key: &str) -> Result<Option<i64>> {
        if self.get(key) == Some(&Value::Null) {
            return Ok(None);
        }
        self.integer(key).map(Some).map_err(|error| anyhow!("{error} or null"))
    }
    fn flag(&self, key: &str) -> Result<bool> {
        let value = self.get(key).and_then(Value::as_bool);
        value.ok_or_else(|| anyhow!("invalid mailbox field {key}: expected boolean"))
    }
    fn maybe_flag(&self, key: &str) -> Result<Option<bool>> {
        self.get(key).map(|_| self.flag(key)).transpose()
    }
    fn name<T>(&self, key: &str, from_name: fn(&str) -> Option<T>) -> Result<T> {
        let value = self.get(key).and_then(Value::as_str).and_then(from_name);
        value.ok_or_else(|| anyhow!("invalid mailbox field {key}: unexpected value"))
    }
}

fn is_undefined(value: &Value) -> bool {
    value.get("$").is_some_and(|tag| tag == "undefined")
}

fn nested(value: &Value) -> bool {
    (value.is_object() || value.is_array()) && !is_undefined(value)
}

/// ts: src/mailbox/model.ts#parseInboundWrite
pub fn parse_inbound_write(value: &Value) -> Result<InboundWrite> {
    let f = Fields::strict(
        value,
        "InboundWrite",
        &[
            "id",
            "kind",
            "timestamp",
            "platformId",
            "channelType",
            "threadId",
            "content",
            "processAfter",
            "recurrence",
            "trigger",
            "sourceSessionId",
            "onWake",
        ],
    )?;
    Ok(InboundWrite {
        id: f.text("id")?,
        kind: f.name("kind", InboundKind::from_name)?,
        timestamp: f.timestamp("timestamp")?,
        platform_id: f.nullable_text("platformId")?,
        channel_type: f.nullable_text("channelType")?,
        thread_id: f.nullable_text("threadId")?,
        content: f.text("content")?,
        process_after: f.nullable_timestamp("processAfter")?,
        recurrence: f.nullable_text("recurrence")?,
        trigger: f.maybe_flag("trigger")?,
        source_session_id: f.maybe_text("sourceSessionId")?,
        on_wake: f.maybe_flag("onWake")?,
    })
}

/// ts: src/mailbox/model.ts#parseInboundRecord
pub fn parse_inbound_record(value: &Value) -> Result<InboundRecord> {
    let f = Fields::strict(
        value,
        "InboundRecord",
        &[
            "id",
            "sequence",
            "kind",
            "timestamp",
            "status",
            "processAfter",
            "recurrence",
            "seriesId",
            "tries",
            "trigger",
            "platformId",
            "channelType",
            "threadId",
            "content",
            "sourceSessionId",
            "onWake",
        ],
    )?;
    Ok(InboundRecord {
        id: f.text("id")?,
        sequence: f.nullable_integer("sequence")?,
        kind: f.name("kind", InboundKind::from_name)?,
        timestamp: f.timestamp("timestamp")?,
        status: f.name("status", InboundStatus::from_name)?,
        process_after: f.nullable_timestamp("processAfter")?,
        recurrence: f.nullable_text("recurrence")?,
        series_id: f.nullable_text("seriesId")?,
        tries: f.integer("tries")?,
        trigger: f.flag("trigger")?,
        platform_id: f.nullable_text("platformId")?,
        channel_type: f.nullable_text("channelType")?,
        thread_id: f.nullable_text("threadId")?,
        content: f.text("content")?,
        source_session_id: f.nullable_text("sourceSessionId")?,
        on_wake: f.flag("onWake")?,
    })
}

/// ts: src/mailbox/model.ts#parseOutboundWrite
pub fn parse_outbound_write(value: &Value) -> Result<OutboundWrite> {
    let f = Fields::strict(
        value,
        "OutboundWrite",
        &["id", "inReplyTo", "deliverAfter", "recurrence", "kind", "platformId", "channelType", "threadId", "content"],
    )?;
    Ok(OutboundWrite {
        id: f.text("id")?,
        in_reply_to: f.maybe_text("inReplyTo")?,
        deliver_after: f.maybe_timestamp("deliverAfter")?,
        recurrence: f.maybe_text("recurrence")?,
        kind: f.text("kind")?,
        platform_id: f.maybe_text("platformId")?,
        channel_type: f.maybe_text("channelType")?,
        thread_id: f.maybe_text("threadId")?,
        content: f.text("content")?,
    })
}

/// ts: src/mailbox/model.ts#parseDirectOutboundWrite
pub fn parse_direct_outbound_write(value: &Value) -> Result<DirectOutboundWrite> {
    let f = Fields::strict(
        value,
        "DirectOutboundWrite",
        &["id", "kind", "platformId", "channelType", "threadId", "content"],
    )?;
    Ok(DirectOutboundWrite {
        id: f.text("id")?,
        kind: f.text("kind")?,
        platform_id: f.nullable_text("platformId")?,
        channel_type: f.nullable_text("channelType")?,
        thread_id: f.nullable_text("threadId")?,
        content: f.text("content")?,
    })
}

/// ts: src/mailbox/model.ts#parseOutboundRecord
pub fn parse_outbound_record(value: &Value) -> Result<OutboundRecord> {
    let f = Fields::strict(
        value,
        "OutboundRecord",
        &[
            "id",
            "sequence",
            "inReplyTo",
            "timestamp",
            "deliverAfter",
            "recurrence",
            "kind",
            "platformId",
            "channelType",
            "threadId",
            "content",
        ],
    )?;
    Ok(OutboundRecord {
        id: f.text("id")?,
        sequence: f.nullable_integer("sequence")?,
        in_reply_to: f.nullable_text("inReplyTo")?,
        timestamp: f.timestamp("timestamp")?,
        deliver_after: f.nullable_timestamp("deliverAfter")?,
        recurrence: f.nullable_text("recurrence")?,
        kind: f.text("kind")?,
        platform_id: f.nullable_text("platformId")?,
        channel_type: f.nullable_text("channelType")?,
        thread_id: f.nullable_text("threadId")?,
        content: f.text("content")?,
    })
}

/// ts: src/mailbox/model.ts#parseOutboundDelivery
pub fn parse_outbound_delivery(value: &Value) -> Result<OutboundDelivery> {
    let f = Fields::strict(
        value,
        "OutboundDelivery",
        &["id", "kind", "platformId", "channelType", "threadId", "content", "inReplyTo"],
    )?;
    Ok(OutboundDelivery {
        id: f.text("id")?,
        kind: f.text("kind")?,
        platform_id: f.nullable_text("platformId")?,
        channel_type: f.nullable_text("channelType")?,
        thread_id: f.nullable_text("threadId")?,
        content: f.text("content")?,
        in_reply_to: f.nullable_text("inReplyTo")?,
    })
}

/// ts: src/mailbox/model.ts#parseProcessingAckRecord
pub fn parse_processing_ack_record(value: &Value) -> Result<ProcessingAckRecord> {
    let f = Fields::strict(value, "ProcessingAckRecord", &["messageId", "status", "statusChanged"])?;
    Ok(ProcessingAckRecord {
        message_id: f.text("messageId")?,
        status: f.name("status", ProcessingStatus::from_name)?,
        status_changed: f.timestamp("statusChanged")?,
    })
}

/// ts: src/mailbox/model.ts#parseDeliveryRecord
pub fn parse_delivery_record(value: &Value) -> Result<DeliveryRecord> {
    let keys = ["messageOutId", "platformMessageId", "status", "deliveredAt"];
    let f = Fields::strict(value, "DeliveryRecord", &keys)?;
    Ok(DeliveryRecord {
        message_out_id: f.text("messageOutId")?,
        platform_message_id: f.nullable_text("platformMessageId")?,
        status: f.name("status", DeliveryStatus::from_name)?,
        delivered_at: f.timestamp("deliveredAt")?,
    })
}

/// ts: src/mailbox/model.ts#parseDestinationRecord
pub fn parse_destination_record(value: &Value) -> Result<DestinationRecord> {
    let keys = ["name", "displayName", "type", "channelType", "platformId", "agentGroupId"];
    let f = Fields::strict(value, "DestinationRecord", &keys)?;
    let name = f.text("name")?;
    let display_name = f.nullable_text("displayName")?;
    let is_channel = f.name("type", |kind| match kind {
        "channel" => Some(true),
        "agent" => Some(false),
        _ => None,
    })?;
    let routing = (f.nullable_text("channelType")?, f.nullable_text("platformId")?, f.nullable_text("agentGroupId")?);
    let target = match routing {
        (Some(channel_type), Some(platform_id), None) if is_channel => {
            DestinationTarget::Channel { channel_type, platform_id }
        }
        (None, None, Some(agent_group_id)) if !is_channel => DestinationTarget::Agent { agent_group_id },
        _ if is_channel => bail!("invalid DestinationRecord: channel routing fields"),
        _ => bail!("invalid DestinationRecord: agent routing fields"),
    };
    Ok(DestinationRecord { name, display_name, target })
}

/// ts: src/mailbox/model.ts#parseSessionRoutingRecord
pub fn parse_session_routing_record(value: &Value) -> Result<SessionRoutingRecord> {
    let f = Fields::strict(value, "SessionRoutingRecord", &["channelType", "platformId", "threadId"])?;
    Ok(SessionRoutingRecord {
        channel_type: f.nullable_text("channelType")?,
        platform_id: f.nullable_text("platformId")?,
        thread_id: f.nullable_text("threadId")?,
    })
}

/// ts: src/mailbox/model.ts#parseStateRecord
pub fn parse_state_record(value: &Value) -> Result<StateRecord> {
    let f = Fields::strict(value, "StateRecord", &["key", "value", "updatedAt"])?;
    Ok(StateRecord { key: f.text("key")?, value: f.text("value")?, updated_at: f.timestamp("updatedAt")? })
}

/// ts: src/mailbox/model.ts#parseContainerRecord
pub fn parse_container_record(value: &Value) -> Result<ContainerRecord> {
    let keys = ["currentTool", "toolDeclaredTimeoutMs", "toolStartedAt", "updatedAt"];
    let f = Fields::strict(value, "ContainerRecord", &keys)?;
    Ok(ContainerRecord {
        current_tool: f.nullable_text("currentTool")?,
        tool_declared_timeout_ms: f.nullable_integer("toolDeclaredTimeoutMs")?,
        tool_started_at: f.nullable_timestamp("toolStartedAt")?,
        updated_at: f.timestamp("updatedAt")?,
    })
}

/// ts: src/mailbox/model.ts#parseTaskRecord
pub fn parse_task_record(value: &Value) -> Result<TaskRecord> {
    let f = Fields::strict(
        value,
        "TaskRecord",
        &["id", "seriesId", "status", "processAfter", "recurrence", "content", "timestamp", "tries", "sequence"],
    )?;
    Ok(TaskRecord {
        id: f.text("id")?,
        series_id: f.nullable_text("seriesId")?,
        status: f.name("status", TaskStatus::from_name)?,
        process_after: f.nullable_timestamp("processAfter")?,
        recurrence: f.nullable_text("recurrence")?,
        content: f.text("content")?,
        timestamp: f.timestamp("timestamp")?,
        tries: f.integer("tries")?,
        sequence: f.integer("sequence")?,
    })
}

/// ts: src/mailbox/model.ts#parseTaskWrite
pub fn parse_task_write(value: &Value) -> Result<TaskWrite> {
    let keys = ["id", "seriesId", "processAfter", "recurrence", "content", "status"];
    let f = Fields::strict(value, "TaskWrite", &keys)?;
    Ok(TaskWrite {
        id: f.text("id")?,
        series_id: f.text("seriesId")?,
        process_after: f.nullable_timestamp("processAfter")?,
        recurrence: f.nullable_text("recurrence")?,
        content: f.text("content")?,
        // Present but undefined is refused, unlike the other optional fields.
        status: match f.0.contains_key("status") {
            true => Some(f.name("status", LiveTaskStatus::from_name)?),
            false => None,
        },
    })
}

/// A typed record still holds text that must be checked, such as its timestamps.
fn check<T: Serialize, R>(record: &T, parse: fn(&Value) -> Result<R>) -> Result<R> {
    parse(&serde_json::to_value(record)?)
}

/// ts: src/mailbox/model.ts#createInboundRecord
pub fn create_inbound_record(message: &InboundWrite, sequence: i64) -> Result<InboundRecord> {
    let input = check(message, parse_inbound_write)?;
    let record = InboundRecord {
        sequence: Some(sequence),
        kind: input.kind,
        timestamp: input.timestamp,
        status: InboundStatus::Pending,
        process_after: input.process_after,
        recurrence: input.recurrence,
        series_id: Some(input.id.clone()),
        id: input.id,
        tries: 0,
        trigger: input.trigger.unwrap_or(true),
        platform_id: input.platform_id,
        channel_type: input.channel_type,
        thread_id: input.thread_id,
        content: input.content,
        source_session_id: input.source_session_id.flatten(),
        on_wake: input.on_wake.unwrap_or(false),
    };
    check(&record, parse_inbound_record)
}

/// ts: src/mailbox/model.ts#createTaskInboundRecord
pub fn create_task_inbound_record(task: &TaskWrite, sequence: i64, timestamp: &str) -> Result<InboundRecord> {
    let input = check(task, parse_task_write)?;
    let record = InboundRecord {
        id: input.id,
        sequence: Some(sequence),
        kind: InboundKind::Task,
        timestamp: timestamp.into(),
        status: match input.status {
            Some(LiveTaskStatus::Paused) => InboundStatus::Paused,
            _ => InboundStatus::Pending,
        },
        process_after: input.process_after,
        recurrence: input.recurrence,
        series_id: Some(input.series_id),
        tries: 0,
        trigger: true,
        platform_id: None,
        channel_type: None,
        thread_id: None,
        content: input.content,
        source_session_id: None,
        on_wake: false,
    };
    check(&record, parse_inbound_record)
}

/// ts: src/mailbox/model.ts#createOutboundRecord
pub fn create_outbound_record(message: &OutboundWrite, sequence: i64, timestamp: &str) -> Result<OutboundRecord> {
    let input = check(message, parse_outbound_write)?;
    let record = OutboundRecord {
        id: input.id,
        sequence: Some(sequence),
        in_reply_to: input.in_reply_to.flatten(),
        timestamp: timestamp.into(),
        deliver_after: input.deliver_after.flatten(),
        recurrence: input.recurrence.flatten(),
        kind: input.kind,
        platform_id: input.platform_id.flatten(),
        channel_type: input.channel_type.flatten(),
        thread_id: input.thread_id.flatten(),
        content: input.content,
    };
    check(&record, parse_outbound_record)
}

/// ts: src/mailbox/model.ts#createDirectOutboundRecord
pub fn create_direct_outbound_record(
    message: &DirectOutboundWrite,
    sequence: i64,
    timestamp: &str,
) -> Result<OutboundRecord> {
    let input = check(message, parse_direct_outbound_write)?;
    let write = OutboundWrite {
        id: input.id,
        in_reply_to: None,
        deliver_after: None,
        recurrence: None,
        kind: input.kind,
        platform_id: Some(input.platform_id),
        channel_type: Some(input.channel_type),
        thread_id: Some(input.thread_id),
        content: input.content,
    };
    create_outbound_record(&write, sequence, timestamp)
}

/// ts: src/mailbox/model.ts#outboundDelivery
pub fn outbound_delivery(record: &OutboundRecord) -> Result<OutboundDelivery> {
    let input = check(record, parse_outbound_record)?;
    Ok(OutboundDelivery {
        id: input.id,
        kind: input.kind,
        platform_id: input.platform_id,
        channel_type: input.channel_type,
        thread_id: input.thread_id,
        content: input.content,
        in_reply_to: input.in_reply_to,
    })
}
