//! What goes into a session's container.
use crate::container_config::{CONTAINER_PLUGINS_DIR, ContainerConfig};
use crate::db::agent_groups::AgentGroup;
use crate::db::sessions::Session;
use crate::gateway::{AGENT_SKILLS, Contribution};
use crate::group_files::link_skills;
use crate::host::Host;
use crate::mounts::WantedMount;
use crate::project_doc;
use crate::session_spec::{Env, Mount, MountClass, Resources, SessionError, SessionKey, SessionSpec, is_legal_label};
use anyhow::{Context, Result};
use jsrt::regex::{self, Regex};
use jsrt::{Value, date};
use std::path::PathBuf;
use std::sync::LazyLock;

const SHM_SIZE_MB: u64 = 1024;
/// Where the Rust runner is, beside the TypeScript one.
pub const RUNNER_FOLDER: &str = "container/agent-runner/bin";

/// ts: src/container-runner.ts#mergeMounts
///
/// The gateway's mounts win over ours with the same target.
pub(crate) fn merge_mounts(mut ours: Vec<Mount>, theirs: Vec<Mount>) -> Vec<Mount> {
    ours.retain(|mount| theirs.iter().all(|other| other.container_path != mount.container_path));
    ours.extend(theirs);
    ours
}

/// ts: src/container-runner.ts#parseMemoryMb
///
/// Docker's way to write a size. 0 is no limit.
pub(crate) fn memory_mb(value: &str) -> Result<Option<u64>, SessionError> {
    static SIZE: LazyLock<Regex> = LazyLock::new(|| regex::literal(r"^(\d+(?:\.\d+)?)\s*([bkmg]?)b?$", "i"));
    let value_text = value.trim();
    if value_text.is_empty() {
        return Ok(None);
    }
    let parsed = SIZE.captures(value_text).ok().flatten().and_then(|found| {
        let size: f64 = found.get(1)?.as_str().parse().ok()?;
        Some((size, found.get(2).map(|unit| unit.as_str().to_lowercase()).unwrap_or_default()))
    });
    let Some((size, unit)) = parsed.filter(|(size, _)| size.is_finite()) else {
        return Err(SessionError::SpecInvalid(format!(
            "CONTAINER_MEMORY_LIMIT '{value}' is not a docker size string (\"8g\", \"512m\", \"1073741824\")"
        )));
    };
    Ok((size > 0.0).then(|| match unit.as_str() {
        "g" => (size * 1024.0) as u64,
        "m" => size as u64,
        "k" => ((size / 1024.0) as u64).max(1),
        _ => ((size / (1024.0 * 1024.0)) as u64).max(1),
    }))
}

/// ts: src/container-runner.ts#parsePidsLimit
pub(crate) fn pids_limit(value: &str) -> Option<u64> {
    let limit = jsrt::number::parse(value);
    (limit.is_finite() && limit > 0.0).then_some(limit as u64)
}

impl Host {
    /// The skills an agent gets, with the gateway's own.
    fn skills_for(&self, config: &ContainerConfig) -> Vec<String> {
        let shared = self.config.root().join("container/skills");
        let available = || {
            let entries = std::fs::read_dir(&shared).into_iter().flatten().flatten();
            let folders = entries.filter(|entry| entry.path().is_dir());
            let mut names: Vec<String> =
                folders.map(|entry| entry.file_name().to_string_lossy().into_owned()).collect();
            names.sort();
            names
        };
        let mut names = config.skills().unwrap_or_else(available);
        names.retain(|name| !AGENT_SKILLS.contains(&name.as_str()));
        names.extend(AGENT_SKILLS.iter().map(ToString::to_string));
        names
    }

    /// ts: src/container-runner.ts#{buildMounts,resolveProviderContribution,syncSkillSymlinks,toMountSpecs}
    pub(super) fn session_mounts(
        &self,
        group: &AgentGroup,
        session: &Session,
        config: &ContainerConfig,
    ) -> Result<Vec<Mount>> {
        let folder = self.config.groups_dir().join(&group.folder);
        let claude_folder = self.claude_folder(&group.id);
        let skills = self.skills_for(config);
        link_skills(&claude_folder, &skills);
        self.write_project_doc(group, &folder, &skills)?;
        let root = self.config.root();
        let mut mounts = Vec::new();
        let mut mount = |class, host_path: PathBuf, container_path: &str, read_only| {
            mounts.push(Mount { class, host_path, container_path: container_path.into(), read_only });
        };
        use MountClass::{AllowlistedExtra, GroupState, InstallSurface};
        mount(GroupState, self.session_dir(&group.id, &session.id), "/workspace", false);
        let context = self.session_context_path(&group.id, &session.id);
        mount(GroupState, context, "/app/.nanoclaw-session.json", true);
        mount(GroupState, folder.clone(), "/workspace/agent", false);
        // These lie over the group's folder, so that the agent cannot change them.
        mount(GroupState, folder.join("container.json"), "/workspace/agent/container.json", true);
        mount(InstallSurface, folder.join("plugins"), CONTAINER_PLUGINS_DIR, true);
        mount(GroupState, folder.join(project_doc::FILE_NAME), "/workspace/agent/CLAUDE.md", true);
        mount(GroupState, claude_folder, "/home/node/.claude", false);
        mount(InstallSurface, root.join("container/agent-runner/src"), "/app/src", true);
        if self.config.uses_rust_runner() {
            mount(InstallSurface, root.join(RUNNER_FOLDER), "/app/bin", true);
        }
        let shared_skills = root.join("container/skills");
        if shared_skills.exists() {
            mount(InstallSurface, shared_skills, "/app/skills", true);
        }
        let wanted: Vec<WantedMount> = serde_json::from_value(config.0["additionalMounts"].clone())
            .with_context(|| format!("additional mounts of {} are not a list of mounts", group.name))?;
        for allowed in self.allowed_mounts(&wanted, &group.name) {
            mount(AllowlistedExtra, allowed.host_path, &allowed.container_path, allowed.read_only);
        }
        Ok(mounts)
    }

