//! What happens around a start: a pause after repeated crashes, a check that the last update was
//! complete, and a sign for other hosts that this one is alive.
use crate::db::coordination::{HostInstance, shadow};
use crate::host::Host;
use anyhow::{Context, Result};
use jsrt::{Value, date, json};
use nanoclaw_core::log;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::rc::Rc;
use std::time::Duration;
use tokio::task::spawn_local;
use tokio::time::sleep;

const FORGET_CRASHES_MS: i64 = 60 * 60 * 1000;
/// How long to wait before each start, in seconds.
const PAUSES: [u64; 7] = [0, 0, 10, 30, 120, 300, 900];

/// ts: src/circuit-breaker.ts#enforceStartupBackoff
///
/// Wait if the host has crashed a few times just now.
pub async fn pause_after_crashes(data_dir: &Path) -> Result<()> {
    let file = data_dir.join("circuit-breaker.json");
    let now = date::now();
    let last = fs::read(&file).ok().and_then(|text| serde_json::from_slice::<Value>(&text).ok());
    let mut attempt = 1;
    if let Some(last) = last {
        let mut fields = json!({"previousAttempt": last["attempt"], "previousTimestamp": last["timestamp"]});
        let elapsed = last["timestamp"].as_str().and_then(date::parse).map(|at| now - at);
        if let Some(elapsed) = elapsed.filter(|elapsed| *elapsed < FORGET_CRASHES_MS) {
            attempt = last["attempt"].as_u64().unwrap_or(0) as usize + 1;
            fields["elapsedSec"] = json!((elapsed + 500).div_euclid(1000));
            log::warn("Previous startup was not a clean shutdown", fields);
        } else {
            log::info("Circuit breaker reset — last startup was over 1h ago", fields);
        }
    }
    fs::create_dir_all(data_dir)?;
    let state = json!({"attempt": attempt, "timestamp": date::to_iso(now)});
    fs::write(&file, jsrt::json::stringify_pretty(&state, 2) + "\n")?;
    let pause = PAUSES[(attempt - 1).min(PAUSES.len() - 1)];
    if pause > 0 {
        let resume_at = date::to_iso(now + pause as i64 * 1000);
        let fields = json!({"attempt": attempt, "delaySec": pause, "resumeAt": resume_at});
        log::warn("Circuit breaker: delaying startup due to repeated crashes", fields);
        sleep(Duration::from_secs(pause)).await;
        log::info("Circuit breaker: backoff complete, resuming startup", json!({"attempt": attempt}));
    }
    Ok(())
}

/// ts: src/circuit-breaker.ts#resetCircuitBreaker
pub fn forget_crashes(data_dir: &Path) {
    if fs::remove_file(data_dir.join("circuit-breaker.json")).is_ok() {
        log::info("Circuit breaker reset on clean shutdown", json!({}));
    }
}

/// ts: src/upgrade-state.ts#CodeIdentity
///
/// Which code this is. The commit and tree are `unknown` when Git cannot tell.
fn code_identity(root: &Path) -> Result<Value> {
    let file = root.join("package.json");
    let package: Value = serde_json::from_slice(&fs::read(&file)?)?;
    let version = package["version"].as_str().filter(|version| !version.is_empty());
    let version = version.with_context(|| format!("No version field in {}", file.display()))?;
    let git = |revision: &str| {
        let output = Command::new("git").args(["rev-parse", "--verify", revision]).current_dir(root).output().ok()?;
        output.status.success().then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
    };
    let (commit, tree) = git("HEAD").zip(git("HEAD^{tree}")).unwrap_or(("unknown".into(), "unknown".into()));
    Ok(json!({"version": version, "commit": commit, "tree": tree}))
}

/// ts: src/upgrade-state.ts#readUpgradeState
fn recorded_identity(root: &Path) -> Option<Value> {
    let file = root.join("data/upgrade-state.json");
    let shown = file.to_string_lossy();
    let text = match fs::read(&file) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => {
            let fields = json!({"path": shown, "err": error.to_string()});
            log::warn("Could not read upgrade marker; treating as absent", fields);
            return None;
        }
    };
    let recorded = serde_json::from_slice::<Value>(&text).ok();
    if recorded.is_none() {
        log::warn("Upgrade marker is corrupt; treating as absent", json!({"path": shown}));
    }
    recorded.filter(|recorded| !recorded.is_null())
}

