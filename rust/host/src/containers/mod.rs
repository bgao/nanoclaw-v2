//! One container for each session that has work: started when a message wakes it, taken over when
//! the host restarts, and cleaned up after when it ends.
pub mod images;
pub(crate) mod spec;

use crate::db::coordination::{StopIntent, shadow};
use crate::db::sessions::Session;
use crate::docker::{Container, Ended, NetworkCheck};
use crate::host::Host;
use crate::reconcile::SWEEP;
use crate::session_spec::{SessionError, SessionKey};
use anyhow::{Context, Result, anyhow, bail};
use indexmap::IndexMap;
use jsrt::{date, json};
use nanoclaw_core::log;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::Duration;
use tokio::sync::watch;
use tokio::task::spawn_local;
use tokio::time::sleep;

pub fn provider_name(session: Option<&str>, group: Option<&str>) -> String {
    let set = |name: &&str| !name.is_empty();
    session.filter(set).or(group.filter(set)).unwrap_or("claude").to_lowercase()
}

const START_FAILED: &str = "start-failed";

/// A container that failed to start, or broke down soon after, would do so again at once: its
/// session waits for the next sweep. One that we stopped, or that ended well, does not.
fn is_worth_a_new_start(stop_reason: Option<&str>, ended: Option<Ended>, age_ms: i64) -> bool {
    let has_failed = match stop_reason {
        Some(reason) => reason == START_FAILED,
        None => ended.is_some_and(|ended| ended != Ended::Stopped),
    };
    !has_failed || age_ms >= SWEEP.as_millis() as i64
}

struct Running {
    container: Rc<Container>,
    /// The name people see in logs.
    name: String,
    started_at: i64,
    /// Our claim on the session. A higher number in the database is another host's.
    incarnation: i64,
    stop_reason: RefCell<Option<String>>,
    on_exit: RefCell<Vec<Box<dyn FnOnce()>>>,
    is_finishing: Cell<bool>,
    finished: watch::Sender<bool>,
}

impl Running {
    async fn finished(&self) {
        let _ = self.finished.subscribe().wait_for(|finished| *finished).await;
    }
}

/// The answer that everyone who waits for the same attempt gets.
type Attempt = watch::Receiver<Option<bool>>;

async fn outcome(mut attempt: Attempt) -> bool {
    attempt.wait_for(Option::is_some).await.is_ok_and(|done| *done == Some(true))
}

#[derive(Default)]
pub struct Containers {
    running: RefCell<IndexMap<String, Rc<Running>>>,
    waking: RefCell<HashMap<String, Attempt>>,
    adopting: RefCell<HashMap<String, Attempt>>,
    /// Containers of an earlier host that could not be claimed yet.
    unadopted: RefCell<HashSet<String>>,
    /// Of those, the ones to stop, and why.
    unstopped: RefCell<HashMap<String, String>>,
    /// Why no container may start now, if so.
    closed: RefCell<Option<String>>,
    /// Goes up each time starting is closed.
    closings: Cell<u64>,
    /// The host is stopping, and leaves its containers to the next one.
    is_leaving: Cell<bool>,
}

impl Containers {
    /// ts: src/container-runner.ts#getActiveContainerCount
    pub fn count(&self) -> usize {
        self.running.borrow().len()
    }
    /// ts: src/container-runner.ts#isContainerRunning
    pub fn is_running(&self, session_id: &str) -> bool {
        self.running.borrow().contains_key(session_id)
    }
    /// ts: src/container-runner.ts#getContainerStartedAtMs
    pub fn started_at(&self, session_id: &str) -> Option<i64> {
        self.running.borrow().get(session_id).map(|running| running.started_at)
    }
    pub fn leave(&self) {
        self.is_leaving.set(true);
    }
    fn check_open(&self) -> Result<()> {
        match &*self.closed.borrow() {
            Some(reason) => bail!("Gateway session admission is closed: {reason}"),
            None => Ok(()),
        }
    }
    fn holds(&self, session_id: &str, running: &Rc<Running>) -> bool {
        self.running.borrow().get(session_id).is_some_and(|current| Rc::ptr_eq(current, running))
    }
}

