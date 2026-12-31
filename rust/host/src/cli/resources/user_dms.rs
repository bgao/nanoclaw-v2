use crate::cli::resource::{Access, Column, Resource};

pub static RESOURCE: Resource = Resource {
    name: "user-dm",
    plural: "user-dms",
    table: "user_dms",
    description: "User DM cache — maps (user, channel_type) to the messaging group used for DM delivery. Populated lazily by ensureUserDm() when the host needs to cold-DM a user (approvals, pairing). For direct-addressable channels (Telegram, WhatsApp) the handle IS the DM chat ID. For resolution-required channels (Discord, Slack) the adapter's openDM resolves it.",
    id_column: "user_id",
    columns: &[
        Column::text("user_id", "User this DM route is for."),
        Column::text("channel_type", "Channel adapter type."),
        Column::text("messaging_group_id", "The messaging group used to deliver DMs to this user on this channel."),
        Column::text("resolved_at", "When this DM route was last resolved."),
    ],
    list: Some(Access::Open),
    list_order: Some("resolved_at DESC, user_id, channel_type"),
    ..Resource::BASE
};
