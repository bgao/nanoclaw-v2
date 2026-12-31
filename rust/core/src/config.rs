//! Settings from the process environment and `.env`, read once from the folder the program starts in.
use crate::env::read_env_file;
use crate::install_slug;
use crate::timezone::normalize_stored_timezone;
use anyhow::{Result, bail};
use jsrt::{json, number};
use std::collections::HashMap;
use std::net::IpAddr;
use std::path::{Path, PathBuf};

const KEYS: &[&str] = &[
    "TZ",
    "DEFAULT_AGENT_PROVIDER",
    "NANOCLAW_DEFAULT_MODEL",
    "NANOCLAW_FAST_MODE",
    "CONTAINER_CPU_LIMIT",
    "CONTAINER_MEMORY_LIMIT",
    "CONTAINER_PIDS_LIMIT",
    "NANOCLAW_EGRESS_LOCKDOWN",
    "NANOCLAW_EGRESS_NETWORK",
    "NANOCLAW_AGENT_RUNNER",
    "WEBHOOK_PORT",
    "WEBHOOK_HOST",
    "NANOCLAW_ABSOLUTE_CEILING_MS",
    "NANOCLAW_CLAIM_STUCK_MS",
];

/// The checkout this process serves, and its settings.
pub struct Config {
    root: PathBuf,
    file: HashMap<String, String>,
}

impl Config {
    pub fn load() -> Result<Self> {
        Ok(Self::at(&std::env::current_dir()?))
    }

