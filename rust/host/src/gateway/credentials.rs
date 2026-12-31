//! Which of the gateway's secrets are the credential of which model provider.
//!
//! The gateway keeps secrets by id. Setup notes the ids a login made in a small file, and that note
//! decides which ones a new agent group gets. The setup program, still TypeScript, shares the file.
use anyhow::{Context, Result, anyhow, bail};
use jsrt::regex::{self, Regex};
use jsrt::{Map, Value, json};
use nanoclaw_core::log;
use std::collections::HashSet;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;
use tokio::time::{Instant, sleep};

#[derive(Clone, Debug, Default, PartialEq, serde::Serialize)]
pub struct Record {
    pub providers: indexmap::IndexMap<String, Vec<String>>,
    /// Providers whose saved secrets were already looked for by name.
    pub matched: Vec<String>,
}

pub struct Vault {
    file: PathBuf,
}

/// The file is in use by a setup that runs now, or by one that died.
#[derive(Debug)]
pub struct Locked(String);
impl std::fmt::Display for Locked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} is held; retry, or delete it if no NanoClaw setup or host is running", self.0)
    }
}
impl std::error::Error for Locked {}

impl Vault {
    /// ts: src/gateway-providers/onecli-provider-credentials.ts#providerCredentialFile
    pub fn new(data_dir: &Path) -> Self {
        Self { file: data_dir.join("onecli/provider-credentials.json") }
    }

    /// ts: src/gateway-providers/onecli-provider-credentials.ts#readProviderCredentials
    pub fn read(&self) -> Result<Record> {
        let raw = match fs::read_to_string(&self.file) {
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Record::default()),
            raw => raw?,
        };
        let parsed = jsrt::json::parse(&raw)?;
        let ids = |value: &Value| -> Option<Vec<String>> {
            value.as_array()?.iter().map(|id| id.as_str().map(String::from)).collect()
        };
        let providers = |map: &Map<String, Value>| -> Option<_> {
            map.iter().map(|(name, value)| Some((name.clone(), ids(value)?))).collect()
        };
        let providers = parsed["providers"].as_object().and_then(providers);
        providers
            .zip(ids(&parsed["matched"]))
            .map(|(providers, matched)| Record { providers, matched })
            .ok_or_else(|| anyhow!("{} must hold provider names mapped to OneCLI secret ids", self.file.display()))
    }

    /// ts: src/gateway-providers/onecli-provider-credentials.ts#updateProviderCredentials
    pub async fn update(&self, change: impl FnOnce(&mut Record) -> Result<()>, patience: Duration) -> Result<Record> {
        let folder = self.file.parent().context("the vault file has no folder")?;
        DirBuilder::new().recursive(true).mode(0o700).create(folder)?;
        let lock = PathBuf::from(format!("{}.lock", self.file.display()));
        let deadline = Instant::now() + patience;
        let mut held = loop {
            match OpenOptions::new().write(true).create_new(true).mode(0o600).open(&lock) {
                Ok(file) => break file,
                Err(error) if error.kind() != ErrorKind::AlreadyExists => return Err(error.into()),
                Err(_) if Instant::now() > deadline => bail!(Locked(lock.display().to_string())),
                Err(_) => sleep(Duration::from_millis(25)).await,
            }
        };
        let write = || -> Result<Record> {
            write!(held, "{} {}", rustix::system::uname().nodename().to_string_lossy(), std::process::id())?;
            let mut record = self.read()?;
            change(&mut record)?;
            let temporary = format!("{}.{}.tmp", self.file.display(), std::process::id());
            let text = jsrt::json::stringify_pretty(&serde_json::to_value(&record)?, 2);
            let mut file = OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&temporary)?;
            writeln!(file, "{text}")?;
            fs::rename(temporary, &self.file)?;
            Ok(record)
        };
        let written = write();
        let _ = fs::remove_file(&lock);
        written
    }

    /// The record, after taking in what logins older than the record itself left in the gateway.
    pub async fn for_provider(&self, provider: &str, secrets: &[Value], agent_group_id: &str) -> Result<Record> {
        let mut record = self.read()?;
        if record.matched.iter().any(|name| name == provider) || !has_saved_names(provider) {
            return Ok(record);
        }
        let adopt = |record: &mut Record| adopt_saved(record, provider, secrets);
        match self.update(adopt, Duration::from_secs(1)).await {
            Err(error) if error.is::<Locked>() => {
                log::warn(
                    "OneCLI could not record the matched model credential; using it for this spawn only",
                    json!({
                        "agentGroupId": agent_group_id,
                        "provider": provider,
                        "lock": format!("{}.lock", self.file.display()),
                    }),
                );
                record = self.read()?;
                adopt_saved(&mut record, provider, secrets)?;
                Ok(record)
            }
            updated => updated,
        }
    }
}

const PROVIDERS: [&str; 4] = ["claude", "codex", "opencode", "cursor"];

/// ts: src/gateway-providers/onecli-provider-credentials.ts#hasSavedProviderNames
pub fn has_saved_names(provider: &str) -> bool {
    PROVIDERS.contains(&provider)
}