    /// ts: src/container-runner.ts#composeSessionSpec
    pub(super) fn session_spec(
        &self,
        group: &AgentGroup,
        session: &Session,
        config: &ContainerConfig,
        mounts: Vec<Mount>,
        gateway: Contribution,
    ) -> Result<SessionSpec> {
        if !is_legal_label(&group.folder) {
            return Err(SessionError::SpecInvalid(format!(
                "group folder '{}' cannot be carried verbatim as the nanoclaw-group-folder label \
                 (label values: <=63 bytes of [A-Za-z0-9._-], alphanumeric at both ends); admission joins \
                 on this label verbatim so it is never projected — rename the group folder \
                 (`bun scripts/detect-driver-migration.ts` enumerates affected groups and the fix)",
                group.folder
            ))
            .into());
        }
        let own = config.0["envVars"].as_object().into_iter().flatten();
        let mut env: Env = own.map(|(key, value)| (key.clone(), text_of(value))).collect();
        let timezone = config.text("timezone");
        env.insert("TZ".into(), timezone.map_or_else(|| self.config.timezone(), String::from));
        let source = if timezone.is_some() { "group" } else { "install" };
        env.insert("NANOCLAW_TIMEZONE_SOURCE".into(), source.into());
        let (user, group_id) = (rustix::process::getuid().as_raw(), rustix::process::getgid().as_raw());
        let run_as = (user != 0).then_some((user, group_id));
        if run_as.is_some() {
            env.insert("HOME".into(), "/home/node".into());
        }
        let start = if self.config.uses_rust_runner() {
            "exec /app/bin/agent-runner"
        } else {
            "exec bun run /app/src/index.ts"
        };
        let image = match config.text("imageTag") {
            Some(tag) => tag.to_string(),
            None => self.config.container_image()?,
        };
        Ok(SessionSpec {
            key: SessionKey {
                install: self.install.clone(),
                agent_group_id: group.id.clone(),
                session_id: session.id.clone(),
            },
            group_folder: group.folder.clone(),
            label_name: format!("nanoclaw-v2-{}-{}", group.folder, date::now()),
            image,
            env,
            contributed_env: gateway.env,
            command: vec!["bash".into(), "-c".into(), start.into()],
            mounts: merge_mounts(mounts, gateway.mounts),
            gateway: self.gateway.address(),
            resources: Resources {
                memory_mb: memory_mb(&self.config.container_memory_limit())?,
                cpus: Some(self.config.container_cpu_limit()).filter(|cpus| !cpus.is_empty()),
                pids_limit: pids_limit(&self.config.container_pids_limit()),
                shm_size_mb: Some(SHM_SIZE_MB),
            },
            run_as,
        })
    }
}

fn text_of(value: &Value) -> String {
    value.as_str().map_or_else(|| value.to_string(), String::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    // verifies: src/container-runner.ts#{parseMemoryMb,parsePidsLimit}
    #[test]
    fn limits_are_read_as_docker_reads_them() {
        for (text, expected) in [
            ("", None),
            ("0", None),
            ("8g", Some(8192)),
            ("1.5G", Some(1536)),
            ("512mb", Some(512)),
            ("100k", Some(1)),
            ("1073741824", Some(1024)),
        ] {
            assert_eq!(memory_mb(text), Ok(expected), "{text}");
        }
        assert!(memory_mb("lots").is_err());
        assert_eq!(
            [pids_limit("2048"), pids_limit(""), pids_limit("-1"), pids_limit("x")],
            [Some(2048), None, None, None]
        );
        assert_eq!(pids_limit("0x800"), Some(2048));
    }

    // verifies: src/container-runner.ts#mergeMounts
    #[test]
    fn the_gateways_mounts_win() {
        let mount = |host: &str, target: &str| Mount {
            class: MountClass::AllowlistedExtra,
            host_path: host.into(),
            container_path: target.into(),
            read_only: true,
        };
        let merged = merge_mounts(vec![mount("/a", "/x"), mount("/b", "/y")], vec![mount("/c", "/x")]);
        assert_eq!(merged, [mount("/b", "/y"), mount("/c", "/x")]);
    }
}
