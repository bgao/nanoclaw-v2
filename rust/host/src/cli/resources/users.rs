use crate::cli::resource::{Access, Column, Resource};

pub static RESOURCE: Resource = Resource {
 name: "user",
 plural: "users",
 table: "users",
 description: "User — a messaging-platform identity. Each row is one sender on one channel. A single human may have multiple user rows across channels (no cross-channel linking yet).",
 id_column: "id",
columns: &[Column::text("id", r#"Namespaced "channel_type:handle" — e.g. "tg:6037840640", "discord:123456789", "email:user@example.com". Must be provided on create."#).required(),
Column::text("kind", r#"Channel type identifier (e.g. "telegram", "discord"). Used as a fallback for DM resolution when the id prefix doesn't match a registered adapter."#).required(),
Column::text("display_name", "Human-readable name. Shown in approval cards and logs. Often auto-populated from the channel adapter.").updatable(),
Column::text("created_at", "Auto-set.").generated()],
list: Some(Access::Open),
get: Some(Access::Open),
create: Some(Access::Approval),
update: Some(Access::Approval),
natural_key: &["id"],
..Resource::BASE
};
