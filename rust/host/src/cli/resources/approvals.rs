use crate::cli::resource::{Access, Column, Resource};

pub static RESOURCE: Resource = Resource {
 name: "approval",
 plural: "approvals",
 table: "pending_approvals",
 description: "Pending approval — in-flight approval cards waiting for an admin response. Created by registered modules or the selected gateway. Rows are deleted after the admin approves/rejects or the request expires.",
 id_column: "approval_id",
columns: &[Column::text("approval_id", "Unique approval identifier (also used as the card questionId)."),
Column::text("session_id", "Session that requested the approval. May be null for gateway-owned approvals."),
Column::text("request_id", "Original provider request identifier or the same value as approval_id."),
Column::text("action", "Action type — matches a registered module or gateway response handler."),
Column::json("payload", "JSON payload carried through to the approval handler."),
Column::text("created_at", "Auto-set."),
Column::text("agent_group_id", "Originating agent group."),
Column::text("channel_type", "Channel the approval card was delivered on."),
Column::text("platform_id", "Platform chat ID the card was delivered to."),
Column::text("platform_message_id", "Platform message ID of the delivered card (for editing on expiry)."),
Column::text("expires_at", "When this approval expires, if provider-gated."),
Column::text("status", r#"Current status. awaiting_reason means the admin chose "Reject with reason…" and the reply is still pending."#).one_of(&["pending", "approved", "rejected", "expired", "awaiting_reason"]),
Column::text("title", "Card title shown to the admin."),
Column::json("options_json", "Card button options as JSON array.")],
list: Some(Access::Open),
get: Some(Access::Open),
..Resource::BASE
};
