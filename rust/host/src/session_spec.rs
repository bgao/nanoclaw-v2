//! What one session's container is made of, and the rules any such container must meet.
//!
//! The rules are checked on the finished description, not where its parts are put together, so
//! that no part can be added in a way that skips them.
use anyhow::Result;
use indexmap::IndexMap;
use jsrt::regex::{self, Regex};
use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

pub const INSTALL_LABEL: &str = "nanoclaw-install";
pub const GROUP_LABEL: &str = "nanoclaw-group";
pub const SESSION_LABEL: &str = "nanoclaw-session";
pub const ROLE_LABEL: &str = "nanoclaw-role";
pub const GROUP_FOLDER_LABEL: &str = "nanoclaw-group-folder";

pub type Env = IndexMap<String, String>;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SessionKey {
    pub install: String,
    pub agent_group_id: String,
    pub session_id: String,
}

/// Why a mount is there, which decides where it may point.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MountClass {
    /// The group's own folder and its sessions.
    GroupState,
    /// Code of this install, and plugins it stamped. Read only.
    InstallSurface,
    IdentityMaterial,
    GatewayTrust,
    /// Anything else, already checked against the list of folders the owner allows.
    AllowlistedExtra,
}

impl MountClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::GroupState => "group-state",
            Self::InstallSurface => "install-surface",
            Self::IdentityMaterial => "identity-material",
            Self::GatewayTrust => "gateway-trust",
            Self::AllowlistedExtra => "allowlisted-extra",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Mount {
    pub class: MountClass,
    pub host_path: PathBuf,
    pub container_path: String,
    pub read_only: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Resources {
    pub memory_mb: Option<u64>,
    pub cpus: Option<String>,
    pub pids_limit: Option<u64>,
    pub shm_size_mb: Option<u64>,
}

/// How the agent reaches the credential gateway.
#[derive(Clone, Debug, PartialEq)]
pub struct GatewayAddress {
    /// The host name agents use for it.
    pub endpoint: String,
    /// The container it runs in.
    pub container: String,
}

#[derive(Clone, Debug)]
pub struct SessionSpec {
    pub key: SessionKey,
    pub group_folder: String,
    /// The name people see in logs. Docker's own name for the container is made from the key.
    pub label_name: String,
    pub image: String,
    pub env: Env,
    /// From the provider and the gateway. Their placeholder values may have names like `..._KEY`.
    pub contributed_env: Env,
    pub command: Vec<String>,
    pub mounts: Vec<Mount>,
    pub gateway: GatewayAddress,
    pub resources: Resources,
    pub run_as: Option<(u32, u32)>,
}

impl SessionSpec {
    /// ts: src/drivers/types.ts#labelsForKey
    pub fn labels(&self) -> Vec<(&'static str, &str)> {
        vec![
            (INSTALL_LABEL, &self.key.install),
            (GROUP_LABEL, &self.key.agent_group_id),
            (SESSION_LABEL, &self.key.session_id),
            (ROLE_LABEL, "agent"),
            ("nanoclaw-container-name", &self.label_name),
            (GROUP_FOLDER_LABEL, &self.group_folder),
        ]
    }
}

/// ts: src/drivers/types.ts#{specInvalid,deniedByPolicy,asFailureError}
///
/// Why a container could not be made.
#[derive(Clone, Debug, PartialEq)]
pub enum SessionError {
    /// Trying again gives the same answer until someone changes something.
    SpecInvalid(String),
    /// The same, for a mount or a value that is not allowed.
    DeniedByPolicy(String),
    ImageUnavailable,
    RuntimeUnavailable,
    ResourcesExhausted,
    /// The reference is all that leaves the driver; the log has Docker's words.
    Unknown(String),
}

impl SessionError {
    /// What an operator must fix, if waiting will not help.
    pub fn refusal(&self) -> Option<(&'static str, &str)> {
        match self {
            Self::SpecInvalid(detail) => Some(("spec-invalid", detail)),
            Self::DeniedByPolicy(detail) => Some(("denied-by-policy", detail)),
            _ => None,
        }
    }
}

impl std::fmt::Display for SessionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SpecInvalid(detail) => write!(f, "spec-invalid: {detail}"),
            Self::DeniedByPolicy(detail) => write!(f, "denied-by-policy: {detail}"),
            Self::ImageUnavailable => f.write_str("session realization failed: image-unavailable"),
            Self::RuntimeUnavailable => f.write_str("session realization failed: runtime-unavailable"),
            Self::ResourcesExhausted => f.write_str("session realization failed: resources-exhausted"),
            Self::Unknown(reference) => write!(f, "session realization failed: unknown ({reference})"),
        }
    }
}
impl std::error::Error for SessionError {}

