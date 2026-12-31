//! Upkeep: wakes sessions that have work, stops containers that hang, plans the next run of tasks.
//! It happens when something changed, and for every session once a minute.
use crate::db::coordination::shadow;
use crate::db::sessions::{Session, is_task_thread};
use crate::host::Host;
use anyhow::Result;
use jsrt::{date, json};
use nanoclaw_core::log;
use nanoclaw_core::mailbox::{ContainerState, DueMessage, InboundStatus, MailboxSession, ProcessingClaim};
use nanoclaw_core::session_echo::{ECHO_BACKLOG_CAP, ECHO_CHANNEL_TYPE, ECHO_MAX_AGE_MS};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::time::Duration;
use tokio::sync::Notify;
use tokio::task::spawn_local;
use tokio::time::sleep;

pub(crate) const SWEEP: Duration = Duration::from_secs(60);
const CONCURRENCY: usize = 8;
const FIRST_RETRY: Duration = Duration::from_secs(5);
const LAST_RETRY: Duration = Duration::from_secs(30);
const DAY_MS: i64 = 24 * 60 * 60 * 1000;
const MAX_TRIES: i64 = 5;
const RETRY_BASE_MS: i64 = 5000;

/// ts: src/reconcile.ts#ReconcileKey
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Job {
    Session(String),
    Network,
    Reasons,
    Orphans,
}

/// ts: src/reconcile-queue.ts#createReconcileQueue
///
/// What to look after. Each job waits only once, and never runs twice at the same time.
#[derive(Default)]
pub struct Upkeep {
    is_open: Cell<bool>,
    waiting: RefCell<VecDeque<Job>>,
    running: RefCell<HashSet<Job>>,
    /// Asked for again while running.
    again: RefCell<HashSet<Job>>,
    failures: RefCell<HashMap<Job, u32>>,
    idle: Notify,
}

impl Upkeep {
    pub fn stop(&self) {
        self.is_open.set(false);
        self.waiting.borrow_mut().clear();
    }
    fn is_idle(&self) -> bool {
        self.waiting.borrow().is_empty() && self.running.borrow().is_empty()
    }
    /// The next job that may start.
    fn take(&self) -> Option<Job> {
        if self.running.borrow().len() >= CONCURRENCY {
            return None;
        }
        let job = self.waiting.borrow_mut().pop_front()?;
        self.running.borrow_mut().insert(job.clone());
        Some(job)
    }
}

impl Host {
    ///
    /// Something about this session changed: look after it now.
    pub fn reconcile_soon(self: &Rc<Self>, session_id: &str) {
        self.enqueue(Job::Session(session_id.into()));
    }

    fn enqueue(self: &Rc<Self>, job: Job) {
        let upkeep = &self.upkeep;
        if !upkeep.is_open.get() {
            return;
        }
        if upkeep.running.borrow().contains(&job) {
            upkeep.again.borrow_mut().insert(job);
            return;
        }
        if !upkeep.waiting.borrow().contains(&job) {
            upkeep.waiting.borrow_mut().push_back(job);
        }
        self.run_jobs();
    }

    fn run_jobs(self: &Rc<Self>) {
        while let Some(job) = self.upkeep.take() {
            let host = self.clone();
            spawn_local(async move {
                let done = host.run_job(&job).await;
                host.finish_job(job, done);
            });
        }
    }

    async fn run_job(self: &Rc<Self>, job: &Job) -> Result<()> {
        let report = |what: &str, done: Result<()>| {
            if let Err(error) = done {
                log::error(what, json!({"err": log::err(&error)}));
            }
        };
        match job {
            Job::Session(id) => self.reconcile(id).await?,
            Job::Network => {
                let healed = self.docker.reheal_network(&self.gateway.address()).await;
                report("Egress lockdown re-heal failed", healed);
            }
            Job::Reasons => report("Reject-with-reason sweep failed", self.sweep_awaited_reasons().await),
            Job::Orphans => {
                report("Orphaned container sweep failed", self.stop_orphans());
                self.retry_adoptions().await;
            }
        }
        Ok(())
    }

