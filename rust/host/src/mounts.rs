//! Which folders of this machine an agent may see. The list is outside the project, where no agent
//! can change it.
use crate::host::Host;
use crate::session_spec::MountClass;
use anyhow::{Result, bail};
use jsrt::{Value, json};
use nanoclaw_core::group_folder::lexical;
use nanoclaw_core::log;
use serde::Deserialize;
use std::path::{Path, PathBuf};

/// A folder that a group's config asks for.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct WantedMount {
    pub host_path: String,
    pub container_path: String,
    pub readonly: Option<bool>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AllowedMount {
    pub host_path: PathBuf,
    /// Under `/workspace/extra/`.
    pub container_path: String,
    pub read_only: bool,
}

#[derive(Debug)]
struct Root {
    path: String,
    allows_writing: bool,
}

/// ts: src/modules/mount-security/index.ts#MountAllowlist
#[derive(Debug)]
struct Allowlist {
    roots: Vec<Root>,
    blocked: Vec<String>,
}

const BLOCKED: &[&str] = &[
    ".ssh",
    ".gnupg",
    ".gpg",
    ".aws",
    ".azure",
    ".gcloud",
    ".kube",
    ".docker",
    ".config/nanoclaw",
    ".local/bin",
    ".onecli",
    "credentials",
    ".env",
    ".netrc",
    ".npmrc",
    ".pypirc",
    "id_rsa",
    "id_ed25519",
    "private_key",
    ".secret",
];

impl Allowlist {
    fn parse(raw: &Value, path: &str) -> Result<Self> {
        let Some(roots) = raw["allowedRoots"].as_array() else { bail!("allowedRoots must be an array") };
        let Some(blocked) = raw["blockedPatterns"].as_array() else { bail!("blockedPatterns must be an array") };
        if raw.get("nonMainReadOnly").is_some() {
            log::warn(
                "Mount allowlist has unsupported top-level \"nonMainReadOnly\" key — ignoring (read-only is per-root)",
                json!({"path": path}),
            );
        }
        let root = |raw: &Value| {
            let path = raw["path"].as_str().unwrap_or_default().to_string();
            let read_only = raw["readOnly"].as_bool();
            let writable = raw["allowReadWrite"].as_bool();
            if let Some(read_only) = read_only.filter(|_| writable.is_none()) {
                let fields = json!({"root": path, "readOnly": read_only});
                log::warn("Mount allowlist root uses \"readOnly\" — translating to allowReadWrite", fields);
            }
            Root { path, allows_writing: writable.or(read_only.map(|read_only| !read_only)).unwrap_or(false) }
        };
        let own = blocked.iter().filter_map(Value::as_str).map(String::from);
        let blocked = BLOCKED.iter().map(ToString::to_string).chain(own).collect();
        Ok(Self { roots: roots.iter().map(root).collect(), blocked })
    }

    /// ts: src/modules/mount-security/index.ts#validateMount
    ///
    /// The mount that `wanted` gets, or why it gets none.
    fn check(&self, wanted: &WantedMount) -> Result<AllowedMount> {
        let base_name = || Path::new(&wanted.host_path).file_name().unwrap_or_default().to_string_lossy().into_owned();
        let name = Some(wanted.container_path.clone()).filter(|name| !name.is_empty()).unwrap_or_else(base_name);
        if name.contains("..") || name.starts_with('/') || name.contains(':') || name.trim().is_empty() {
            bail!("Invalid container path: \"{name}\" - must be relative, non-empty, and not contain \"..\"");
        }
        let expanded = expand(&wanted.host_path);
        let Ok(path) = expanded.canonicalize() else {
            bail!("Host path does not exist: \"{}\" (expanded: \"{}\")", wanted.host_path, expanded.display());
        };
        let shown = path.to_string_lossy();
        if let Some(pattern) = self.blocked.iter().find(|pattern| shown.contains(pattern.as_str())) {
            bail!("Path matches blocked pattern \"{pattern}\": \"{shown}\"");
        }
        let has = |root: &&Root| expand(&root.path).canonicalize().is_ok_and(|root| path.starts_with(root));
        let Some(root) = self.roots.iter().find(has) else {
            let roots: Vec<_> = self.roots.iter().map(|root| expand(&root.path).display().to_string()).collect();
            bail!("Path \"{shown}\" is not under any allowed root. Allowed roots: {}", roots.join(", "));
        };
        let wants_writing = wanted.readonly == Some(false);
        if wants_writing && !root.allows_writing {
            let fields = json!({"mount": wanted.host_path, "root": root.path});
            log::info("Mount forced to read-only - root does not allow read-write", fields);
        }
        Ok(AllowedMount {
            read_only: !(wants_writing && root.allows_writing),
            container_path: format!("/workspace/extra/{name}"),
            host_path: path,
        })
    }
}

