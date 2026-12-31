//! Reads and marks that no conversation in `rust/parity` leads to.
use nanoclaw_core::mailbox::ProcessingStatus;
use nanoclaw_core::mailbox::paths::Side;
use nanoclaw_core::mailbox::session_db::{ensure_schema, open_rw};
use nanoclaw_runner::mailbox::Mailbox;

// verifies: container/agent-runner/src/db/messages-in.ts#{findCliResponse,markFailed}
// verifies: container/agent-runner/src/mailbox/sqlite/operations.ts#sqliteMarkFailed
#[test]
fn finds_messages_and_marks_them_failed() {
    let folder = std::env::temp_dir().join(format!("mailbox-test-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    ensure_schema(&folder.join("inbound.db"), Side::Inbound).unwrap();
    ensure_schema(&folder.join("outbound.db"), Side::Outbound).unwrap();
    let host = open_rw(&folder.join("inbound.db")).unwrap();
    host.execute(
        "INSERT INTO messages_in (id, seq, kind, timestamp, content)
         VALUES ('m1', 2, 'system', '2026-03-04 05:06:07', '{\"requestId\":\"r1\"}')",
        [],
    )
    .unwrap();

    let mailbox = Mailbox::in_dir(&folder);
    let message = mailbox.find_cli_response("r1").unwrap().unwrap();
    assert_eq!((message.sequence, message.timestamp.as_str()), (Some(2), "2026-03-04T05:06:07.000Z"));
    assert_eq!(message.id, "m1");
    assert!(mailbox.find_cli_response("r").unwrap().is_none());

    mailbox.mark(["m1"], ProcessingStatus::Failed).unwrap();
    let status: String = open_rw(&folder.join("outbound.db"))
        .unwrap()
        .query_row("SELECT status FROM processing_ack WHERE message_id = 'm1'", [], |row| row.get(0))
        .unwrap();
    assert_eq!(status, "failed");
    std::fs::remove_dir_all(&folder).unwrap();
}