    fn finish_job(self: &Rc<Self>, job: Job, done: Result<()>) {
        let upkeep = &self.upkeep;
        upkeep.running.borrow_mut().remove(&job);
        let is_wanted = upkeep.again.borrow_mut().remove(&job);
        match done {
            Ok(()) => {
                upkeep.failures.borrow_mut().remove(&job);
                if is_wanted {
                    self.enqueue(job);
                }
            }
            Err(error) => {
                let failures = *upkeep.failures.borrow_mut().entry(job.clone()).and_modify(|n| *n += 1).or_insert(1);
                let pause = FIRST_RETRY.saturating_mul(1 << (failures - 1).min(8)).min(LAST_RETRY);
                let fields = json!({"key": format!("{job:?}"), "failures": failures,
                    "retryInMs": pause.as_millis() as u64, "err": log::err(&error)});
                log::error("Reconcile failed", fields);
                let host = self.clone();
                spawn_local(async move {
                    sleep(pause).await;
                    host.enqueue(job);
                });
            }
        }
        self.run_jobs();
        if upkeep.is_idle() {
            upkeep.idle.notify_waiters();
        }
    }

    /// ts: src/host-sweep.ts#startHostSweep
    pub fn start_upkeep(self: &Rc<Self>) {
        self.upkeep.is_open.set(true);
        let host = self.clone();
        spawn_local(async move {
            while host.upkeep.is_open.get() {
                host.enqueue(Job::Network);
                match host.db.active_sessions() {
                    Ok(sessions) => sessions.iter().for_each(|session| host.reconcile_soon(&session.id)),
                    Err(error) => log::error("Host sweep error", json!({"err": log::err(&error)})),
                }
                host.enqueue(Job::Reasons);
                host.enqueue(Job::Orphans);
                while !host.upkeep.is_idle() {
                    host.upkeep.idle.notified().await;
                }
                sleep(SWEEP).await;
            }
        });
    }
}

/// How long a container may be silent.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// In all.
    pub ceiling_ms: i64,
    /// After it took a message.
    pub claim_ms: i64,
}

fn limit(name: &str, raw: &str, default: i64, min: i64) -> i64 {
    if raw.is_empty() {
        return default;
    }
    let given = Some(raw).filter(|raw| raw.bytes().all(|byte| byte.is_ascii_digit()));
    let given = given.and_then(|raw| raw.parse().ok()).filter(|given| (min..=DAY_MS).contains(given));
    given.unwrap_or_else(|| {
        let what = format!("Ignoring {name}={raw}: expected an integer between {min} and {DAY_MS} ms; using {default}");
        log::warn(&what, json!({}));
        default
    })
}
impl Limits {
    /// ts: src/reconcile-session.ts#{ABSOLUTE_CEILING_MS,CLAIM_STUCK_MS}
    pub fn new(ceiling: &str, claim: &str) -> Self {
        Self {
            ceiling_ms: limit("NANOCLAW_ABSOLUTE_CEILING_MS", ceiling, 30 * 60 * 1000, 60 * 1000),
            claim_ms: limit("NANOCLAW_CLAIM_STUCK_MS", claim, 60 * 1000, 10 * 1000),
        }
    }
}

/// ts: src/reconcile-session.ts#StuckDecision
#[derive(Clone, Debug, PartialEq)]
pub enum Verdict {
    Fine,
    Silent { heartbeat_age_ms: i64, ceiling_ms: i64 },
    Stuck { message_id: String, claim_age_ms: i64, tolerance_ms: i64 },
}

/// ts: src/reconcile-session.ts#decideStuckAction
///
/// Whether a container hangs. `unclaimed` are the due messages it has not taken.
pub fn judge(
    limits: Limits,
    now: i64,
    heartbeat: Option<i64>,
    started_at: Option<i64>,
    state: Option<&ContainerState>,
    claims: &[ProcessingClaim],
    unclaimed: &[DueMessage],
) -> Verdict {
    // A command may say how long it takes.
    let command = state.filter(|state| state.current_tool.as_deref() == Some("Bash"));
    let command_ms = command.and_then(|state| state.tool_declared_timeout_ms).unwrap_or(0);
    let tolerance_ms = limits.claim_ms.max(command_ms);
    let is_fresh = |at: &str| date::parse(at).is_some_and(|at| (0..=tolerance_ms).contains(&(now - at)));
    if let Some(alive_at) = heartbeat.or(started_at) {
        let heartbeat_age_ms = now - alive_at;
        let ceiling_ms = limits.ceiling_ms.max(command_ms);
        let has_fresh_work = claims.iter().any(|claim| is_fresh(&claim.status_changed))
            || !unclaimed.is_empty() && unclaimed.iter().all(|message| is_fresh(&message.due_since));
        if heartbeat_age_ms > ceiling_ms && !has_fresh_work {
            return Verdict::Silent { heartbeat_age_ms, ceiling_ms };
        }
    }
    for claim in claims {
        let Some(claimed_at) = date::parse(&claim.status_changed) else { continue };
        let claim_age_ms = now - claimed_at;
        if claim_age_ms > tolerance_ms && heartbeat.is_none_or(|heartbeat| heartbeat <= claimed_at) {
            return Verdict::Stuck { message_id: claim.message_id.clone(), claim_age_ms, tolerance_ms };
        }
    }
    Verdict::Fine
}