/// How long to wait before looking again at a claim that could not be read.
const CLAIM_RETRY: [u64; 3] = [5, 10, 15];
const FINISH_RETRY: Duration = Duration::from_secs(60);

/// What the host does with containers.
impl Host {
    /// ts: src/container-runner.ts#{abortGatewaySessionObservers,stopGatewaySessionsForUnavailability,resumeGatewaySessionAdmission}
    ///
    /// Without the gateway no agent may run.
    pub fn close_admission(self: &Rc<Self>, reason: &str) {
        self.containers.closed.replace(Some(reason.into()));
        self.containers.closings.set(self.containers.closings.get() + 1);
        self.stop_all("Gateway unavailable; stopping active sessions", reason);
    }
    pub fn open_admission(&self) {
        if let Some(reason) = self.containers.closed.take() {
            log::info("Gateway available again; reopening session admission", json!({"previousReason": reason}));
        }
    }
    fn stop_all(self: &Rc<Self>, what: &str, reason: &str) {
        if self.containers.is_leaving.get() {
            return;
        }
        let ids: Vec<String> = self.containers.running.borrow().keys().cloned().collect();
        log::error(what, json!({"reason": reason, "sessions": ids.len()}));
        for id in ids {
            self.stop_container(&id, "gateway-unavailable", None);
        }
    }

    /// Claim the session for this host. `None` when another host that is alive has it.
    fn claim_session(&self, session_id: &str, container_name: &str) -> Result<Option<i64>> {
        let current = self.db.session_claim(session_id)?;
        let now = date::now_iso();
        if let Some(holder) = current.as_ref().and_then(|claim| claim.claimed_by.as_deref())
            && holder != self.instance_id
            && self.db.live_host(holder, &now)?.is_some()
        {
            let fields = json!({"sessionId": session_id, "holder": holder, "claimant": self.instance_id});
            log::warn("Refusing session claim held by a live peer host", fields);
            return Ok(None);
        }
        let expected = current.map_or(0, |claim| claim.incarnation);
        self.db.try_claim_session(session_id, &self.instance_id, expected, Some(container_name), &now)
    }
    fn release_claim(&self, session_id: &str, incarnation: i64) {
        let released = self.db.release_session_claim(session_id, &self.instance_id, incarnation, &date::now_iso());
        shadow("session-claim-release", released);
    }
    pub(crate) fn clear_stop_intent(&self, session_id: &str) {
        shadow("stop-intent-clear", self.db.set_stop_intent(session_id, None, &date::now_iso()));
    }

    /// ts: src/container-runner.ts#wakeContainer
    ///
    /// Have a container for the session. False when there is none now; the sweep tries again.
    pub async fn wake(self: &Rc<Self>, session: &Session) -> bool {
        let mut session = session.clone();
        loop {
            let adoption = self.containers.adopting.borrow().get(&session.id).cloned();
            let Some(adoption) = adoption else { break };
            if !outcome(adoption).await {
                return false;
            }
            match self.db.session(&session.id) {
                Ok(Some(current)) if current.status == "active" => session = current,
                _ => return false,
            }
        }
        if self.containers.is_running(&session.id) {
            log::debug("Container already running", json!({"sessionId": session.id}));
            return true;
        }
        let waking = self.containers.waking.borrow().get(&session.id).cloned();
        if let Some(waking) = waking {
            log::debug("Container wake already in-flight — joining it", json!({"sessionId": session.id}));
            return outcome(waking).await;
        }
        let (done, attempt) = watch::channel(None);
        self.containers.waking.borrow_mut().insert(session.id.clone(), attempt.clone());
        let host = self.clone();
        // A task of its own, so that it goes on when the one who asked no longer waits.
        spawn_local(async move {
            let spawned = host.spawn_container(&session).await;
            if let Err(error) = &spawned {
                let mut fields = json!({"sessionId": session.id, "err": log::err(error)});
                log::warn("wakeContainer failed — host-sweep will retry", fields.clone());
                if let Some((kind, detail)) = error.downcast_ref().and_then(SessionError::refusal) {
                    fields = json!({"sessionId": session.id, "kind": kind, "detail": detail});
                    let what = "Container start refused — every retry fails the same way until the cause is fixed";
                    log::error(what, fields);
                }
            }
            host.containers.waking.borrow_mut().remove(&session.id);
            done.send_replace(Some(spawned.is_ok()));
        });
        outcome(attempt).await
    }

