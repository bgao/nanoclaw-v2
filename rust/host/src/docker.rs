//! Runs session containers with the `docker` program.
//!
//! A container is found again by its labels, so one that outlives this process can be taken over
//! by the next. That it ended is only ever learned from Docker itself: events, and the end of our
//! own attached process, just say when to ask.
use crate::session_spec::{
    GROUP_LABEL, GatewayAddress, INSTALL_LABEL, MountPolicy, ROLE_LABEL, SESSION_LABEL, SessionError, SessionKey,
    SessionSpec,
};
use anyhow::{Context, Result, anyhow};
use jsrt::regex::{self, Regex};
use jsrt::{Value, json};
use nanoclaw_core::{id, log};
use sha2::{Digest, Sha256};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::process::Stdio;
use std::rc::Rc;
use std::sync::LazyLock;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::{Mutex, Notify};
use tokio::time::{Instant, sleep, timeout_at};

const BIN: &str = "docker";
const CALL_TIMEOUT: Duration = Duration::from_secs(30);
const STOP_GRACE_SECONDS: &str = "1";
const EVENTS_RETRY: (Duration, Duration) = (Duration::from_secs(1), Duration::from_secs(30));
/// How long to wait for a removal that Docker says it is already doing.
const REMOVAL_BUDGET: Duration = Duration::from_secs(15);
const REMOVAL_WAITS_MS: [u64; 4] = [200, 400, 800, 1000];

fn matches(pattern: &'static LazyLock<Regex>, error: &anyhow::Error) -> bool {
    regex::test(pattern, &error.to_string())
}
macro_rules! patterns {
    ($($name:ident = $pattern:literal;)+) => {
        $(static $name: LazyLock<Regex> = LazyLock::new(|| regex::literal($pattern, "i"));)+
    };
}
patterns! {
    REMOVAL_IN_PROGRESS = r"removal of container .+ is already in progress";
    CONTAINER_NOT_FOUND = r"No such (container|object)";
    IMAGE_MISSING = r"manifest unknown|pull access denied|not found: manifest|No such image";
    DOCKER_DOWN = r"Cannot connect to the Docker daemon|daemon is not running";
    MACHINE_FULL = r"no space left|cannot allocate memory";
    NETWORK_NOT_FOUND = r"no such network|not found";
}

/// Run `docker` and return what it prints. On failure, the error is what it had to say.
pub async fn run<S: AsRef<str>>(args: &[S], limit: Duration) -> Result<String> {
    let mut command = Command::new(BIN);
    command.args(args.iter().map(AsRef::as_ref)).stdin(Stdio::null()).kill_on_drop(true);
    finish(command, limit).await
}

/// The same, for a long job in a folder.
pub async fn run_in(folder: &Path, args: &[&str], limit: Duration) -> Result<String> {
    let mut command = Command::new(BIN);
    command.args(args).current_dir(folder).stdin(Stdio::null()).kill_on_drop(true);
    finish(command, limit).await
}