    pub fn at(root: &Path) -> Self {
        Self { root: root.to_path_buf(), file: read_env_file(KEYS, root) }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The environment wins over `.env`; an empty value counts as unset.
    fn setting(&self, key: &str) -> Option<String> {
        std::env::var(key).ok().filter(|v| !v.is_empty()).or_else(|| self.file.get(key).cloned())
    }

    /// `HOME`, or without it the home folder of the account.
    pub fn home() -> PathBuf {
        let named = std::env::var_os("HOME").map(PathBuf::from);
        let is_set = |home: &PathBuf| !home.as_os_str().is_empty();
        named.filter(is_set).or_else(|| std::env::home_dir().filter(is_set)).unwrap_or_else(|| "/".into())
    }

    /// ts: src/config.ts#DEFAULT_AGENT_PROVIDER
    ///
    /// Instance-wide default agent provider for newly created groups. Applied only at
    /// group-creation time (stamped onto the config row), never in provider resolution,
    /// so existing groups are never retroactively flipped.
    pub fn default_agent_provider(&self) -> String {
        self.setting("DEFAULT_AGENT_PROVIDER").unwrap_or_else(|| "claude".into()).to_lowercase()
    }

    /// ts: src/config.ts#DEFAULT_MODEL
    ///
    /// Instance-wide default model for agent containers, applied when the group has no model of
    /// its own. Read at spawn rather than stamped at creation, so changing it takes effect on the
    /// next container start for every group that has not set one.
    pub fn default_model(&self) -> String {
        self.setting("NANOCLAW_DEFAULT_MODEL").unwrap_or_default()
    }

    /// ts: src/config.ts#FAST_MODE
    ///
    /// Fast serving tier for every agent container: faster output at a higher per-token price.
    /// Turned on only by '1' or 'true', so a typo cannot silently start charging the faster rate.
    pub fn fast_mode(&self) -> bool {
        matches!(self.setting("NANOCLAW_FAST_MODE").unwrap_or_default().to_lowercase().as_str(), "1" | "true")
    }

    /// ts: src/config.ts#MOUNT_ALLOWLIST_PATH
    ///
    /// Stored OUTSIDE the project root, never mounted into containers.
    pub fn mount_allowlist_path(&self) -> PathBuf {
        Self::home().join(".config/nanoclaw/mount-allowlist.json")
    }
    /// ts: src/config.ts#SENDER_ALLOWLIST_PATH
    pub fn sender_allowlist_path(&self) -> PathBuf {
        Self::home().join(".config/nanoclaw/sender-allowlist.json")
    }
    /// ts: src/config.ts#STORE_DIR
    pub fn store_dir(&self) -> PathBuf {
        self.root.join("store")
    }
    /// ts: src/config.ts#GROUPS_DIR
    pub fn groups_dir(&self) -> PathBuf {
        self.root.join("groups")
    }
    /// ts: src/config.ts#DATA_DIR
    pub fn data_dir(&self) -> PathBuf {
        self.root.join("data")
    }
    /// ts: src/config.ts#CENTRAL_DB_PATH
    pub fn central_db_path(&self) -> PathBuf {
        self.data_dir().join("v2.db")
    }

    /// ts: src/config.ts#TEMPLATES_DIR
    ///
    /// Local agent-template library. Override to another LOCAL path via NANOCLAW_TEMPLATES_DIR.
    pub fn templates_dir(&self) -> PathBuf {
        let set = std::env::var_os("NANOCLAW_TEMPLATES_DIR").filter(|dir| !dir.is_empty());
        crate::group_folder::lexical(&self.root.join(set.unwrap_or_else(|| "templates".into())))
    }

    /// ts: src/config.ts#CONTAINER_IMAGE_BASE
    ///
    /// Per-checkout image tag so two installs on the same host don't share
    /// `nanoclaw-agent:latest` and clobber each other on rebuild.
    pub fn container_image_base(&self) -> Result<String> {
        match std::env::var("CONTAINER_IMAGE_BASE").ok().filter(|v| !v.is_empty()) {
            Some(base) => Ok(base),
            None => install_slug::container_image_base(&self.root),
        }
    }
    /// ts: src/config.ts#CONTAINER_IMAGE
    pub fn container_image(&self) -> Result<String> {
        match std::env::var("CONTAINER_IMAGE").ok().filter(|v| !v.is_empty()) {
            Some(image) => Ok(image),
            None => install_slug::default_container_image(&self.root),
        }
    }
    /// ts: src/config.ts#INSTALL_SLUG
    ///
    /// Stamped onto every runtime object via the `nanoclaw-install` label so adoption and
    /// reaping only ever see this install's sessions, not a peer's.
    pub fn install_slug(&self) -> Result<String> {
        install_slug::install_slug(&self.root)
    }
    /// ts: src/config.ts#CONTAINER_INSTALL_LABEL
    pub fn container_install_label(&self) -> Result<String> {
        Ok(format!("nanoclaw-install={}", self.install_slug()?))
    }

    /// Run the Rust agent runner in containers, from `container/agent-runner/bin/agent-runner`,
    /// and not the TypeScript one.
    pub fn uses_rust_runner(&self) -> bool {
        self.setting("NANOCLAW_AGENT_RUNNER").as_deref() == Some("rust")
    }

    /// ts: src/config.ts#CONTAINER_CPU_LIMIT
    ///
    /// Empty means no flag, so existing workloads are not limited unless the operator opts in.
    pub fn container_cpu_limit(&self) -> String {
        self.setting("CONTAINER_CPU_LIMIT").unwrap_or_default()
    }
    /// ts: src/config.ts#CONTAINER_MEMORY_LIMIT
    pub fn container_memory_limit(&self) -> String {
        self.setting("CONTAINER_MEMORY_LIMIT").unwrap_or_default()
    }
    /// ts: src/config.ts#CONTAINER_PIDS_LIMIT
    ///
    /// Fork-bomb backstop. cgroups v2 counts THREADS, not processes, and Chromium is
    /// thread-hungry: too low a cap kills the container mid-turn or blocks it from spawning
    /// subprocesses, and neither is reported as a PID limit. Unlike the others, an empty value
    /// in the environment is a choice: no cap.
    pub fn container_pids_limit(&self) -> String {
        let set = std::env::var("CONTAINER_PIDS_LIMIT").ok();
        set.or_else(|| self.file.get("CONTAINER_PIDS_LIMIT").cloned()).unwrap_or_else(|| "2048".into())
    }

    /// ts: src/config.ts#EGRESS_LOCKDOWN
    ///
    /// Force all agent traffic through the selected gateway on a no-internet Docker network.
    pub fn egress_lockdown(&self) -> bool {
        self.setting("NANOCLAW_EGRESS_LOCKDOWN").as_deref() == Some("true")
    }
    /// ts: src/config.ts#EGRESS_NETWORK
    pub fn egress_network(&self) -> String {
        self.setting("NANOCLAW_EGRESS_NETWORK").unwrap_or_else(|| "nanoclaw-egress".into())
    }

    /// ts: src/config.ts#ABSOLUTE_CEILING_MS_RAW
    pub fn absolute_ceiling_ms_raw(&self) -> String {
        self.setting("NANOCLAW_ABSOLUTE_CEILING_MS").unwrap_or_default()
    }
    /// ts: src/config.ts#CLAIM_STUCK_MS_RAW
    pub fn claim_stuck_ms_raw(&self) -> String {
        self.setting("NANOCLAW_CLAIM_STUCK_MS").unwrap_or_default()
    }

    /// ts: src/config.ts#getWebhookPort
    pub fn webhook_port(&self) -> Result<u16> {
        let raw = self.setting("WEBHOOK_PORT").unwrap_or_else(|| "3000".into());
        let plain = raw.bytes().all(|b| b.is_ascii_digit()) && !raw.starts_with('0');
        let port = number::parse(&raw);
        if raw.is_empty() || !plain || port > 65_535.0 {
            let shown = jsrt::json::stringify(&json!(raw));
            bail!("Invalid WEBHOOK_PORT {shown}: expected an integer from 1 to 65535");
        }
        Ok(port as u16)
    }

    /// ts: src/config.ts#getWebhookHost
    pub fn webhook_host(&self) -> Result<String> {
        let host = self.setting("WEBHOOK_HOST").unwrap_or_else(|| "127.0.0.1".into());
        if host.parse::<IpAddr>().is_err() {
            let shown = jsrt::json::stringify(&json!(host));
            bail!("Invalid WEBHOOK_HOST {shown}: expected an IP address such as 127.0.0.1 or 0.0.0.0");
        }
        Ok(host)
    }

    /// ts: src/config.ts#TIMEZONE
    pub fn timezone(&self) -> String {
        let set = std::env::var("TZ").ok().and_then(|tz| normalize_stored_timezone(&tz));
        set.or_else(|| self.file.get("TZ").and_then(|tz| normalize_stored_timezone(tz)))
            .or_else(|| system_timezone().and_then(|tz| normalize_stored_timezone(&tz)))
            .unwrap_or_else(|| "UTC".into())
    }
}

/// The machine's zone, from the link or name in /etc.
pub fn system_timezone() -> Option<String> {
    let link = std::fs::read_link("/etc/localtime").ok();
    let from_link = link.and_then(|path| path.to_str()?.split_once("zoneinfo/").map(|(_, name)| name.to_string()));
    from_link.or_else(|| std::fs::read_to_string("/etc/timezone").ok().map(|name| name.trim().to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_env_file(content: &str) -> Config {
        let dir = std::env::temp_dir().join(format!("nanoclaw-config-{}-{}", std::process::id(), content.len()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(".env"), content).unwrap();
        let config = Config::at(&dir);
        std::fs::remove_dir_all(&dir).unwrap();
        config
    }

    // verifies: src/config.ts#{getWebhookPort,getWebhookHost}
    #[test]
    fn webhook_settings_are_checked() {
        assert_eq!(with_env_file("").webhook_port().unwrap(), 3000);
        assert_eq!(with_env_file("WEBHOOK_PORT=8080").webhook_port().unwrap(), 8080);
        for bad in ["0", "08", "65536", "3e3", "80a"] {
            let error = with_env_file(&format!("WEBHOOK_PORT={bad}")).webhook_port().unwrap_err();
            assert_eq!(
                error.to_string(),
                format!("Invalid WEBHOOK_PORT \"{bad}\": expected an integer from 1 to 65535")
            );
        }
        assert_eq!(with_env_file("WEBHOOK_HOST=::1").webhook_host().unwrap(), "::1");
        assert!(with_env_file("WEBHOOK_HOST=localhost").webhook_host().is_err());
        assert!(with_env_file("WEBHOOK_HOST=fe80::1%eth0").webhook_host().is_err());
    }
}