/// ts: src/gateway-providers/onecli-provider-credentials.ts#isSavedProviderCredential
///
/// Whether a login of this provider saves its secret under this secret's name.
pub fn is_saved(provider: &str, secret: &Value) -> bool {
    static CODEX: LazyLock<Regex> = LazyLock::new(|| regex::literal("^(codex|openai)$", "i"));
    let Some(name) = secret["name"].as_str() else { return false };
    match provider {
        "claude" => name == "Anthropic",
        "codex" => regex::test(&CODEX, name),
        "opencode" => name.starts_with("OpenCode "),
        "cursor" => name == "Cursor" || name == "Cursor models",
        _ => false,
    }
}

/// ts: src/gateway-providers/onecli-provider-credentials.ts#unrecordedModelKeys
///
/// Keys (id and name) that look like this provider's but that no login of ours made.
pub fn unrecorded_model_keys(record: &Record, provider: &str, secrets: &[Value]) -> Vec<(String, String)> {
    let recorded: HashSet<&str> = record.providers.values().flatten().map(|id| &**id).collect();
    let is_key = |secret: &Value| match provider {
        "claude" => secret["type"] == "anthropic",
        "codex" => {
            let host = secret["hostPattern"].as_str().unwrap_or_default().to_lowercase();
            secret["type"] == "openai" || host == "api.openai.com" || host == "chatgpt.com"
        }
        _ => false,
    };
    let of_another = |secret: &Value| PROVIDERS.iter().any(|other| *other != provider && is_saved(other, secret));
    let mut found = Vec::new();
    for secret in secrets {
        if let Some(id) = secret["id"].as_str().filter(|id| !recorded.contains(id))
            && is_key(secret)
            && !of_another(secret)
        {
            found.push((id.into(), secret["name"].as_str().unwrap_or_default().into()));
        }
    }
    found
}

/// ts: src/gateway-providers/onecli-provider-credentials.ts#savedProviderCredentials
///
/// The ids of this provider's saved secrets, or the secrets that share a name and so leave it open which is meant.
pub fn saved(provider: &str, secrets: &[Value]) -> Result<Vec<String>, Vec<String>> {
    let mut by_name: indexmap::IndexMap<String, Vec<(&str, &str)>> = Default::default();
    for secret in secrets.iter().filter(|secret| is_saved(provider, secret)) {
        if let (Some(id), Some(name)) = (secret["id"].as_str(), secret["name"].as_str()) {
            by_name.entry(name.to_lowercase()).or_default().push((name, id));
        }
    }
    let shared = by_name.values().filter(|group| group.len() > 1).flatten();
    let duplicates: Vec<String> = shared.map(|(name, id)| format!("{name} {id}")).collect();
    if duplicates.is_empty() {
        Ok(by_name.values().flatten().map(|(_, id)| id.to_string()).collect())
    } else {
        Err(duplicates)
    }
}

/// ts: src/gateway-providers/onecli-provider-credentials.ts#adoptSavedProviderCredentials
pub fn adopt_saved(record: &mut Record, provider: &str, secrets: &[Value]) -> Result<()> {
    if record.matched.iter().any(|name| name == provider) || !has_saved_names(provider) {
        return Ok(());
    }
    if record.providers.get(provider).is_none_or(Vec::is_empty) {
        let ids = saved(provider, secrets).map_err(|duplicates| {
            anyhow!(
                "several OneCLI secrets share a name the {provider} login saves ({}) and none is recorded: \
                 run that login again to record the one to use, or delete the extra secrets",
                duplicates.join(", ")
            )
        })?;
        record.providers.insert(provider.into(), ids);
    }
    record.matched.push(provider.into());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // verifies: src/gateway-providers/onecli-provider-credentials.ts#adoptSavedProviderCredentials
    #[test]
    fn saved_secrets_are_adopted_once() {
        let secret = |id: &str| json!({"id": id, "name": "Anthropic"});
        let mut record = Record::default();
        adopt_saved(&mut record, "unknown", &[secret("a")]).unwrap();
        assert!(record.matched.is_empty() && record.providers.is_empty(), "it saves no names");
        let error = adopt_saved(&mut record, "claude", &[secret("a"), secret("b")]).unwrap_err().to_string();
        assert!(error.contains("(Anthropic a, Anthropic b)"), "{error}");
        assert!(record.matched.is_empty() && record.providers.is_empty());

        for id in ["a", "later"] {
            adopt_saved(&mut record, "claude", &[secret(id)]).unwrap();
            assert_eq!(record.providers["claude"], ["a"]);
            assert_eq!(record.matched, ["claude"]);
        }
        // What a login recorded wins.
        let mut record = Record::default();
        record.providers.insert("claude".into(), vec!["own".into()]);
        adopt_saved(&mut record, "claude", &[secret("a")]).unwrap();
        assert_eq!(
            (&record.providers["claude"], &record.matched),
            (&vec!["own".to_string()], &vec!["claude".to_string()])
        );
    }
}