    async fn spawn_container(self: &Rc<Self>, session: &Session) -> Result<()> {
        if self.containers.unadopted.borrow().contains(&session.id) {
            let is_adopted = self.adopt_late(&session.id).await?;
            let is_active = || anyhow::Ok(self.db.session(&session.id)?.is_some_and(|now| now.status == "active"));
            if is_adopted || !is_active()? {
                return Ok(());
            }
        }
        let Some(group) = self.db.agent_group(&session.agent_group_id)? else {
            log::error("Agent group not found", json!({"agentGroupId": session.agent_group_id}));
            return Ok(());
        };
        self.write_destinations(&group.id, &session.id)?;
        self.write_session_routing(&group.id, &session.id)?;
        self.write_session_context(&group.id, &session.id)?;
        let config = self.write_container_config(&group.id)?;
        self.refresh_group_image(&group.id, config.text("imageTag"));
        let provider = provider_name(session.agent_provider.as_deref(), config.text("provider"));
        if provider != "claude" {
            bail!("The Rust host runs Claude only. Agents on '{provider}' need the TypeScript host.");
        }
        self.init_group_files(&group, None, Some(&provider))?;
        let mounts = self.session_mounts(&group, session, &config)?;
        self.containers.check_open()?;
        let closings = self.containers.closings.get();
        let contribution = self.gateway.session(&group.id, &group.name, Some(&provider)).await?;
        let check_open = || {
            self.containers.check_open()?;
            anyhow::ensure!(closings == self.containers.closings.get(), "Gateway session admission closed meanwhile");
            Ok(())
        };
        check_open()?;
        let spec = self.session_spec(&group, session, &config, mounts, contribution)?;
        let name = spec.label_name.clone();
        let fields = json!({"sessionId": session.id, "agentGroup": group.name, "containerName": name});
        log::info("Spawning session", fields);
        let Some(incarnation) = self.claim_session(&session.id, &name)? else {
            bail!("session {} is claimed by another live host process — not spawning a duplicate", session.id);
        };
        let _ = std::fs::remove_file(self.heartbeat_path(&group.id, &session.id));
        let prepared = self.docker.prepare(&spec).await;
        let container = prepared.inspect_err(|_| self.release_claim(&session.id, incarnation))?;
        let running = self.register(&session.id, container.clone(), name, incarnation);
        let start = || {
            check_open()?;
            self.watch_outbox(session);
            container.start()?;
            self.db.touch_session(&session.id, &date::now_iso())?;
            self.db.set_session_container(&session.id, "running")
        };
        if let Err(error) = start() {
            running.stop_reason.borrow_mut().get_or_insert_with(|| START_FAILED.into());
            self.finish(&session.id, &running, None).await;
            return Err(error);
        }
        self.watch_gateway();
        Ok(())
    }

    /// Keep the container, and clean up once it ends by itself.
    fn register(
        self: &Rc<Self>,
        session_id: &str,
        container: Rc<Container>,
        name: String,
        incarnation: i64,
    ) -> Rc<Running> {
        let running = Rc::new(Running {
            container,
            name,
            started_at: date::now(),
            incarnation,
            stop_reason: RefCell::default(),
            on_exit: RefCell::default(),
            is_finishing: Cell::new(false),
            finished: watch::Sender::new(false),
        });
        self.containers.running.borrow_mut().insert(session_id.into(), running.clone());
        let (host, session_id, watched) = (self.clone(), session_id.to_string(), running.clone());
        spawn_local(async move {
            tokio::select! {
                ended = watched.container.ended() => host.finish(&session_id, &watched, Some(ended)).await,
                () = watched.finished() => {}
            }
        });
        running
    }

    /// Clean up after a container, once. Whoever waits for `finished` goes on after the first try;
    /// what could not be done then is tried again until it is.
    async fn finish(self: &Rc<Self>, session_id: &str, running: &Rc<Running>, ended: Option<Ended>) {
        if running.is_finishing.replace(true) {
            return running.finished().await;
        }
        let is_done = self.try_finish(session_id, running, ended).await;
        running.finished.send_replace(true);
        if is_done {
            return self.look_again(session_id, running, ended);
        }
        let (host, session_id, running) = (self.clone(), session_id.to_string(), running.clone());
        spawn_local(async move {
            loop {
                sleep(FINISH_RETRY).await;
                if host.try_finish(&session_id, &running, ended).await {
                    return host.look_again(&session_id, &running, ended);
                }
            }
        });
    }

