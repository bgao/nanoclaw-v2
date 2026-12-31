//! Reads and marks that no conversation in `rust/parity` leads to.
use nanoclaw_core::mailbox::ProcessingStatus;
use nanoclaw_core::mailbox::paths::Side;
use nanoclaw_core::mailbox::session_db::{ensure_schema, open_rw};
use nanoclaw_runner::mailbox::Mailbox;

// verifies: container/agent-runner/src/db/messages-in.ts#{findCliResponse,markFailed}
// verifies: container/agent-runner/src/mailbox/sqlite/operations.ts#sqliteMarkFailed
#[test]
fn finds_messages_and_marks_them_failed() {
    let folder = std::env::temp_dir().join(format!("mailbox-test-{}", nanoclaw_core::id::random_uuid()));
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

    // A limit of one and a half leaves half a place after the first, and the original then takes everything.
    for (id, seq, trigger) in [("w", 4, 1), ("c1", 6, 0), ("c2", 8, 0)] {
        host.execute(
            "INSERT INTO messages_in (id, seq, kind, timestamp, trigger, content) VALUES (?, ?, 'chat', '2026-03-04 05:06:07', ?, '{}')",
            (id, seq, trigger),
        )
        .unwrap();
    }
    let ids = |limit| mailbox.pending_messages(limit, true).unwrap().into_iter().map(|m| m.id).collect::<Vec<_>>();
    assert_eq!(ids(1.5), ["w", "c1", "c2"]);
    assert_eq!(ids(2.0), ["w", "c2"]);
    assert_eq!(ids(1.0), ["w"]);

    // Only what is claimed and not done can be given back.
    mailbox.mark(["w"], ProcessingStatus::Processing).unwrap();
    mailbox.mark(["c1"], ProcessingStatus::Completed).unwrap();
    assert_eq!(ids(9.0), ["c2"]);
    mailbox.release(["w", "c1"]).unwrap();
    assert_eq!(ids(9.0), ["w", "c2"]);
    std::fs::remove_dir_all(&folder).unwrap();
}
