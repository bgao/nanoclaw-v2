use super::MailboxSessionKey;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Inbound,
    Outbound,
}

/// ts: src/mailbox/sqlite/paths.ts#sessionMailboxDir
pub fn session_mailbox_dir(data_dir: &Path, key: &MailboxSessionKey) -> PathBuf {
    data_dir.join("v2-sessions").join(&key.agent_group_id).join(&key.session_id)
}

/// ts: src/mailbox/sqlite/paths.ts#{sessionMailboxPath,inboundDbPath,outboundDbPath}
pub fn session_mailbox_path(data_dir: &Path, key: &MailboxSessionKey, side: Side) -> PathBuf {
    session_mailbox_dir(data_dir, key).join(match side {
        Side::Inbound => "inbound.db",
        Side::Outbound => "outbound.db",
    })
}