    /// Whoever wrote while the container ended still wants an answer.
    fn look_again(self: &Rc<Self>, session_id: &str, running: &Running, ended: Option<Ended>) {
        let age_ms = date::now() - running.started_at;
        if is_worth_a_new_start(running.stop_reason.borrow().as_deref(), ended, age_ms) {
            self.reconcile_soon(session_id);
        }
    }

    /// Whether our claim on the session is no longer the latest. `None` when that can't be read.
    async fn lost_claim(&self, session_id: &str, running: &Running) -> Option<bool> {
        for wait in CLAIM_RETRY.iter().map(Some).chain([None]) {
            match self.db.session_claim(session_id) {
                Ok(claim) => return Some(claim.is_some_and(|claim| claim.incarnation != running.incarnation)),
                Err(error) => {
                    let fields = json!({"sessionId": session_id, "err": log::err(&error)});
                    log::warn("Claim fence check failed", fields);
                }
            }
            if let Some(wait) = wait {
                sleep(Duration::from_secs(*wait)).await;
            }
        }
        None
    }

    async fn try_finish(self: &Rc<Self>, session_id: &str, running: &Rc<Running>, ended: Option<Ended>) -> bool {
        let fields = || json!({"sessionId": session_id, "containerName": running.name});
        if !self.containers.holds(session_id, running) {
            log::warn("Ignoring stale session finish — a newer runtime is registered", fields());
            return true;
        }
        match self.lost_claim(session_id, running).await {
            None => {
                log::warn("Claim fence unreadable — deferring finalization until the store answers", fields());
                return false;
            }
            Some(true) => {
                log::warn("Ignoring stale session finish — a newer incarnation holds the claim", fields());
                self.containers.running.borrow_mut().shift_remove(session_id);
                return true;
            }
            Some(false) => {}
        }
        let reason = running.stop_reason.borrow().clone();
        if let Err(error) = running.container.stop(reason.as_deref().unwrap_or("runtime-ended")).await {
            let fields = json!({"sessionId": session_id, "err": log::err(&error)});
            log::error("Session teardown incomplete; retaining its claim", fields);
            return false;
        }
        if let Err(error) = self.db.set_session_container(session_id, "stopped") {
            log::error("Failed to record stopped container", json!({"sessionId": session_id, "err": log::err(&error)}));
        }
        self.stop_typing(session_id);
        let mut ended_fields = fields();
        if let Some(Ended::Died(code)) = ended {
            ended_fields["exitCode"] = json!(code);
        }
        log::info("Session ended", ended_fields);
        self.containers.running.borrow_mut().shift_remove(session_id);
        self.release_claim(session_id, running.incarnation);
        for callback in running.on_exit.take() {
            callback();
        }
        true
    }

    /// ts: src/container-runner.ts#killContainer
    ///
    /// Stop the session's container, and run `on_exit` once it is gone.
    pub fn stop_container(self: &Rc<Self>, session_id: &str, reason: &str, on_exit: Option<Box<dyn FnOnce()>>) {
        let running = self.containers.running.borrow().get(session_id).cloned();
        let Some(running) = running else { return };
        running.on_exit.borrow_mut().extend(on_exit);
        running.stop_reason.replace(Some(reason.into()));
        let fields = json!({"sessionId": session_id, "reason": reason, "containerName": running.name});
        log::info("Killing container", fields);
        let (host, session_id, reason) = (self.clone(), session_id.to_string(), reason.to_string());
        spawn_local(async move {
            if let Err(error) = running.container.stop(&reason).await {
                let fields = json!({"sessionId": session_id, "reason": reason, "err": log::err(&error)});
                log::error("Failed to stop session", fields);
            }
            host.finish(&session_id, &running, None).await;
        });
    }