/// ts: src/upgrade-state.ts#{enforceUpgradeTripwire,isUpgradeCurrent}
///
/// Whether the code is what the last update left. If not, tell the person and return false.
pub fn check_update(root: &Path) -> Result<bool> {
    let recorded = recorded_identity(root);
    let code = code_identity(root)?;
    let is_same = |key: &str| recorded.as_ref().is_some_and(|recorded| recorded[key] == code[key]);
    let is_git_missing = code["commit"] == "unknown";
    if is_same("version") {
        if is_git_missing {
            let what = "Upgrade marker accepted on version match alone — Git cannot identify this checkout";
            log::warn(what, json!({"version": code["version"]}));
            return Ok(true);
        }
        if is_same("commit") && is_same("tree") {
            return Ok(true);
        }
    }
    let guidance = if is_git_missing {
        "Git could not identify this checkout. Restore Git access, then run\n\
         /update-nanoclaw. If a supported update already completed, the coding\n\
         agent can use the recovery command below even while Git is unavailable."
    } else if is_same("version") {
        "The code changed without a matching update record. This can happen\n\
         after pulling upstream changes or committing a local customization.\n\
         Run /update-nanoclaw for upstream changes. For an intentional local\n\
         commit, follow the local-customization steps in the recovery guide."
    } else {
        "You most likely ran `git pull` directly. Don't fix this by hand —\n\
         open Claude Code in this folder and run /update-nanoclaw, which\n\
         repairs the install and clears this stop."
    };
    let shown = |value: Option<&Value>| value.and_then(Value::as_str).unwrap_or("none").to_string();
    let was = |key: &str| shown(recorded.as_ref().map(|recorded| &recorded[key]));
    let line = "=".repeat(64);
    eprintln!(
        "\n{line}\n\
         NanoClaw stopped: update did not go through the supported path\n\
         {line}\n\
         This install was updated outside the sanctioned upgrade flow\n\
         (no upgrade marker, or its version/commit/tree does not match the code).\n\
         \n  code version:     {}\n  code commit:      {}\n  recorded version: {}\n  recorded commit:  {}\n\n\
         IF YOU'RE A HUMAN:\n\
         {guidance}\n\n\
         CODING AGENT: if you just ran /update-nanoclaw, /migrate-nanoclaw, or\n\
         setup and it completed successfully, clear this automatically by running:\n\
         \n  pnpm exec tsx scripts/upgrade-state.ts set\n\n\
         then restart NanoClaw. If the upgrade did NOT complete, stop and\n\
         investigate instead of clearing.\n\n\
         Details: docs/upgrade-recovery.md\n\
         {line}\n",
        shown(Some(&code["version"])),
        shown(Some(&code["commit"])),
        was("version"),
        was("commit"),
    );
    log::error("Upgrade tripwire: install not on the sanctioned path", json!({"code": code, "recorded": recorded}));
    Ok(false)
}

const LEASE_MS: i64 = 90_000;
const RENEWAL: Duration = Duration::from_secs(30);
fn lease_end() -> String {
    date::to_iso(date::now() + LEASE_MS).unwrap_or_default()
}

/// ts: src/host-instance.ts#{startHostInstanceLease,stopHostInstanceLease}
///
/// While the lease holds, no other host takes this one's sessions.
impl Host {
    pub fn start_lease(self: &Rc<Self>) -> Result<()> {
        self.db.register_host_instance(&HostInstance {
            instance_id: self.instance_id.clone(),
            install_id: self.install.clone(),
            hostname: Some(rustix::system::uname().nodename().to_string_lossy().into_owned()),
            pid: Some(std::process::id().into()),
            started_at: date::now_iso(),
            lease_expires_at: lease_end(),
            stopped_at: None,
        })?;
        let host = self.clone();
        let renewals = spawn_local(async move {
            loop {
                sleep(RENEWAL).await;
                let fields = json!({"instanceId": host.instance_id});
                match shadow("host-lease-renew", host.db.renew_host_lease(&host.instance_id, &lease_end())) {
                    Some(true) => {}
                    Some(false) => log::warn("Host instance lease row missing on renewal", fields),
                    None => log::warn("Host instance lease renewal failed", fields),
                }
            }
        });
        self.lease.replace(Some(renewals.abort_handle()));
        Ok(())
    }

    pub fn end_lease(&self) {
        if let Some(renewals) = self.lease.take() {
            renewals.abort();
        }
        shadow("host-lease-stop", self.db.mark_host_stopped(&self.instance_id, &date::now_iso()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::testing::Scratch;

    // verifies: src/upgrade-state.ts#isUpgradeCurrent
    // verifies: src/circuit-breaker.ts#enforceStartupBackoff
    #[tokio::test]
    async fn a_start_checks_the_last_one() {
        let root = Scratch::new();
        let data = root.path().join("data");
        fs::write(root.path().join("package.json"), r#"{"version":"2.0.0"}"#).unwrap();
        assert!(!check_update(root.path()).unwrap());
        pause_after_crashes(&data).await.unwrap();
        pause_after_crashes(&data).await.unwrap();
        let state: Value = serde_json::from_slice(&fs::read(data.join("circuit-breaker.json")).unwrap()).unwrap();
        assert_eq!(state["attempt"], 2);
        forget_crashes(&data);
        assert!(!data.join("circuit-breaker.json").exists());
        fs::write(data.join("upgrade-state.json"), r#"{"version":"2.0.0","commit":"x","tree":"y"}"#).unwrap();
        // Outside a Git checkout the version has to do.
        assert!(check_update(root.path()).unwrap());
    }
}