impl Host {
    /// ts: src/reconcile-session.ts#reconcileSession
    pub(crate) async fn reconcile(self: &Rc<Self>, session_id: &str) -> Result<()> {
        let Some(session) = self.db.session(session_id)?.filter(|session| session.status == "active") else {
            return Ok(());
        };
        if self.db.agent_group(&session.agent_group_id)?.is_none() {
            return Ok(());
        }
        if let Err(error) = self.look_after(&session).await {
            let fields = json!({"agentGroupId": session.agent_group_id, "sessionId": session.id,
                "err": log::err(&error)});
            log::error("Session mailbox sweep failed", fields);
        }
        Ok(())
    }

    async fn look_after(self: &Rc<Self>, session: &Session) -> Result<()> {
        let open = || self.existing_mailbox(&session.agent_group_id, &session.id);
        let Some(mailbox) = open()? else { return Ok(()) };
        mailbox.apply_processing_acks(&mailbox.terminal_processing_acks()?)?;
        let due = mailbox.count_due_messages()?;
        if due == 0 || self.containers.is_running(&session.id) {
            return self.maintain(&mailbox, session);
        }
        drop(mailbox);
        log::info("Waking container for due messages", json!({"sessionId": session.id, "count": due}));
        self.wake(session).await;
        open()?.map_or(Ok(()), |mailbox| self.maintain(&mailbox, session))
    }

    fn maintain(self: &Rc<Self>, mailbox: &MailboxSession, session: &Session) -> Result<()> {
        if self.containers.is_running(&session.id) {
            self.stop_if_stuck(mailbox, session)?;
        } else {
            release_claims(mailbox, session, "container not running")?;
        }
        self.schedule_next_runs(mailbox, session)?;
        let is_running = self.containers.is_running(&session.id);
        if is_task_thread(session.thread_id.as_deref()) && !is_running && mailbox.count_live_tasks()? == 0 {
            self.db.set_session_status(&session.id, "closed")?;
            let fields = json!({"sessionId": session.id, "threadId": session.thread_id});
            log::info("Closed spent task session", fields);
        }
        let before = date::to_iso(date::now() - ECHO_MAX_AGE_MS).unwrap_or_default();
        match mailbox.prune_pending_messages(ECHO_CHANNEL_TYPE, &before, ECHO_BACKLOG_CAP) {
            Ok(0) => {}
            Ok(pruned) => {
                log::info("Pruned session-echo backlog", json!({"sessionId": session.id, "pruned": pruned}));
            }
            Err(error) => {
                let fields = json!({"sessionId": session.id, "err": log::err(&error)});
                log::error("Echo backlog prune failed", fields);
            }
        }
        Ok(())
    }

    fn stop_if_stuck(self: &Rc<Self>, mailbox: &MailboxSession, session: &Session) -> Result<()> {
        // What an earlier container did says nothing about this one.
        let claim = shadow("session-claim-read", self.db.session_claim(&session.id)).flatten();
        let since = claim.and_then(|claim| date::parse(&claim.claimed_at?)).unwrap_or(0);
        let heartbeat = self.heartbeat_at(&session.agent_group_id, &session.id).filter(|at| *at >= since);
        let mut claims = mailbox.processing_claims()?;
        for claim in &mut claims {
            if date::parse(&claim.status_changed).is_some_and(|at| at < since) {
                claim.status_changed = date::to_iso(since).unwrap_or_default();
            }
        }
        let mut unclaimed = mailbox.due_inbound_messages()?;
        unclaimed.retain(|message| !claims.iter().any(|claim| claim.message_id == message.message_id));
        let started_at = self.containers.started_at(&session.id);
        let state = mailbox.container_state()?;
        let verdict = judge(self.limits, date::now(), heartbeat, started_at, state.as_ref(), &claims, &unclaimed);
        let reason = match verdict {
            Verdict::Fine => return Ok(()),
            Verdict::Silent { heartbeat_age_ms, ceiling_ms } => {
                let mut fields = json!({"sessionId": session.id, "heartbeatAgeMs": heartbeat_age_ms,
                    "ceilingMs": ceiling_ms});
                if claims.is_empty() {
                    log::info("Stopping idle container past absolute ceiling", fields);
                } else {
                    fields["claimsInFlight"] = json!(claims.len());
                    log::warn("Killing container past absolute ceiling", fields);
                }
                "absolute-ceiling"
            }
            Verdict::Stuck { message_id, claim_age_ms, tolerance_ms } => {
                let fields = json!({"sessionId": session.id, "messageId": message_id, "claimAgeMs": claim_age_ms,
                    "toleranceMs": tolerance_ms});
                log::warn("Killing container — message claimed then silent", fields);
                "claim-stuck"
            }
        };
        // Not before it is gone: until then it can still finish a message, and the claims are its own.
        let (host, session_id, session) = (self.clone(), session.id.clone(), session.clone());
        let release = move || {
            let mailbox = host.existing_mailbox(&session.agent_group_id, &session.id);
            let released = mailbox.and_then(|mailbox| match mailbox {
                Some(mailbox) => release_claims(&mailbox, &session, reason),
                None => Ok(()),
            });
            if let Err(error) = released {
                let fields = json!({"sessionId": session.id, "err": log::err(&error)});
                log::error("Failed to give back the messages of a stopped container", fields);
            }
        };
        self.stop_container(&session_id, reason, Some(Box::new(release)));
        Ok(())
    }
}

