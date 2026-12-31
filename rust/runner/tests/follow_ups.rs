//! Follow-ups that arrive while a query ends. The original leaves these claimed, so no
//! conversation in `rust/parity` can lead here.
use anyhow::{Result, bail};
use nanoclaw_core::mailbox::paths::Side;
use nanoclaw_core::mailbox::session_db::{ensure_schema, open_rw};
use nanoclaw_runner::clock::Clock;
use nanoclaw_runner::formatter::extract_routing;
use nanoclaw_runner::mailbox::Mailbox;
use nanoclaw_runner::poll_loop::{Runner, run, turns::process_query};
use nanoclaw_runner::provider::*;
use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;
use tokio::sync::Notify;
use tokio::time::{sleep, timeout};

/// Keeps the prompts of its queries, which never end.
struct Asked(Traits, RefCell<Vec<String>>);
impl Provider for Asked {
    fn traits(&self) -> &Traits {
        &self.0
    }
    fn query(&self, input: QueryInput) -> Query {
        self.1.borrow_mut().push(input.prompt);
        Query { input: Rc::new(Input), events: Box::new(Ending { end: Rc::default(), fails: false }) }
    }
}
struct Input;
impl QueryHandle for Input {
    fn push(&self, _: String) -> Result<()> {
        bail!("nothing may be pushed")
    }
    fn is_closed(&self) -> bool {
        false
    }
    fn abort(&self) {}
}
/// Says nothing until it ends.
struct Ending {
    end: Rc<Notify>,
    fails: bool,
}
impl Events for Ending {
    fn next(&mut self) -> LocalFuture<'_, Option<Result<Event>>> {
        Box::pin(async {
            self.end.notified().await;
            self.fails.then(|| Err(anyhow::anyhow!("broken")))
        })
    }
}

#[tokio::test]
async fn follow_ups_outlive_the_query_they_came_in() {
    for fails in [false, true] {
        tokio::task::LocalSet::new().run_until(ends_before_the_script(fails)).await;
    }
}

async fn ends_before_the_script(fails: bool) {
    let folder = std::env::temp_dir().join(format!("follow-ups-{}", nanoclaw_core::id::random_uuid()));
    std::fs::create_dir_all(&folder).unwrap();
    ensure_schema(&folder.join("inbound.db"), Side::Inbound).unwrap();
    ensure_schema(&folder.join("outbound.db"), Side::Outbound).unwrap();
    let go = folder.join("go");
    // Like the example in `docs/scheduled-tasks.md`, it says yes only once.
    let script = format!(
        r#"until [ -e {0} ]; do sleep 0.02; done
        if [ -e {0}.used ]; then echo '{{"wakeAgent":false}}'; exit; fi
        touch {0}.used; echo '{{"wakeAgent":true,"data":"marker found"}}'"#,
        go.display()
    );
    let task = jsrt::json!({ "prompt": "Look", "script": script }).to_string();
    let host = open_rw(&folder.join("inbound.db")).unwrap();
    let id = |name: &str| format!("{name}-{}", folder.file_name().unwrap().to_string_lossy());
    for (id, seq, kind, content) in [(id("t"), 2, "task", task.as_str()), (id("c"), 4, "chat", r#"{"text":"Hi"}"#)] {
        host.execute(
            "INSERT INTO messages_in (id, seq, kind, timestamp, content) VALUES (?, ?, ?, '2026-03-04T05:06:07.000Z', ?)",
            (id, seq, kind, content),
        )
        .unwrap();
    }

    let mailbox = Rc::new(Mailbox::in_dir(&folder));
    let pending = || mailbox.pending_messages(10.0, false).unwrap().len();
    let traits = Traits { text_delivery: TextDelivery::Result, commands: Commands::default(), memory_budget: None };
    let provider = Rc::new(Asked(traits, RefCell::default()));
    let runner = Runner {
        commits: mailbox.host_commits(),
        mailbox: mailbox.clone(),
        provider: provider.clone(),
        provider_name: "claude",
        batch_limit: 10.0,
        clock: Clock { timezone: "UTC".into(), source: None },
        cwd: folder.clone(),
        instructions: None,
        finished_scripts: Default::default(),
    };
    let end = Rc::new(Notify::new());
    let query = Query { input: Rc::new(Input), events: Box::new(Ending { end: end.clone(), fails }) };
    let running = process_query(&runner, query, extract_routing(&[]), vec![], String::new(), None, || {});
    let meanwhile = async {
        while pending() > 0 {
            sleep(Duration::from_millis(5)).await;
        }
        end.notify_one();
    };
    let (result, ()) = timeout(Duration::from_secs(10), async { tokio::join!(running, meanwhile) }).await.unwrap();
    assert_eq!(result.is_err(), fails);

    // Not while the script runs.
    sleep(Duration::from_millis(100)).await;
    assert_eq!(pending(), 0);
    std::fs::write(&go, "").unwrap();
    let given_back = async {
        while pending() < 2 {
            sleep(Duration::from_millis(5)).await;
        }
    };
    timeout(Duration::from_secs(10), given_back).await.expect("they stayed claimed");

    // The next query gets the task with what its script found the first time.
    let asked = async {
        while provider.1.borrow().is_empty() {
            sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::select! {
        ended = run(&runner) => panic!("the loop ended: {ended:?}"),
        asked = timeout(Duration::from_secs(10), asked) => asked.expect("no query"),
    }
    let prompts = provider.1.borrow().join("");
    assert!(prompts.contains("marker found") && prompts.contains("Hi"), "{prompts}");
    std::fs::remove_dir_all(&folder).unwrap();
}