/// With `~` as the home folder, and without `.` and `..`.
fn expand(path: &str) -> PathBuf {
    let home = || PathBuf::from(std::env::var_os("HOME").unwrap_or_else(|| "/".into()));
    if path == "~" {
        return home();
    }
    match path.strip_prefix("~/") {
        Some(rest) => lexical(&home().join(rest)),
        None => lexical(&std::env::current_dir().unwrap_or_default().join(path)),
    }
}

impl Host {
    /// ts: src/modules/mount-security/index.ts#loadMountAllowlist
    fn mount_allowlist(&self) -> Option<Allowlist> {
        let path = self.config.mount_allowlist_path();
        let shown = path.to_string_lossy();
        let Ok(content) = std::fs::read(&path) else {
            log::warn(
                "Mount allowlist not found - additional mounts will be BLOCKED. Create the file to enable additional \
                 mounts.",
                json!({"path": shown}),
            );
            return None;
        };
        let parsed =
            serde_json::from_slice(&content).map_err(Into::into).and_then(|raw| Allowlist::parse(&raw, &shown));
        let failed = |error: &anyhow::Error| {
            let fields = json!({"path": shown, "error": error.to_string()});
            log::error("Failed to load mount allowlist - additional mounts will be BLOCKED", fields);
        };
        parsed.inspect_err(failed).ok()
    }

    /// ts: src/modules/mount-security/index.ts#validateAdditionalMounts
    ///
    /// Those of the wanted mounts that the list allows.
    pub fn allowed_mounts(&self, wanted: &[WantedMount], group_name: &str) -> Vec<AllowedMount> {
        if wanted.is_empty() {
            return vec![];
        }
        let list = self.mount_allowlist();
        let check = |wanted: &WantedMount| match &list {
            Some(list) => list.check(wanted),
            None => bail!("No mount allowlist configured at {}", self.config.mount_allowlist_path().display()),
        };
        let allowed = |wanted: &WantedMount| {
            check(wanted)
                .inspect_err(|reason| {
                    let fields = json!({"group": group_name, "requestedPath": wanted.host_path,
                        "containerPath": wanted.container_path, "reason": reason.to_string()});
                    log::warn("Additional mount REJECTED", fields);
                })
                .ok()
        };
        wanted.iter().filter_map(allowed).collect()
    }

    /// ts: src/modules/mount-security/index.ts#reservedMountClass
    ///
    /// Whether the folder is one of NanoClaw's own, which can't be mounted again.
    pub fn reserved_mount_class(&self, agent_group_id: &str, host_path: &str) -> Result<Option<MountClass>> {
        let group = self.db.agent_group(agent_group_id)?;
        let expanded = expand(host_path);
        let path = expanded.canonicalize().unwrap_or(expanded);
        Ok(self.docker.policy().required_class(&path, group.as_ref().map(|group| group.folder.as_str())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // verifies: src/modules/mount-security/index.ts#{validateMount,loadMountAllowlist}
    #[test]
    fn only_listed_folders_are_allowed() {
        let root = std::env::temp_dir().canonicalize().unwrap().join(format!("mounts-{}", std::process::id()));
        for folder in ["read/docs", "write/docs", "write/.ssh", "other"] {
            std::fs::create_dir_all(root.join(folder)).unwrap();
        }
        std::os::unix::fs::symlink(root.join("other"), root.join("read/link")).unwrap();
        let list = json!({"blockedPatterns": [], "allowedRoots": [
            {"path": root.join("read").to_string_lossy()},
            {"path": root.join("write").to_string_lossy(), "readOnly": false},
        ]});
        let list = Allowlist::parse(&list, "x").unwrap();
        let check = |path: &str, name: &str| {
            let host_path = root.join(path).to_string_lossy().into_owned();
            list.check(&WantedMount { host_path, container_path: name.into(), readonly: Some(false) })
        };
        assert!(check("read/docs", "").unwrap().read_only);
        let mount = check("write/docs", "mine").unwrap();
        assert_eq!((mount.read_only, mount.container_path.as_str()), (false, "/workspace/extra/mine"));
        for (path, name) in
            [("write/.ssh", ""), ("read/link", ""), ("other", ""), ("read/no", ""), ("read/docs", "../up")]
        {
            assert!(check(path, name).is_err(), "{path} {name}");
        }
        std::fs::remove_dir_all(root).unwrap();
        assert!(Allowlist::parse(&json!({"allowedRoots": []}), "x").is_err());
    }
}