/// Where each class of mount may point.
#[derive(Clone, Debug)]
pub struct MountPolicy {
    pub groups_root: PathBuf,
    pub data_root: PathBuf,
    pub surface_roots: Vec<PathBuf>,
    pub materials_root: PathBuf,
    pub gateway_trust_root: PathBuf,
}

impl MountPolicy {
    /// ts: src/drivers/types.ts#{classRequiredByPath,requiredMountClass}
    ///
    /// The one class a mount of this path may have, if the path is not free to be any.
    pub fn required_class(&self, host_path: &Path, group_folder: Option<&str>) -> Option<MountClass> {
        if host_path.starts_with(&self.gateway_trust_root) {
            return Some(MountClass::GatewayTrust);
        }
        if host_path.starts_with(&self.materials_root) {
            return Some(MountClass::IdentityMaterial);
        }
        self.is_surface(host_path, group_folder).then_some(MountClass::InstallSurface)
    }

    fn is_surface(&self, host_path: &Path, group_folder: Option<&str>) -> bool {
        self.surface_roots.iter().any(|root| host_path.starts_with(root))
            || self.plugins_root(group_folder).is_some_and(|root| host_path.starts_with(root))
    }

    /// ts: src/drivers/types.ts#stampedPluginsRoot
    pub(crate) fn plugins_root(&self, group_folder: Option<&str>) -> Option<PathBuf> {
        Some(self.groups_root.join(group_folder.filter(|f| is_legal_label(f))?).join("plugins"))
    }

    fn allows(&self, mount: &Mount, spec: &SessionSpec) -> bool {
        let path = &mount.host_path;
        match mount.class {
            MountClass::AllowlistedExtra => true,
            MountClass::InstallSurface => self.is_surface(path, Some(&spec.group_folder)),
            MountClass::IdentityMaterial => path.starts_with(&self.materials_root),
            MountClass::GatewayTrust => path.starts_with(&self.gateway_trust_root),
            MountClass::GroupState => {
                path.starts_with(self.data_root.join("v2-sessions").join(&spec.key.agent_group_id))
                    || is_legal_label(&spec.group_folder) && path.starts_with(self.groups_root.join(&spec.group_folder))
            }
        }
    }

    /// ts: src/drivers/types.ts#validateSpec
    pub fn check(&self, spec: &SessionSpec) -> Result<(), SessionError> {
        let denied = |detail: String| Err(SessionError::DeniedByPolicy(detail));
        let mut targets = HashSet::new();
        for mount in &spec.mounts {
            let shown = mount.host_path.display();
            if !is_canonical(&mount.host_path) {
                return denied(format!(
                    "mount {shown} must be a canonical absolute path (no '..', '.', '//', or trailing '/')"
                ));
            }
            if !targets.insert(&mount.container_path) {
                let target = &mount.container_path;
                return Err(SessionError::SpecInvalid(format!("duplicate containerPath {target} on agent")));
            }
            let class = mount.class.as_str();
            if let Some(required) = self.required_class(&mount.host_path, Some(&spec.group_folder))
                && required != mount.class
            {
                return denied(format!("mount {shown} must be classed {}, not {class}", required.as_str()));
            }
            match mount.class {
                MountClass::InstallSurface | MountClass::GatewayTrust if !mount.read_only => {
                    return denied(format!("{class} mount {shown} must be ro"));
                }
                MountClass::IdentityMaterial => {
                    return denied(format!("identity-material mount {shown} invalid on role agent"));
                }
                _ if !self.allows(mount, spec) => {
                    return denied(format!("mount {shown} violates class {class} scope {}", spec.key.agent_group_id));
                }
                _ => {}
            }
        }
        if let Some((key, _)) = spec.env.iter().find(|(key, value)| is_secret_shaped(key, value)) {
            return denied(format!("secret-shaped env '{key}' on agent"));
        }
        if let Some((key, _)) = spec.contributed_env.iter().find(|(_, value)| looks_like_credential(value)) {
            return denied(format!("credential value in contributed env '{key}' on agent"));
        }
        Ok(())
    }
}

/// `Path` drops `.`, `//` and a trailing `/` when it is taken apart, so what is put together again shows if there were any.
fn is_canonical(path: &Path) -> bool {
    let plain = path.components().all(|part| matches!(part, Component::RootDir | Component::Normal(_)));
    path.is_absolute() && plain && path.components().collect::<PathBuf>().as_os_str() == path.as_os_str()
}