    /// Stop the session's container and start it again, also if the host itself stops in between.
    pub fn restart_container(self: &Rc<Self>, session_id: &str, reason: &str) {
        let intent = self.db.set_stop_intent(session_id, Some(StopIntent::RespawnAfterStop), &date::now_iso());
        shadow("stop-intent", intent);
        self.stop_container(session_id, reason, Some(self.respawn(session_id, false)));
    }

    /// Start the session again once its container is gone. The intent stays when that fails and
    /// `keep_intent` is set, for the next start of the host.
    fn respawn(self: &Rc<Self>, session_id: &str, keep_intent: bool) -> Box<dyn FnOnce()> {
        let (host, session_id) = (self.clone(), session_id.to_string());
        Box::new(move || {
            spawn_local(async move {
                let is_awake = match host.db.session(&session_id) {
                    Ok(Some(session)) => host.wake(&session).await,
                    _ => false,
                };
                if is_awake || !keep_intent {
                    host.clear_stop_intent(&session_id);
                }
            });
        })
    }

    /// ts: src/container-restart.ts#restartAgentGroupContainers
    ///
    /// Restart the group's running containers, or those of one session. With a message they start
    /// again at once to read it. Without one they do when there is work.
    pub fn restart_group(
        self: &Rc<Self>,
        agent_group_id: &str,
        only_session: Option<&str>,
        reason: &str,
        message: Option<&str>,
    ) -> Result<usize> {
        let mut count = 0;
        for session in self.db.sessions_of(agent_group_id)? {
            let is_wanted = only_session.is_none_or(|only| only == session.id);
            if !is_wanted || session.status != "active" || !self.containers.is_running(&session.id) {
                continue;
            }
            if let Some(text) = message.filter(|text| !text.is_empty()) {
                self.leave_wake_note(&session, "restart", text)?;
            }
            let mailbox = self.existing_mailbox(&session.agent_group_id, &session.id)?;
            let has_work = mailbox.is_some_and(|mailbox| mailbox.count_due_messages().is_ok_and(|due| due > 0));
            if has_work || message.is_some_and(|text| !text.is_empty()) {
                self.restart_container(&session.id, reason);
            } else {
                self.stop_container(&session.id, reason, None);
            }
            count += 1;
        }
        if count > 0 {
            let fields = json!({"agentGroupId": agent_group_id, "reason": reason, "count": count});
            log::info("Restarting agent group containers", fields);
        }
        Ok(count)
    }

    /// A message that only the session's next container reads, not the one that is stopping.
    pub fn leave_wake_note(self: &Rc<Self>, session: &Session, prefix: &str, text: &str) -> Result<()> {
        let mut note = crate::sessions::NewMessage::from_system(prefix, text);
        note.platform_id = Some(session.agent_group_id.clone());
        note.channel_type = Some("agent".into());
        note.on_wake = true;
        self.write_session_message(&session.agent_group_id, &session.id, note)
    }

    /// Take over a running container. An error says why it was not; it is stopped then, if ours.
    async fn adopt(self: &Rc<Self>, session: &Session, container: &Rc<Container>, incarnation: i64) -> Result<bool> {
        let connect = async {
            let missing = || format!("Agent group {} no longer exists", session.agent_group_id);
            let group = self.db.agent_group(&session.agent_group_id)?.with_context(missing)?;
            self.containers.check_open()?;
            self.gateway.session(&group.id, &group.name, None).await?;
            self.containers.check_open()
        };
        if let Err(error) = connect.await {
            let stopped = container.stop("gateway-adoption-failed").await;
            self.release_claim(&session.id, incarnation);
            if stopped.is_err() {
                self.containers.unstopped.borrow_mut().insert(session.id.clone(), "gateway-adoption-failed".into());
            }
            return Err(error);
        }
        let running = self.register(&session.id, container.clone(), container.name.clone(), incarnation);
        let wrong_network = match self.docker.check_network(&self.gateway.address(), &container.name).await {
            Ok(NetworkCheck::Keep) => None,
            Ok(NetworkCheck::Restart) => {
                let fields = json!({"sessionId": session.id, "containerName": container.name});
                let what = "Stopping adopted session: it is not on the network the current policy requires";
                log::warn(what, fields);
                Some("network-policy-changed")
            }
            Err(error) => {
                let fields = json!({"sessionId": session.id, "err": log::err(&error)});
                log::error("Network could not be reconciled for adopted session; stopping it", fields);
                Some("network-reconcile-failed")
            }
        };
        if let Some(reason) = wrong_network {
            self.stop_container(&session.id, reason, None);
            running.finished().await;
            return Ok(false);
        }
        self.db.touch_session(&session.id, &date::now_iso())?;
        self.db.set_session_container(&session.id, "running")?;
        self.watch_gateway();
        Ok(true)
    }

