//! What a group has on disk: its folder, its standing instructions, and Claude's settings.
use crate::anchored_dir::{AnchoredDir, errno};
use crate::db::agent_groups::AgentGroup;
use crate::host::Host;
use anyhow::{Context, Result};
use jsrt::{Value, json, string};
use nanoclaw_core::log;
use rustix::fs::{FileType, OFlags};
use rustix::io::Errno;
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// ts: src/group-persona.ts#PERSONA_PREPEND_FILE
pub const PERSONA_FILE: &str = "instructions.prepend.md";

/// ts: src/group-persona.ts#stageGroupPersona
///
/// Give a group its standing instructions. False when there are none, or it has some already.
pub fn write_persona(folder: &Path, instructions: &str) -> Result<bool> {
    let content = string::trim_end(instructions);
    if string::trim(content).is_empty() {
        return Ok(false);
    }
    std::fs::create_dir_all(folder)?;
    match std::fs::OpenOptions::new().write(true).create_new(true).open(folder.join(PERSONA_FILE)) {
        Ok(mut file) => {
            file.write_all(format!("{content}\n").as_bytes())?;
            Ok(true)
        }
        Err(error) if error.kind() == ErrorKind::AlreadyExists => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// ts: src/group-persona.ts#readGroupPersona
///
/// The agent can write this file, so it could be a link to one of the host's.
pub fn read_persona(folder: &Path) -> Option<String> {
    let file = folder.join(PERSONA_FILE);
    let shown = file.to_string_lossy();
    let flags = (OFlags::NOFOLLOW | OFlags::NONBLOCK).bits();
    let read = || -> std::io::Result<Option<String>> {
        let mut opened = std::fs::OpenOptions::new().read(true).custom_flags(flags as i32).open(&file)?;
        if !opened.metadata()?.is_file() {
            let what = "Group standing instructions are not a regular file; omitting persona";
            log::warn(what, json!({"file": shown}));
            return Ok(None);
        }
        let mut content = Vec::new();
        opened.read_to_end(&mut content)?;
        Ok(Some(string::trim(&String::from_utf8_lossy(&content)).to_string()))
    };
    match read() {
        Ok(content) => content.filter(|content| !content.is_empty()),
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        Err(error) => {
            let fields = json!({"file": shown, "error": error.to_string()});
            log::warn("Could not read group standing instructions; omitting persona", fields);
            None
        }
    }
}

const SETTINGS_FILE: &str = "settings.json";
const PRE_COMPACT: &str = "bun /app/src/compact-instructions.ts";
/// A hook of an older version, whose program is gone.
const OLD_MEMORY_HOOK: &str = "bun /app/src/memory-hook.ts";

/// ts: src/migrate-claude-memory-settings.ts#CLAUDE_DEFAULT_SETTINGS
pub fn default_settings() -> Value {
    json!({
        "autoMemoryEnabled": false,
        "env": {"CLAUDE_CODE_ADDITIONAL_DIRECTORIES_CLAUDE_MD": "1", "CLAUDE_CODE_DISABLE_AUTO_MEMORY": "1"},
        "hooks": {"PreCompact": [{"hooks": [{"type": "command", "command": PRE_COMPACT}]}]},
    })
}

/// ts: src/migrate-claude-memory-settings.ts#claudeSettingsTransformer
///
/// Settings with Claude's own memory off, since NanoClaw has its own, and our hook in. `None` when
/// they are not settings at all.
fn with_our_settings(mut settings: Value) -> Option<Value> {
    fn object<'a>(parent: &'a mut Value, key: &str) -> &'a mut Value {
        if !parent[key].is_object() {
            parent[key] = json!({});
        }
        &mut parent[key]
    }
    settings.as_object()?;
    settings["autoMemoryEnabled"] = json!(false);
    object(&mut settings, "env")["CLAUDE_CODE_DISABLE_AUTO_MEMORY"] = json!("1");
    let hooks = object(&mut settings, "hooks").as_object_mut()?;
    if let Some(entries) = hooks.get_mut("SessionStart").and_then(Value::as_array_mut) {
        let mut has_changed = false;
        entries.retain_mut(|entry| {
            let Some(commands) = entry.get_mut("hooks").and_then(Value::as_array_mut) else { return true };
            let before = commands.len();
            commands.retain(|hook| hook["command"] != OLD_MEMORY_HOOK);
            has_changed |= commands.len() != before;
            !commands.is_empty()
        });
        if entries.is_empty() && has_changed {
            hooks.shift_remove("SessionStart");
        }
    }
    let has_hook =
        hooks.get("PreCompact").is_some_and(|list| list.is_array() && list.to_string().contains(PRE_COMPACT));
    if !has_hook {
        let list = hooks.entry("PreCompact").or_insert_with(|| json!([]));
        if !list.is_array() {
            *list = json!([]);
        }
        list.as_array_mut()?.push(json!({"hooks": [{"type": "command", "command": PRE_COMPACT}]}));
    }
    Some(settings)
}

