use crate::cli::resource::{Access, Column, Resource};

pub static RESOURCE: Resource = Resource {
    name: "dropped-message",
    plural: "dropped-messages",
    table: "unregistered_senders",
    description: "Dropped message log — tracks messages that were dropped by the router or access gate. Aggregates by (channel_type, platform_id) with a running count. Reasons include: no_agent_wired (no wiring exists), no_agent_engaged (wiring exists but engage rules didn't fire), unknown_sender_<policy> (sender not recognized; the suffix is the messaging group's unknown_sender_policy: unknown_sender_strict, unknown_sender_request_approval, unknown_sender_decline_notify; a public group admits every sender, so it never records a drop).",
    id_column: "channel_type",
    columns: &[
        Column::text("channel_type", "Channel adapter type of the dropped message."),
        Column::text("platform_id", "Platform chat ID where the message was dropped."),
        Column::text("user_id", "Sender user ID if resolved, null otherwise."),
        Column::text("sender_name", "Sender display name if available."),
        Column::text("reason", "Why the message was dropped.").one_of(&[
            "no_agent_wired",
            "no_agent_engaged",
            "unknown_sender_strict",
            "unknown_sender_request_approval",
            "unknown_sender_decline_notify",
        ]),
        Column::text("messaging_group_id", "Messaging group ID if resolved."),
        Column::text("agent_group_id", "Target agent group ID if resolved."),
        Column::number("message_count", "Number of dropped messages from this sender on this chat."),
        Column::text("first_seen", "First drop timestamp."),
        Column::text("last_seen", "Most recent drop timestamp."),
    ],
    list: Some(Access::Open),
    list_order: Some("last_seen DESC, channel_type, platform_id"),
    ..Resource::BASE
};