    /// ts: src/container-runner.ts#adoptRunningSessions
    ///
    /// Take over the containers that an earlier host left, and remove those that nobody needs.
    pub async fn adopt_containers(self: &Rc<Self>) -> Result<()> {
        let found = match self.docker.list().await {
            Ok(found) => found,
            Err(error) => {
                log::warn("Failed to list existing sessions for adoption", json!({"err": log::err(&error)}));
                return Ok(());
            }
        };
        let (mut adopted, mut stopped) = (0, 0);
        for (container, is_live) in found {
            let SessionKey { session_id, .. } = &container.key;
            let session = self.db.session(session_id)?.filter(|session| session.status == "active" && is_live);
            let group = session.as_ref().map(|session| self.db.agent_group(&session.agent_group_id)).transpose()?;
            let Some(session) = session.filter(|_| group.flatten().is_some()) else {
                let _ = container.stop("orphan-at-startup").await;
                stopped += 1;
                continue;
            };
            let incarnation = match self.claim_session(&session.id, &container.name) {
                Ok(Some(incarnation)) => incarnation,
                Ok(None) => {
                    let what = "Session adoption skipped — another live host process holds the claim";
                    log::warn(what, json!({"sessionId": session.id}));
                    continue;
                }
                Err(error) => {
                    let what = "Session claim write failed during adoption — leaving the container unadopted for retry";
                    log::error(what, json!({"sessionId": session.id, "err": log::err(&error)}));
                    self.containers.unadopted.borrow_mut().insert(session.id);
                    continue;
                }
            };
            match self.adopt(&session, &container, incarnation).await {
                Ok(true) => adopted += 1,
                Ok(false) => stopped += 1,
                Err(error) => {
                    let fields = json!({"sessionId": session.id, "err": log::err(&error)});
                    log::error("Gateway could not adopt running session; stopping it", fields);
                    stopped += 1;
                }
            }
        }
        self.docker.remove_leftovers().await;
        let _ = self.docker.resync().await;
        if adopted > 0 || stopped > 0 {
            log::info("Reconciled sessions at startup", json!({"adopted": adopted, "stopped": stopped}));
        }
        self.finish_restarts().await;
        Ok(())
    }

    /// Try again to take over a container. False when there is none any more.
    async fn adopt_late(self: &Rc<Self>, session_id: &str) -> Result<bool> {
        let forget = || {
            self.containers.unadopted.borrow_mut().remove(session_id);
            self.containers.unstopped.borrow_mut().remove(session_id);
        };
        let found = self.docker.list().await?;
        let live = found.into_iter().find(|(container, is_live)| container.key.session_id == session_id && *is_live);
        let Some((container, _)) = live else {
            forget();
            return Ok(false);
        };
        let session = self.db.session(session_id)?.filter(|session| session.status == "active");
        let to_stop = self.containers.unstopped.borrow().get(session_id).cloned();
        let to_stop = to_stop.or_else(|| session.is_none().then(|| "orphan-at-startup".into()));
        let Some(incarnation) = self.claim_session(session_id, &container.name)? else {
            forget();
            bail!("session {session_id} is claimed by another live host process — leaving its container alone");
        };
        if let Some(reason) = to_stop {
            let stopped = container.stop(&reason).await;
            self.release_claim(session_id, incarnation);
            if let Err(error) = stopped {
                self.containers.unstopped.borrow_mut().insert(session_id.into(), reason.clone());
                let what = format!("session {session_id}: surviving container could not be stopped ({reason})");
                return Err(error.context(what));
            }
            forget();
            return Ok(false);
        }
        let session = session.ok_or_else(|| anyhow!("session {session_id} is gone"))?;
        let is_adopted = self.adopt(&session, &container, incarnation).await?;
        forget();
        if is_adopted {
            let what = "Adopted surviving container on retry after a failed claim write";
            log::info(what, json!({"sessionId": session_id}));
        } else if self.containers.is_running(session_id) {
            bail!("session {session_id} is still stopping — not spawning a replacement yet");
        }
        Ok(is_adopted)
    }