/// ts: src/migrate-claude-memory-settings.ts#prepareClaudeMemorySettings
///
/// Create Claude's settings, or put ours into those that are there. What it did, if anything.
pub fn prepare_settings(claude_folder: &Path) -> Option<&'static str> {
    let shown = claude_folder.join(SETTINGS_FILE).to_string_lossy().into_owned();
    let text = |settings: &Value| jsrt::json::stringify_pretty(settings, 2) + "\n";
    let prepare = || -> Result<Option<&'static str>> {
        let folder = AnchoredDir::open(claude_folder, &[], true)?.context("Claude settings directory is missing")?;
        let current = match folder.read(SETTINGS_FILE) {
            Err(error) if errno(&error) == Some(Errno::NOENT) => {
                folder.write_new(SETTINGS_FILE, text(&default_settings()).as_bytes())?;
                return Ok(Some("settings.json"));
            }
            current => serde_json::from_slice::<Value>(&current?)?,
        };
        let Some(wanted) = with_our_settings(current.clone()) else {
            let what = "Claude settings root is not an object; leaving it unchanged";
            log::warn(what, json!({"settingsFile": shown}));
            return Ok(None);
        };
        if wanted == current {
            return Ok(None);
        }
        folder.replace(SETTINGS_FILE, text(&wanted).as_bytes())?;
        Ok(Some("settings.json (reconciled Claude settings)"))
    };
    prepare().unwrap_or_else(|error| {
        let fields = json!({"settingsFile": shown, "error": error.to_string()});
        log::warn("Failed to reconcile Claude settings; leaving them unchanged", fields);
        None
    })
}

/// ts: src/provider-contracts/realize.ts#syncSharedSkillLinks
///
/// Links to the shared skills, as the container sees them. A skill of the group's own with the same
/// name stays.
pub fn link_skills(claude_folder: &Path, skills: &[String]) {
    let path = claude_folder.join("skills");
    let link = || -> Result<()> {
        let folder = AnchoredDir::open(claude_folder, &["skills"], true)?.context("no skills folder")?;
        for name in folder.entries()? {
            let is_link = matches!(folder.kind(&name), Ok(Some(FileType::Symlink)));
            if is_link && !skills.contains(&name) {
                folder.unlink(&name)?;
            }
        }
        for skill in skills {
            match folder.kind(skill).unwrap_or_default() {
                None => folder.symlink(format!("/app/skills/{skill}"), skill)?,
                Some(FileType::Symlink) => {}
                Some(_) => log::warn(
                    "Shared skill not symlinked: real entry occupies the path (template overlay or stale \
                     pre-refactor copy)",
                    json!({"skill": skill, "path": path.join(skill).to_string_lossy()}),
                ),
            }
        }
        Ok(())
    };
    if let Err(error) = link() {
        let fields = json!({"path": path.to_string_lossy(), "err": log::err(&error)});
        log::warn("Shared skills not synced: unsafe skills directory", fields);
    }
}

impl Host {
    /// Claude's own folder, which the group's containers share as `~/.claude`.
    pub fn claude_folder(&self, agent_group_id: &str) -> PathBuf {
        self.sessions_base_dir().join(agent_group_id).join(".claude-shared")
    }

    /// ts: src/group-init.ts#initGroupFilesystem
    ///
    /// Create what is missing of a group's files and its container config.
    pub fn init_group_files(
        &self,
        group: &AgentGroup,
        instructions: Option<&str>,
        provider: Option<&str>,
    ) -> Result<()> {
        let provider = provider.map_or_else(|| self.config.default_agent_provider(), str::to_lowercase);
        let folder = self.config.groups_dir().join(&group.folder);
        let mut steps = Vec::new();
        let mut create = |folder: &Path, step: &'static str| -> Result<()> {
            if !folder.exists() {
                std::fs::create_dir_all(folder)?;
                steps.push(step);
            }
            Ok(())
        };
        create(&folder, "groupDir")?;
        create(&folder.join("plugins"), "plugins/")?;
        let claude_folder = self.claude_folder(&group.id);
        // Another provider's runner makes its own folders.
        let is_claude = provider == "claude";
        if is_claude {
            create(&claude_folder, ".claude-shared")?;
            create(&claude_folder.join("skills"), "skills/")?;
        }
        if let Some(instructions) = instructions
            && write_persona(&folder, instructions)?
        {
            steps.push(PERSONA_FILE);
        }
        self.db.ensure_container_config(&group.id, &provider)?;
        steps.push("container_configs");
        if is_claude {
            steps.extend(prepare_settings(&claude_folder));
        }
        let fields = json!({"group": group.name, "folder": group.folder, "id": group.id, "steps": steps});
        log::info("Initialized group filesystem", fields);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // verifies: src/migrate-claude-memory-settings.ts#claudeSettingsTransformer
    #[test]
    fn a_users_settings_stay() {
        let theirs = json!({"theme": "dark", "hooks": {"SessionStart": [
            {"hooks": [{"command": OLD_MEMORY_HOOK}]},
            {"hooks": [{"command": OLD_MEMORY_HOOK}, {"command": "mine"}]},
        ]}});
        let ours = with_our_settings(theirs).unwrap();
        assert_eq!(ours["theme"], "dark");
        assert_eq!(ours["hooks"]["SessionStart"], json!([{"hooks": [{"command": "mine"}]}]));
        assert_eq!(with_our_settings(ours.clone()), Some(ours));
        assert_eq!(with_our_settings(default_settings()), Some(default_settings()));
        assert_eq!(with_our_settings(json!([])), None);
    }
}
