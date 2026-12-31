/// ts: src/platform-id.ts#namespacedPlatformId
///
/// Prefix a platform ID with its channel type where that channel's adapter does.
///
/// Chat SDK adapters (Telegram, Discord, Slack, Teams, etc.) namespace their
/// platform IDs: "telegram:123456", "discord:guild:chan". The router stores
/// channel_type and platform_id in separate columns, but those adapters send the
/// prefixed form as the platform_id, so any code that writes messaging_groups rows
/// must produce the same shape, or router lookups miss and messages get silently dropped.
///
/// Native adapters use their own ID formats and send them as they are. WhatsApp and
/// iMessage emit JIDs/emails containing '@'. Signal emits phone numbers ('+15551234567')
/// for DMs and 'group:<id>' for group chats. DeltaChat emits numeric chat IDs ('12').
pub fn namespaced_platform_id(channel: &str, raw: &str) -> String {
    let native = raw.contains('@') || raw.starts_with('+') || raw.starts_with("group:") || channel == "deltachat";
    let prefixed = raw.strip_prefix(channel).is_some_and(|rest| rest.starts_with(':'));
    if native || prefixed { raw.to_string() } else { format!("{channel}:{raw}") }
}