async fn finish(mut command: Command, limit: Duration) -> Result<String> {
    let output = tokio::time::timeout(limit, command.output()).await.context("docker took too long")??;
    if !output.status.success() {
        return Err(anyhow!("docker failed: {}", String::from_utf8_lossy(&output.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// ts: src/drivers/docker-driver.ts#normalizeDockerError
///
/// Docker's own words stay in the log.
fn session_error(error: &anyhow::Error) -> SessionError {
    if matches(&IMAGE_MISSING, error) {
        SessionError::ImageUnavailable
    } else if matches(&DOCKER_DOWN, error) {
        SessionError::RuntimeUnavailable
    } else if matches(&MACHINE_FULL, error) {
        SessionError::ResourcesExhausted
    } else {
        let reference = format!("docker-{}", jsrt::date::now());
        log::warn("Docker command failed", json!({"opaqueRef": reference, "dockerError": error.to_string()}));
        SessionError::Unknown(reference)
    }
}

/// How a container ended.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Ended {
    Stopped,
    Died(Option<i32>),
}

/// From the state and exit code of a container that no longer runs. Docker calls it "removing" for
/// a moment, as ours go away by themselves.
fn how_it_ended(state: Option<(&str, &str)>) -> Ended {
    match state {
        Some(("exited" | "removing" | "dead", code)) if code != "0" => Ended::Died(code.parse().ok()),
        _ => Ended::Stopped,
    }
}

#[derive(Debug, PartialEq)]
enum Status {
    Ready,
    Running,
    Ended(Ended),
}

/// What to do with a running container after the network rules may have changed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum NetworkCheck {
    Keep,
    Restart,
}

/// ts: src/drivers/docker-driver.ts#DockerSessionDriver
pub struct Docker {
    install: String,
    policy: MountPolicy,
    /// The network without internet that agents must be on, if this install wants that.
    locked_network: Option<String>,
    /// One look at that network at a time: two that find it missing would both make it.
    locking: Mutex<()>,
    /// A session has asked for the network. Before that there is nothing to look after.
    is_lock_used: Cell<bool>,
    /// Every container handed out, so that a missed event can be made up for.
    known: RefCell<HashMap<String, Rc<Container>>>,
    watching: Cell<bool>,
}

impl Docker {
    pub fn new(install: String, policy: MountPolicy, locked_network: Option<String>) -> Self {
        Self {
            install,
            policy,
            locked_network,
            locking: Mutex::default(),
            is_lock_used: Cell::new(false),
            known: RefCell::default(),
            watching: Cell::new(false),
        }
    }

    pub fn policy(&self) -> &MountPolicy {
        &self.policy
    }

    /// ts: src/drivers/docker-driver.ts#ensureDockerRunning
    pub async fn ensure_running(&self) -> Result<()> {
        let Err(error) = run(&["info"], Duration::from_secs(10)).await else {
            log::debug("Container runtime already running", Value::Null);
            return Ok(());
        };
        log::error("Failed to reach container runtime", json!({"err": log::err(&error)}));
        eprintln!(
            "
╔════════════════════════════════════════════════════════════════╗
║  FATAL: Container runtime failed to start                      ║
║                                                                ║
║  Agents cannot run without a container runtime. To fix:        ║
║  1. Ensure Docker is installed and running                     ║
║  2. Run: docker info                                           ║
║  3. Restart NanoClaw                                           ║
╚════════════════════════════════════════════════════════════════╝
"
        );
        Err(error.context("Container runtime is required but failed to start"))
    }

    /// Make the container, or take over the one that is already there. Does not start it.
    pub async fn prepare(self: &Rc<Self>, spec: &SessionSpec) -> Result<Rc<Container>> {
        self.policy.check(spec)?;
        let name = container_name(&spec.key);
        let network = self.network_args(&spec.gateway).await?;
        if self.is_same_session(&name, &spec.key).await? {
            let verdict = self.check_network(&spec.gateway, &name).await.unwrap_or_else(|error| {
                log::warn(
                    "Network check failed for existing container",
                    json!({"containerName": name, "error": log::err(&error)}),
                );
                NetworkCheck::Restart
            });
            if verdict == NetworkCheck::Keep {
                return Ok(self.track(spec.key.clone(), name, false));
            }
            log::warn(
                "Replacing existing container that is not on the required network",
                json!({"containerName": name}),
            );
            run(&["rm", "--force", &name], CALL_TIMEOUT).await.map_err(|error| session_error(&error))?;
        }
        // Docker would make a folder, owned by root, for a source that is missing.
        if let Some(mount) = spec.mounts.iter().find(|mount| !mount.host_path.exists()) {
            let detail = format!("mount source missing: {}", mount.host_path.display());
            return Err(SessionError::SpecInvalid(detail).into());
        }
        if let Err(error) = run(&create_args(spec, &name, &network), CALL_TIMEOUT).await {
            let _ = run(&["rm", "--force", &name], CALL_TIMEOUT).await;
            return Err(session_error(&error).into());
        }
        Ok(self.track(spec.key.clone(), name, true))
    }

    fn track(self: &Rc<Self>, key: SessionKey, name: String, fresh: bool) -> Rc<Container> {
        let container = Rc::new(Container {
            key,
            name,
            fresh,
            started: Cell::new(false),
            stopping: Cell::new(false),
            removed: Cell::new(false),
            exit: Cell::new(None),
            attached: Cell::new(None),
            ended: Cell::new(None),
            changed: Notify::new(),
            teardown: Mutex::new(()),
        });
        self.known.borrow_mut().insert(container.key.session_id.clone(), container.clone());
        self.watch();
        container
    }

    /// Whether the container of this name is this session's. One that belongs to another is an error.
    async fn is_same_session(&self, name: &str, key: &SessionKey) -> Result<bool> {
        let label = |label: &str| format!("{{{{index .Config.Labels \"{label}\"}}}}");
        let format = [INSTALL_LABEL, GROUP_LABEL, SESSION_LABEL].map(label).join("|");
        let Ok(out) = run(&["inspect", "--format", &format, name], CALL_TIMEOUT).await else { return Ok(false) };
        let found: Vec<&str> = out.trim().split('|').collect();
        if found == [&*key.install, &*key.agent_group_id, &*key.session_id] {
            return Ok(true);
        }
        log::warn(
            "Container name collision: existing container is not this session",
            json!({"containerName": name, "session": key.session_id, "found": found}),
        );
        Err(SessionError::Unknown(format!("name-collision-{name}")).into())
    }

    /// This install's agent containers, and whether each is running.
    pub async fn list(self: &Rc<Self>) -> Result<Vec<(Rc<Container>, bool)>> {
        let install = format!("label={INSTALL_LABEL}={}", self.install);
        let format = format!(
            "{{{{.Names}}}}|{{{{.State}}}}|{{{{.Label \"{GROUP_LABEL}\"}}}}|{{{{.Label \"{SESSION_LABEL}\"}}}}"
        );
        let agents = format!("label={ROLE_LABEL}=agent");
        let args = ["ps", "-a", "--filter", &install, "--filter", &agents, "--format", &format];
        let out = run(&args, CALL_TIMEOUT).await.map_err(|error| session_error(&error))?;
        let mut found = Vec::new();
        for line in out.lines() {
            let [name, state, agent_group_id, session_id] = line.split('|').collect::<Vec<_>>()[..] else { continue };
            let key = SessionKey {
                install: self.install.clone(),
                agent_group_id: agent_group_id.into(),
                session_id: session_id.into(),
            };
            let known = self.known.borrow().get(session_id).filter(|known| known.name == name).cloned();
            let container = known.unwrap_or_else(|| self.track(key, name.into(), false));
            found.push((container, is_live(state)));
        }
        Ok(found)
    }

    /// Ask about every container that Docker no longer lists as alive, in case an event was missed.
    pub async fn resync(self: &Rc<Self>) -> Result<()> {
        let waiting = |container: &Rc<Container>| container.ended.get().is_none() && !container.stopping.get();
        let known: Vec<_> = self.known.borrow().values().filter(|c| waiting(c)).cloned().collect();
        if known.is_empty() {
            return Ok(());
        }
        let live = self.list().await?;
        for container in known {
            if !live.iter().any(|(listed, is_live)| *is_live && listed.key == container.key) {
                container.check().await;
            }
        }
        Ok(())
    }

    /// Follow this install's container events, for as long as the process lives.
    fn watch(self: &Rc<Self>) {
        if self.watching.replace(true) {
            return;
        }
        let docker = self.clone();
        tokio::task::spawn_local(async move {
            let mut wait = EVENTS_RETRY.0;
            loop {
                if docker.follow_events().await {
                    wait = EVENTS_RETRY.0;
                }
                sleep(wait).await;
                wait = (wait * 2).min(EVENTS_RETRY.1);
                // What happened while nobody was listening is not told again.
                tokio::task::spawn_local({
                    let docker = docker.clone();
                    async move { docker.resync().await }
                });
            }
        });
    }

    /// Returns when the stream ends, and whether it told us anything.
    async fn follow_events(self: &Rc<Self>) -> bool {
        let install = format!("label={INSTALL_LABEL}={}", self.install);
        let args = ["events", "--filter", "type=container", "--filter", &install, "--format", "{{json .}}"];
        let mut command = Command::new(BIN);
        command.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true);
        let Ok(mut child) = command.spawn() else { return false };
        let Some(stdout) = child.stdout.take() else { return false };
        let mut lines = BufReader::new(stdout).lines();
        let mut heard = false;
        while let Ok(Some(line)) = lines.next_line().await {
            heard = true;
            let session = jsrt::json::parse(&line).ok().and_then(|event| ended_session(&event));
            let container = session.and_then(|id| self.known.borrow().get(&id).cloned());
            if let Some(container) = container {
                tokio::task::spawn_local(async move { container.check().await });
            }
        }
        heard
    }

    /// Clear away what earlier runs of this install left behind.
    pub async fn remove_leftovers(&self) {
        let install = format!("label={INSTALL_LABEL}={}", self.install);
        let format = format!("{{{{.Names}}}}|{{{{.Label \"{SESSION_LABEL}\"}}}}|{{{{.Label \"{ROLE_LABEL}\"}}}}");
        // The gateway's own container carries our install label but belongs to no session.
        let removable = |line: &&str| !line.ends_with("||gateway");
        let name = |line: &str| line.split('|').next().unwrap_or_default().to_string();
        let ended = ["--filter", "status=exited", "--filter", "status=created", "--filter", "status=dead"];
        let mut args = vec!["ps", "-a", "--filter", &install];
        args.extend(ended);
        args.extend(["--format", &format]);
        match run(&args, CALL_TIMEOUT).await {
            Ok(out) => {
                remove("Removed orphaned containers", &["rm", "--force"], out.lines().filter(removable).map(name)).await
            }
            Err(error) => log::warn("Failed to clean up orphaned containers", json!({"err": log::err(&error)})),
        }
        match run(&["ps", "--filter", &install, "--format", &format], CALL_TIMEOUT).await {
            Ok(out) => {
                let nameless = out.lines().filter(|line| line.split('|').nth(1) == Some("")).filter(removable);
                remove("Stopped pre-seam containers", &["rm", "--force"], nameless.map(name)).await;
            }
            Err(error) => log::warn("Failed to clean up pre-seam containers", json!({"err": log::err(&error)})),
        }
        match run(&["network", "ls", "--filter", &install, "--format", "{{.Name}}"], CALL_TIMEOUT).await {
            Ok(out) => remove("Removed orphaned networks", &["network", "rm"], out.lines().map(name)).await,
            Err(error) => log::warn("Failed to list install-owned networks", json!({"err": log::err(&error)})),
        }
    }

    /// ts: src/egress-lockdown.ts#{ensureEgressNetwork,egressNetworkArgs}
    async fn network_args(&self, gateway: &GatewayAddress) -> Result<Vec<String>> {
        if let Some(network) = &self.locked_network {
            self.lock_network(network, gateway).await?;
            log::info("Egress lockdown active", json!({"network": network}));
            return Ok(vec!["--network".into(), network.clone()]);
        }
        let on_linux = cfg!(target_os = "linux");
        Ok(on_linux.then(|| format!("--add-host={}:host-gateway", gateway.endpoint)).into_iter().collect())
    }

    /// Whether a running container is where today's rules want it.
    pub async fn check_network(&self, gateway: &GatewayAddress, name: &str) -> Result<NetworkCheck> {
        let Some(network) = &self.locked_network else { return Ok(NetworkCheck::Keep) };
        self.lock_network(network, gateway).await?;
        let out = run(&["inspect", "--format", "{{json .NetworkSettings.Networks}}", name], CALL_TIMEOUT).await?;
        let attached = jsrt::json::parse(&out)?;
        let names: Vec<&String> = attached.as_object().into_iter().flat_map(|networks| networks.keys()).collect();
        Ok(if names == [network] { NetworkCheck::Keep } else { NetworkCheck::Restart })
    }

    /// The network may have gone since it was made, with a Docker restart for one.
    pub async fn reheal_network(&self, gateway: &GatewayAddress) -> Result<()> {
        match &self.locked_network {
            Some(network) if self.is_lock_used.get() => self.lock_network(network, gateway).await,
            _ => Ok(()),
        }
    }

    async fn lock_network(&self, network: &str, gateway: &GatewayAddress) -> Result<()> {
        self.is_lock_used.set(true);
        let _turn = self.locking.lock().await;
        let refuse = |why: String| {
            anyhow!(
                "Egress lockdown is on (NANOCLAW_EGRESS_LOCKDOWN=true) but {why}. Refusing to spawn with open egress."
            )
        };
        let limit = Duration::from_secs(15);
        match run(&["network", "inspect", network, "--format", "{{.Internal}}"], limit).await {
            Ok(out) if out.trim() == "true" => {}
            Ok(_) => return Err(refuse(format!("the \"{network}\" network is not internal"))),
            Err(error) if matches(&NETWORK_NOT_FOUND, &error) => {
                let created = run(&["network", "create", "--internal", network], limit).await;
                created.map_err(|_| refuse(format!("the \"{network}\" internal network could not be created")))?;
            }
            Err(_) => return Err(refuse(format!("the \"{network}\" network could not be inspected"))),
        }
        let attached = async || {
            let format = "{{range .Containers}}{{.Name}} {{end}}";
            let out = run(&["network", "inspect", network, "--format", format], limit).await;
            out.is_ok_and(|names| names.split_whitespace().any(|name| name == gateway.container))
        };
        if attached().await {
            return Ok(());
        }
        let connect = ["network", "connect", "--alias", &gateway.endpoint, network, &gateway.container];
        if run(&connect, limit).await.is_ok() && attached().await {
            log::info(
                "Egress lockdown: gateway attached",
                json!({"network": network, "gateway": gateway.container, "endpoint": gateway.endpoint}),
            );
            return Ok(());
        }
        Err(refuse(format!("gateway target \"{}\" could not be attached to \"{network}\"", gateway.container)))
    }
}

/// Networks in use, and things already gone, refuse to go. That is fine.
async fn remove(done: &str, command: &[&str], names: impl Iterator<Item = String>) {
    let mut removed = Vec::new();
    for name in names {
        if run(&[command, &[&*name]].concat(), CALL_TIMEOUT).await.is_ok() {
            removed.push(name);
        }
    }
    if !removed.is_empty() {
        log::info(done, json!({"count": removed.len(), "names": removed}));
    }
}

/// One session's container.
pub struct Container {
    pub key: SessionKey,
    pub name: String,
    /// Made by this process and not started yet.
    fresh: bool,
    started: Cell<bool>,
    stopping: Cell<bool>,
    removed: Cell<bool>,
    /// The exit code of our attached process, once it ended. A signal leaves none.
    exit: Cell<Option<Option<i32>>>,
    attached: Cell<Option<u32>>,
    ended: Cell<Option<Ended>>,
    changed: Notify,
    teardown: Mutex<()>,
}

impl Container {
    /// Start it and stay attached: its last lines of errors are all that is left once it is gone.
    pub fn start(self: &Rc<Self>) -> Result<()> {
        if self.started.replace(true) {
            return Ok(());
        }
        let mut command = Command::new(BIN);
        command.args(["start", "--attach", &self.name]).stdin(Stdio::null()).stdout(Stdio::null());
        // Not in our process group: stopping the host from a terminal must not stop its agents.
        command.stderr(Stdio::piped()).process_group(0);
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                self.exit.set(Some(None));
                return Err(session_error(&error.into()).into());
            }
        };
        self.attached.set(child.id());
        let container = self.clone();
        tokio::task::spawn_local(async move {
            let mut tail = VecDeque::new();
            if let Some(stderr) = child.stderr.take() {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if line.trim().is_empty() {
                        continue;
                    }
                    log::debug(&line, json!({"container": container.name}));
                    tail.push_back(line);
                    if tail.len() > 10 {
                        tail.pop_front();
                    }
                }
            }
            let code = child.wait().await.ok().and_then(|status| status.code());
            container.attached.set(None);
            container.exit.set(Some(code));
            // The end may be known, and the cleanup under way, before we get here.
            let has_died = matches!(container.ended.get(), Some(Ended::Died(_)));
            if (has_died || !container.stopping.get()) && code.is_some_and(|code| code != 0) && !tail.is_empty() {
                log::warn(
                    "Container exited non-zero",
                    json!({"containerName": container.name, "code": code, "stderrTail": tail}),
                );
            }
            container.check().await;
        });
        Ok(())
    }

    /// Wait until it has ended by itself. Never returns for one we were asked to stop.
    pub async fn ended(&self) -> Ended {
        loop {
            let changed = self.changed.notified();
            if let Some(ended) = self.ended.get() {
                return ended;
            }
            changed.await;
        }
    }

    async fn check(&self) {
        if self.ended.get().is_some() || self.stopping.get() {
            return;
        }
        if let Status::Ended(how) = self.status().await
            && !self.stopping.get()
        {
            self.ended.set(Some(how));
            self.changed.notify_waiters();
        }
    }

    async fn status(&self) -> Status {
        let format = "{{.State.Status}}|{{.State.ExitCode}}";
        let Ok(out) = run(&["inspect", "--format", format, &self.name], CALL_TIMEOUT).await else {
            // Docker removes a container as it ends, so what our attached process saw is the only trace.
            return match self.exit.get() {
                Some(Some(code)) if code != 0 && !self.stopping.get() => Status::Ended(Ended::Died(Some(code))),
                None if self.started.get() && !self.stopping.get() => Status::Running,
                None if self.fresh && !self.started.get() => Status::Ready,
                _ => Status::Ended(Ended::Stopped),
            };
        };
        match out.trim().split_once('|') {
            Some(("running", _)) => Status::Running,
            Some(("created", _)) => Status::Ready,
            state => Status::Ended(how_it_ended(state)),
        }
    }

    /// Stop and remove it. Whoever else asks meanwhile waits for the same removal.
    pub async fn stop(&self, reason: &str) -> Result<()> {
        log::info("Stopping session container", json!({"containerName": self.name, "reason": reason}));
        self.stopping.set(true);
        let _one_at_a_time = self.teardown.lock().await;
        if self.removed.get() {
            self.kill_attached();
            return Ok(());
        }
        if run(&["stop", "-t", STOP_GRACE_SECONDS, &self.name], CALL_TIMEOUT).await.is_err() {
            self.kill_attached();
        }
        if let Err(error) = run(&["rm", "--force", &self.name], CALL_TIMEOUT).await {
            self.wait_for_removal(error).await?;
        }
        self.removed.set(true);
        Ok(())
    }

    fn kill_attached(&self) {
        if let Some(pid) = self.attached.get().and_then(|pid| rustix::process::Pid::from_raw(pid as i32)) {
            let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
        }
    }

    /// `docker rm` fails while Docker's own removal of the ended container is still going.
    async fn wait_for_removal(&self, error: anyhow::Error) -> Result<()> {
        if matches(&CONTAINER_NOT_FOUND, &error) {
            return Ok(());
        }
        if !matches(&REMOVAL_IN_PROGRESS, &error) {
            return match self.removal_status(CALL_TIMEOUT).await? {
                None => Ok(()),
                Some(_) => Err(session_error(&error).into()),
            };
        }
        let deadline = Instant::now() + REMOVAL_BUDGET;
        let left = || deadline.saturating_duration_since(Instant::now()).max(Duration::from_secs(1));
        for step in 0.. {
            match self.removal_status(left()).await?.as_deref() {
                None => return Ok(()),
                Some("removing") => {}
                Some(_) => match run(&["rm", "--force", &self.name], left()).await {
                    Ok(_) => return Ok(()),
                    Err(error) if matches(&CONTAINER_NOT_FOUND, &error) => return Ok(()),
                    Err(error) if matches(&REMOVAL_IN_PROGRESS, &error) => {}
                    Err(error) => return Err(session_error(&error).into()),
                },
            }
            if Instant::now() >= deadline {
                break;
            }
            let wait = REMOVAL_WAITS_MS[step.min(REMOVAL_WAITS_MS.len() - 1)];
            let _ = timeout_at(deadline, sleep(Duration::from_millis(wait))).await;
        }
        Err(session_error(&error).into())
    }

    /// `None` once it is gone.
    async fn removal_status(&self, limit: Duration) -> Result<Option<String>> {
        let args = ["inspect", "--type", "container", "--format", "{{.State.Status}}", &self.name];
        match run(&args, limit).await {
            Ok(out) => Ok(Some(out.trim().into())),
            Err(error) if matches(&CONTAINER_NOT_FOUND, &error) => Ok(None),
            Err(error) => Err(session_error(&error).into()),
        }
    }
}

