//! Safe names for files that arrive from outside.
use jsrt::{Value, date, string};
use sha2::{Digest, Sha256};

/// First character of every encoded inbox folder name; see `inbox_folder_name`.
const ENCODED_FOLDER_MARK: char = '~';
/// Longest single path component (in bytes) common filesystems accept.
const MAX_FOLDER_NAME_BYTES: usize = 255;

/// ts: src/attachment-naming.ts#extForMime
///
/// Without an extension, agents (and humans) can't tell what kind of file landed in the
/// inbox, and tools keyed on extension (image viewers, exiftool, etc.) misbehave.
pub fn ext_for_mime(mime: &str) -> &'static str {
    let clean = string::trim(mime.split(';').next().unwrap_or("")).to_lowercase();
    match clean.as_str() {
        "image/jpeg" => "jpg",
        "image/png" => "png",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "image/heic" => "heic",
        "audio/ogg" => "ogg",
        "audio/mpeg" => "mp3",
        "audio/wav" => "wav",
        "audio/mp4" => "m4a",
        "video/mp4" => "mp4",
        "video/webm" => "webm",
        "video/quicktime" => "mov",
        "application/pdf" => "pdf",
        "text/plain" => "txt",
        "application/json" => "json",
        "application/zip" => "zip",
        _ => "",
    }
}

/// Fallback when the MIME type is missing. Telegram photos and stickers arrive without one,
/// but the channel bridge sets a coarse media class. Telegram's GIFs are actually MP4.
fn ext_for_media_class(class: &str) -> &'static str {
    match class.to_lowercase().as_str() {
        "image" | "photo" => "jpg",
        "sticker" => "webp",
        "voice" => "ogg",
        "audio" => "mp3",
        "video" | "animation" => "mp4",
        _ => "",
    }
}

/// ts: src/attachment-naming.ts#deriveAttachmentName
///
/// Derive an extensioned filename for inbound attachments when the channel bridge passes data
/// without an explicit `name`. Output still goes through `is_safe_attachment_name` at the call
/// site: the maps emit static values, so only an attacker-controlled `name` can carry a traversal.
pub fn derive_attachment_name(attachment: &Value) -> String {
    let text = |key: &str| attachment.get(key).and_then(Value::as_str).filter(|s| !s.is_empty());
    if let Some(name) = text("name") {
        return name.to_string();
    }
    let mut ext = text("mimeType").map_or("", ext_for_mime);
    if ext.is_empty() {
        ext = text("type").map_or("", ext_for_media_class);
    }
    let stamp = date::now();
    if ext.is_empty() { format!("attachment-{stamp}") } else { format!("attachment-{stamp}.{ext}") }
}

/// ts: src/attachment-safety.ts#isSafeAttachmentName
///
/// Is `name` safe to use as the last segment of a path inside an attachment-staging directory?
/// Filenames originate from untrusted sources (channel messages from any chat participant,
/// agent-to-agent forwards from a possibly-compromised peer agent) and land in path joins on the
/// host. Without this guard, a `..`-laden name escapes the inbox and writes anywhere the host
/// process has filesystem permission.
pub fn is_safe_attachment_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\\', '\0'])
}

/// Absolute for POSIX or Windows: `/x`, `\x` or `C:\x`.
fn is_absolute_anywhere(path: &str) -> bool {
    let bytes = path.as_bytes();
    let separator = |at: usize| matches!(bytes.get(at), Some(b'/' | b'\\'));
    separator(0) || (bytes.first().is_some_and(u8::is_ascii_alphabetic) && bytes.get(1) == Some(&b':') && separator(2))
}

/// ts: src/attachment-safety.ts#inboxFolderName
///
/// Folder under `inbox/` for a message's attachments, or `None` to refuse the id.
/// Ids can contain `/`, so an id that is already a safe name keeps it (existing
/// folders never move) and any other becomes `~<slug>-<hash>`; safe ids starting
/// with `~` are encoded too, so no id can name another message's folder.
pub fn inbox_folder_name(message_id: &str) -> Option<String> {
    if message_id.is_empty() || message_id.contains('\0') {
        return None;
    }
    if is_safe_attachment_name(message_id)
        && !message_id.starts_with(ENCODED_FOLDER_MARK)
        && message_id.len() <= MAX_FOLDER_NAME_BYTES
    {
        return Some(message_id.to_string());
    }
    if is_absolute_anywhere(message_id) || message_id.split(['/', '\\']).any(|part| part == "." || part == "..") {
        return None;
    }
    let digest = Sha256::digest(message_id.as_bytes());
    let hash: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    let mut slug = String::new();
    for c in message_id.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
            slug.push(c);
        } else if !slug.ends_with('\u{1}') {
            slug.push('\u{1}'); // One dash per run of other characters, next to any dash already there.
        }
    }
    let slug: String = slug.chars().take(64).map(|c| if c == '\u{1}' { '-' } else { c }).collect();
    let slug = slug.trim_matches('-');
    Some(if slug.is_empty() { format!("~{hash}") } else { format!("~{slug}-{hash}") })
}