/// ts: src/drivers/types.ts#labelValueLegal
pub fn is_legal_label(value: &str) -> bool {
    static LABEL: LazyLock<Regex> =
        LazyLock::new(|| regex::literal(r"^(([A-Za-z0-9][-A-Za-z0-9_.]*)?[A-Za-z0-9])?$", ""));
    value.len() <= 63 && regex::test(&LABEL, value)
}

/// ts: src/drivers/types.ts#isSecretShaped
pub fn is_secret_shaped(key: &str, value: &str) -> bool {
    static PATH: LazyLock<Regex> = LazyLock::new(|| regex::literal(r"^\/[^\s]*$", ""));
    static NAME: LazyLock<Regex> = LazyLock::new(|| regex::literal(r"(_KEY|_TOKEN|_SECRET|PASSWORD)$", "i"));
    !regex::test(&PATH, value) && (regex::test(&NAME, key) || looks_like_credential(value))
}

/// ts: src/drivers/types.ts#looksLikeCredential
pub fn looks_like_credential(value: &str) -> bool {
    static SHAPES: LazyLock<Vec<Regex>> = LazyLock::new(|| {
        let shapes = [
            r"^sk-[A-Za-z0-9_-]{20,}$",
            r"^(ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{20,}$",
            r"^github_pat_[A-Za-z0-9_]{20,}$",
            r"^xox[baprs]-[A-Za-z0-9-]{10,}$",
            r"^AKIA[0-9A-Z]{16}$",
            r"^eyJ[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+$",
            r"-----BEGIN [A-Z ]*PRIVATE KEY-----",
        ];
        shapes.iter().map(|shape| regex::literal(shape, "")).collect()
    });
    SHAPES.iter().any(|shape| regex::test(shape, value))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy() -> MountPolicy {
        MountPolicy {
            groups_root: "/n/groups".into(),
            data_root: "/n/data".into(),
            surface_roots: vec!["/n/container/skills".into()],
            materials_root: "/n/data/session-materials".into(),
            gateway_trust_root: "/n/data/gateway-trust".into(),
        }
    }

    fn check(class: MountClass, host_path: &str, read_only: bool) -> String {
        let mount = Mount { class, host_path: host_path.into(), container_path: "/x".into(), read_only };
        let spec = SessionSpec {
            key: SessionKey { install: "i".into(), agent_group_id: "ag".into(), session_id: "s".into() },
            group_folder: "main".into(),
            label_name: "n".into(),
            image: "img".into(),
            env: Env::new(),
            contributed_env: Env::new(),
            command: vec![],
            mounts: vec![mount],
            gateway: GatewayAddress { endpoint: "gw".into(), container: "gw".into() },
            resources: Resources::default(),
            run_as: None,
        };
        policy().check(&spec).map_or_else(|error| error.to_string(), |()| "ok".into())
    }

    // verifies: src/drivers/types.ts#{validateSpec,classRequiredByPath,requiredMountClass,stampedPluginsRoot,specInvalid,deniedByPolicy}
    #[test]
    fn a_mount_stays_where_its_class_belongs() {
        use MountClass::*;
        for (class, path, read_only) in [
            (GroupState, "/n/groups/main", false),
            (GroupState, "/n/data/v2-sessions/ag/s", false),
            (InstallSurface, "/n/container/skills", true),
            (InstallSurface, "/n/groups/main/plugins", true),
            (AllowlistedExtra, "/srv/photos", false),
        ] {
            assert_eq!(check(class, path, read_only), "ok", "{path}");
        }
        for (class, path, read_only, why) in [
            (GroupState, "/n/groups/mainly", false, "violates class group-state"),
            (GroupState, "/n/data/v2-sessions/other/s", false, "violates class group-state"),
            (GroupState, "/n/groups/main/plugins/p", false, "must be classed install-surface, not group-state"),
            (AllowlistedExtra, "/n/container/skills/a", true, "must be classed install-surface"),
            (AllowlistedExtra, "/n/data/gateway-trust/ca", true, "must be classed gateway-trust"),
            (InstallSurface, "/n/container/skills", false, "must be ro"),
            (AllowlistedExtra, "/srv/../etc", true, "canonical"),
            (AllowlistedExtra, "/srv//a", true, "canonical"),
            (AllowlistedExtra, "/srv/", true, "canonical"),
            (AllowlistedExtra, "srv", true, "canonical"),
        ] {
            let got = check(class, path, read_only);
            assert!(got.starts_with("denied-by-policy: ") && got.contains(why), "{path}: {got}");
        }
    }
}
