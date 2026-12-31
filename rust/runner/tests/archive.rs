//! What the original's exchange-archive.test.ts asks for. No built-in provider keeps an archive this way.
use nanoclaw_runner::clock::Clock;
use nanoclaw_runner::provider::archive::{archive_exchange, plan_archive};
use nanoclaw_runner::provider::{Exchange, ExchangeStatus};

fn clock() -> Clock {
    Clock { timezone: "America/New_York".into(), source: None }
}

fn exchange(result: &str, continuation: Option<&str>) -> Exchange {
    Exchange {
        prompt: "What is up?".into(),
        result: result.into(),
        continuation: continuation.map(String::from),
        status: ExchangeStatus::Completed,
    }
}

/// 2026-03-05T03:00Z, which is still the 4th in New York.
const EVENING: i64 = 1_772_679_600_000;

// verifies: container/agent-runner/src/provider-contracts/exchange-archive.ts#planProviderExchangeArchive
#[test]
fn a_thread_keeps_the_file_of_its_first_day() {
    let plan = |entries: &[String], exchange| plan_archive("codex", &exchange, EVENING, entries, &clock());
    let fresh = plan(&[], exchange(" Fine ", Some("Thread/ONE"))).unwrap();
    assert_eq!(fresh.file, "2026-03-04-codex-thread-one.md");
    assert_eq!(fresh.header, "# Codex Conversation\n\nProvider: codex\nContinuation/thread id: Thread/ONE\n");
    assert!(fresh.content.starts_with("\n---\n\nArchived: 2026-03-04 22:00"), "{}", fresh.content);
    assert!(fresh.content.ends_with("**User**: What is up?\n\n**Assistant**: Fine\n"));

    let known = ["2026-01-01-codex-thread-one.md".to_string()];
    assert_eq!(plan(&known, exchange("Fine", Some("thread one"))).unwrap().file, known[0]);
    assert_eq!(plan(&known, exchange("Fine", None)).unwrap().file, "2026-03-04-codex-no-thread.md");
    assert!(plan(&[], exchange("  \n", None)).is_none());
    let long = plan(&[], exchange(&"x".repeat(2001), None)).unwrap();
    assert!(long.content.ends_with(&format!("{}...\n", "x".repeat(2000))));
}

// verifies: container/agent-runner/src/provider-contracts/exchange-archive.ts#archiveProviderExchange
#[test]
fn exchanges_of_a_thread_share_one_header() {
    let folder = std::env::temp_dir().join(format!("archive-test-{}", nanoclaw_core::id::random_uuid()));
    let keep = |result| archive_exchange(&folder, "codex", &exchange(result, Some("t")), EVENING, &clock()).unwrap();
    assert_eq!(keep(""), None);
    assert!(!folder.exists());
    let file = keep("One").unwrap();
    assert_eq!(keep("Two").as_ref(), Some(&file));
    let text = std::fs::read_to_string(folder.join(file)).unwrap();
    std::fs::remove_dir_all(&folder).unwrap();
    assert_eq!(text.matches("# Codex Conversation").count(), 1);
    assert_eq!(text.matches("**Assistant**").count(), 2);
}