/// ts: src/drivers/docker-driver.ts#dockerStatePhase
fn is_live(state: &str) -> bool {
    matches!(state, "running" | "paused" | "restarting")
}

/// ts: src/drivers/docker-driver.ts#dockerEventToSessionEvent
///
/// The session whose container this event says has ended.
fn ended_session(event: &Value) -> Option<String> {
    let ended = matches!(event["Action"].as_str(), Some("die" | "destroy"));
    let session = event["Actor"]["Attributes"][SESSION_LABEL].as_str().filter(|id| !id.is_empty());
    session.filter(|_| ended).map(String::from)
}

/// ts: src/drivers/docker-driver.ts#agentContainerName
///
/// The same for the same session, always: that is what stops two hosts from starting two.
pub fn container_name(key: &SessionKey) -> String {
    let legal = |c: char| if c.is_ascii_alphanumeric() || "_.-".contains(c) { c } else { '-' };
    let raw: String = format!("{}-{}", key.install, key.session_id).chars().map(legal).collect();
    if raw.len() <= 48 {
        return format!("ncl-{raw}");
    }
    let digest = id::hex(&Sha256::digest(format!("{}\0{}", key.install, key.session_id)));
    format!("ncl-{}-{}", &raw[..39], &digest[..8])
}

/// ts: src/drivers/docker-driver.ts#{hardeningArgs,resourceArgs,userArgs,mountArgs,envArgs,labelArgs}
fn create_args(spec: &SessionSpec, name: &str, network: &[String]) -> Vec<String> {
    let mut args: Vec<String> = ["create", "--rm", "--name", name].map(String::from).into();
    let mut option = |name: &str, value: String| args.extend([name.into(), value]);
    for (label, value) in spec.labels() {
        option("--label", format!("{label}={value}"));
    }
    let limits = &spec.resources;
    if let Some(cpus) = &limits.cpus {
        option("--cpus", cpus.clone());
    }
    if let Some(memory) = limits.memory_mb.filter(|&mb| mb > 0) {
        option("--memory", format!("{memory}m"));
    }
    if let Some(shm) = limits.shm_size_mb.filter(|&mb| mb > 0) {
        args.push(format!("--shm-size={shm}m"));
    }
    // `--init` reaps the browsers and shells agents leave behind.
    args.extend(["--cap-drop=ALL", "--security-opt", "no-new-privileges", "--init"].map(String::from));
    let mut option = |name: &str, value: String| args.extend([name.into(), value]);
    if let Some(pids) = limits.pids_limit {
        option("--pids-limit", pids.to_string());
    }
    if let Some((user, group)) = spec.run_as {
        option("--user", format!("{user}:{group}"));
    }
    for (key, value) in spec.env.iter().chain(&spec.contributed_env) {
        option("-e", format!("{key}={value}"));
    }
    for mount in &spec.mounts {
        let mode = if mount.read_only { ":ro" } else { "" };
        option("-v", format!("{}:{}{mode}", mount.host_path.display(), mount.container_path));
    }
    args.extend(network.iter().cloned());
    if let Some((entrypoint, rest)) = spec.command.split_first() {
        args.extend(["--entrypoint".into(), entrypoint.clone(), spec.image.clone()]);
        args.extend(rest.iter().cloned());
    } else {
        args.push(spec.image.clone());
    }
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(install: &str, session: &str) -> String {
        container_name(&SessionKey { install: install.into(), agent_group_id: "ag".into(), session_id: session.into() })
    }

    // verifies: src/drivers/docker-driver.ts#agentContainerName
    #[test]
    fn container_names_are_short_and_legal() {
        assert_eq!(name("abc123", "sess-1:x"), "ncl-abc123-sess-1-x");
        let long = name("abc123", &"s".repeat(80));
        assert_eq!(long.len(), 4 + 39 + 1 + 8);
        assert_ne!(long, name("abc123", &"s".repeat(81)));
    }

    // verifies: src/drivers/docker-driver.ts#dockerEventToSessionEvent
    #[test]
    fn only_an_end_is_worth_asking_about() {
        let event = |action: &str| json!({"Action": action, "Actor": {"Attributes": {"nanoclaw-session": "s1"}}});
        assert_eq!(ended_session(&event("die")).as_deref(), Some("s1"));
        assert_eq!(ended_session(&event("destroy")).as_deref(), Some("s1"));
        assert_eq!(ended_session(&event("start")), None);
        assert_eq!(ended_session(&json!({"Action": "die"})), None);
    }

    #[test]
    fn a_failed_container_that_is_being_removed_has_died() {
        assert_eq!(how_it_ended(Some(("removing", "1"))), Ended::Died(Some(1)));
        assert_eq!(how_it_ended(Some(("exited", "3"))), Ended::Died(Some(3)));
        assert_eq!(how_it_ended(Some(("removing", "0"))), Ended::Stopped);
        assert_eq!(how_it_ended(None), Ended::Stopped);
    }
}