///
/// Give back the messages that a container took and did not finish, a bit later each time.
fn release_claims(mailbox: &MailboxSession, session: &Session, reason: &str) -> Result<()> {
    let now = date::now();
    for claim in mailbox.processing_claims()? {
        let Some(message) = mailbox.message_for_retry(&claim.message_id, InboundStatus::Pending)? else { continue };
        if message.process_after.as_deref().and_then(date::parse).is_some_and(|at| at > now) {
            continue;
        }
        if message.tries >= MAX_TRIES {
            mailbox.mark_message_failed(&message.id)?;
            let fields = json!({"messageId": message.id, "sessionId": session.id, "reason": reason});
            log::warn("Message marked as failed after max retries", fields);
            continue;
        }
        let pause = RETRY_BASE_MS << message.tries;
        mailbox.retry_with_backoff(&message.id, pause / 1000)?;
        let fields = json!({"messageId": message.id, "tries": message.tries, "backoffMs": pause, "reason": reason});
        log::info("Reset stale message with backoff", fields);
    }
    match mailbox.delete_orphan_processing_claims() {
        Ok(0) => {}
        Ok(cleared) => {
            let fields = json!({"sessionId": session.id, "cleared": cleared, "reason": reason});
            log::info("Cleared orphan processing claims", fields);
        }
        Err(error) => {
            let fields = json!({"sessionId": session.id, "err": log::err(&error)});
            log::warn("Failed to clear orphan processing claims", fields);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // verifies: src/reconcile-session.ts#decideStuckAction
    // verifies: src/reconcile-session.ts#ABSOLUTE_CEILING_MS
    #[test]
    fn only_a_silent_container_is_stuck() {
        let limits = Limits::new("", "nonsense");
        assert_eq!((limits.ceiling_ms, limits.claim_ms), (30 * 60_000, 60_000));
        let now = 100 * 60_000;
        let claim = |at: i64| ProcessingClaim { message_id: "m".into(), status_changed: date::to_iso(at).unwrap() };
        let judge =
            |heartbeat, started, claims: &[ProcessingClaim]| judge(limits, now, heartbeat, started, None, claims, &[]);
        assert_eq!(judge(None, None, &[]), Verdict::Fine);
        assert!(matches!(judge(None, Some(now - 31 * 60_000), &[]), Verdict::Silent { .. }));
        // It has just taken a message.
        assert_eq!(judge(Some(now - 31 * 60_000), None, &[claim(now - 1)]), Verdict::Fine);
        assert!(matches!(judge(Some(now - 90_000), None, &[claim(now - 80_000)]), Verdict::Stuck { .. }));
        assert_eq!(judge(Some(now - 70_000), None, &[claim(now - 80_000)]), Verdict::Fine);
    }

    // verifies: src/reconcile-session.ts#reconcileSession
    #[tokio::test]
    async fn a_task_session_without_tasks_closes() {
        let host = crate::host::testing::host();
        let group = host.create_test_group("ag-1");
        let (session, _) = host.resolve_task_session(&group.id, "daily-1").unwrap();
        host.reconcile(&session.id).await.unwrap();
        assert_eq!(host.db.session(&session.id).unwrap().unwrap().status, "closed");
    }
}