    /// ts: src/container-runner.ts#retryPendingAdoptions
    pub async fn retry_adoptions(self: &Rc<Self>) {
        let waiting: Vec<String> = self.containers.unadopted.borrow().iter().cloned().collect();
        for session_id in waiting {
            if self.containers.is_running(&session_id) || self.containers.waking.borrow().contains_key(&session_id) {
                continue;
            }
            let (done, attempt) = watch::channel(None);
            self.containers.adopting.borrow_mut().insert(session_id.clone(), attempt);
            let retried = self.adopt_late(&session_id).await;
            if let Err(error) = &retried {
                let fields = json!({"sessionId": session_id, "err": log::err(error)});
                log::warn("Deferred adoption retry failed — the next sweep retries", fields);
            }
            self.containers.adopting.borrow_mut().remove(&session_id);
            done.send_replace(Some(retried.is_ok()));
        }
    }

    /// ts: src/container-runner.ts#honorPendingStopIntents
    ///
    /// Finish the restarts that an earlier host did not get to.
    async fn finish_restarts(self: &Rc<Self>) {
        let claims = match self.db.claims_with_stop_intent() {
            Ok(claims) => claims,
            Err(error) => {
                return log::warn("Failed to read pending stop intents", json!({"err": log::err(&error)}));
            }
        };
        for claim in claims.iter().filter(|claim| claim.stop_intent == Some(StopIntent::RespawnAfterStop)) {
            let session_id = &claim.session_id;
            if self.containers.unadopted.borrow().contains(session_id) {
                let what = "Deferring stop intent — session awaits claim-fenced adoption";
                log::warn(what, json!({"sessionId": session_id}));
                continue;
            }
            match self.db.session(session_id) {
                Ok(Some(session)) if session.status == "active" => {
                    if self.containers.is_running(session_id) {
                        log::info("Re-issuing interrupted restart", json!({"sessionId": session_id}));
                        let respawn = self.respawn(session_id, true);
                        self.stop_container(session_id, "restart-intent-recovery", Some(respawn));
                    } else if self.wake(&session).await {
                        self.clear_stop_intent(session_id);
                    }
                }
                _ => self.clear_stop_intent(session_id),
            }
        }
    }

    /// ts: src/container-runner.ts#stopOrphanedSessions
    ///
    /// Stop containers whose session or agent was deleted.
    pub fn stop_orphans(self: &Rc<Self>) -> Result<()> {
        let running: Vec<_> =
            self.containers.running.borrow().iter().map(|(id, running)| (id.clone(), running.clone())).collect();
        for (session_id, running) in running {
            let is_waking = self.containers.waking.borrow().contains_key(&session_id);
            if is_waking || running.stop_reason.borrow().is_some() {
                continue;
            }
            if let Some(session) = self.db.session(&session_id)?
                && self.db.agent_group(&session.agent_group_id)?.is_some()
            {
                continue;
            }
            let fields = json!({"sessionId": session_id, "containerName": running.name});
            log::warn("Stopping container whose session or agent group was deleted", fields);
            self.stop_container(&session_id, "orphaned", None);
        }
        Ok(())
    }

    /// Stop every session when the gateway stops answering. They start again with the next message.
    fn watch_gateway(self: &Rc<Self>) {
        let host = self.clone();
        spawn_local(async move {
            let in_use = || host.containers.count() > 0;
            if let Some(reason) = host.gateway.watch_health(in_use).await {
                host.stop_all("Gateway session became unavailable; stopping agent runtime", &reason);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_container_that_breaks_down_at_once_waits_for_the_sweep() {
        assert!(!is_worth_a_new_start(None, Some(Ended::Died(Some(1))), 500));
        assert!(!is_worth_a_new_start(Some(START_FAILED), None, 500));
        assert!(is_worth_a_new_start(None, Some(Ended::Died(Some(1))), 60_000));
        assert!(is_worth_a_new_start(None, Some(Ended::Stopped), 500));
        assert!(is_worth_a_new_start(Some("restart"), None, 500));
    }
}
