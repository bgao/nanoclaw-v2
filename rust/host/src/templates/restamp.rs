//! Bring an agent up to date with a newer version of the template it was made from.
use super::plugin::{self, MANIFEST_FILE};
use super::{Template, resolve};
use crate::anchored_dir::AnchoredDir;
use crate::db::agent_groups::AgentGroup;
use crate::db::container_configs::JsonColumn;
use crate::group_files::{PERSONA_FILE, read_persona};
use crate::host::Host;
use crate::scheduling::{self, Origin, Prepared};
use anyhow::{Context, Result, anyhow, bail};
use jsrt::string::{pad_end, trim, trim_end};
use jsrt::{Value, json};
use nanoclaw_core::group_folder::resolve_group_folder_path;
use nanoclaw_core::mailbox::{LiveTaskStatus, TaskRecord, TaskStatus, TaskUpdate};
use nanoclaw_core::task_content::parse_task_content;
use nanoclaw_core::{log, mcp_server};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// ts: src/templates/restamp.ts#RestampChange
#[derive(Clone, Debug)]
pub struct Change {
    pub surface: &'static str,
    pub name: String,
    pub action: &'static str,
    /// It was edited here since, and the edits go.
    pub customized: bool,
    pub note: Option<String>,
}
impl Change {
    fn to_json(&self) -> Value {
        let mut fields = json!({"surface": self.surface, "name": self.name, "action": self.action});
        if self.customized {
            fields["customized"] = json!(true);
        }
        if let Some(note) = &self.note {
            fields["note"] = json!(note);
        }
        fields
    }
}

/// ts: src/templates/restamp.ts#RestampResult
pub struct Restamped {
    pub group: AgentGroup,
    pub plugin: String,
    pub applied: bool,
    pub changes: Vec<Change>,
    pub report: Vec<String>,
    pub note: String,
}
impl Restamped {
    pub fn to_json(&self) -> Value {
        let changes: Vec<Value> = self.changes.iter().map(Change::to_json).collect();
        json!({"group": self.group, "plugin": self.plugin, "applied": self.applied, "changes": changes,
            "report": self.report, "note": self.note})
    }
}

/// ts: src/templates/restamp.ts#formatRestampResult
pub fn format(result: &Value) -> String {
    let text = |value: &Value| value.as_str().unwrap_or_default().to_string();
    let (plugin, group) = (text(&result["plugin"]), &result["group"]);
    let head = format!("Restamp \"{plugin}\" → group \"{}\" ({})", text(&group["name"]), text(&group["id"]));
    let mut lines = vec![head, text(&result["note"]), String::new()];
    for change in result["changes"].as_array().into_iter().flatten() {
        let lost = (change["customized"] == true).then(|| "CUSTOMIZED — local edits lost".to_string());
        let flags: Vec<String> = lost.into_iter().chain(change["note"].as_str().map(String::from)).collect();
        let flags = if flags.is_empty() { String::new() } else { format!("  ({})", flags.join("; ")) };
        let (action, surface) =
            (pad_end(&text(&change["action"]), 9, ' '), pad_end(&text(&change["surface"]), 10, ' '));
        lines.push(format!("  {action} {surface} {}{flags}", text(&change["name"])));
    }
    let notices = result["report"].as_array().cloned().unwrap_or_default();
    if !notices.is_empty() {
        lines.extend([String::new(), "Template reader notices:".into()]);
        lines.extend(notices.iter().map(|notice| format!("  - {}", text(notice))));
    }
    lines.join("\n")
}

type Step<'a> = Box<dyn FnOnce() -> Result<()> + 'a>;

/// What will change, and how to do it.
#[derive(Default)]
struct Plan<'a> {
    changes: Vec<Change>,
    steps: Vec<Step<'a>>,
}
impl<'a> Plan<'a> {
    fn add(&mut self, surface: &'static str, name: &str, action: &'static str, customized: bool) -> &mut Change {
        self.changes.push(Change { surface, name: name.into(), action, customized, note: None });
        let last = self.changes.len() - 1;
        &mut self.changes[last]
    }
    fn step(&mut self, step: impl FnOnce() -> Result<()> + 'a) {
        self.steps.push(Box::new(step));
    }
}

///
/// Open a folder that the agent can write too, so without following its links.
fn writable(root: &Path, segments: &[&str]) -> Result<AnchoredDir> {
    let gone = || format!("Restamp directory disappeared: {}", root.join(segments.join("/")).display());
    AnchoredDir::open(root, segments, true)?.with_context(gone)
}

fn replace_file(folder: &AnchoredDir, name: &str, content: &str) -> Result<()> {
    folder.remove_all(name)?;
    folder.write_new(name, content.as_bytes())
}

fn is_same(a: &Path, b: &Path) -> Result<bool> {
    fn list(root: &Path, folder: &Path, found: &mut Vec<PathBuf>) -> Result<()> {
        if !folder.exists() {
            return Ok(());
        }
        for entry in fs::read_dir(folder)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                list(root, &entry.path(), found)?;
            } else if kind.is_file() {
                found.push(entry.path().strip_prefix(root)?.to_path_buf());
            }
        }
        Ok(())
    }
    let (mut in_a, mut in_b) = (Vec::new(), Vec::new());
    list(a, a, &mut in_a)?;
    list(b, b, &mut in_b)?;
    in_a.sort();
    in_b.sort();
    if in_a != in_b {
        return Ok(false);
    }
    let run_bits = |file: &Path| anyhow::Ok(fs::symlink_metadata(file)?.permissions().mode() & 0o111);
    for file in in_a {
        let (a, b) = (a.join(&file), b.join(&file));
        if run_bits(&a)? != run_bits(&b)? || fs::read(a)? != fs::read(b)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// A task in one of the group's sessions.
struct Found {
    session_id: String,
    series: String,
    row: TaskRecord,
}
impl Found {
    fn is_live(&self) -> bool {
        matches!(self.row.status, TaskStatus::Pending | TaskStatus::Paused)
    }
    fn is_over(&self) -> bool {
        !self.is_live() && self.row.recurrence.is_none()
    }
    fn status(&self) -> String {
        json!(self.row.status).as_str().unwrap_or_default().into()
    }
}

struct Restamp<'a> {
    host: &'a Host,
    group: &'a AgentGroup,
    folder: PathBuf,
    new: &'a Template,
    old: &'a Template,
}

/// Each compares one part of the agent with the old and new template, and plans the changes.
impl<'a> Restamp<'a> {
    fn plugin(&self, plan: &mut Plan<'a>) -> Result<()> {
        let (folder, new) = (self.folder.clone(), self.new);
        let shown = format!("plugins/{}", new.name);
        let here = folder.join(&shown);
        if is_same(&new.dir, &here)? {
            plan.add("plugin", &shown, "unchanged", false);
        } else {
            plan.add("plugin", &shown, "update", false).note = Some("replaced wholesale from the template".into());
            let folder = folder.clone();
            plan.step(move || {
                plugin::copy(&new.dir, &here)?;
                writable(&folder, &["plugin-data", &new.name]).map(drop)
            });
        }
        plan.step(move || {
            for sub in plugin::data_folders(&new.mcp_servers) {
                let mut path = vec!["plugin-data", &new.name];
                path.extend(sub.split('/').filter(|part| !part.is_empty() && *part != "."));
                writable(&folder, &path)?;
            }
            Ok(())
        });
        Ok(())
    }

    fn persona(&self, plan: &mut Plan<'a>) {
        fn wanted(template: &Template) -> Option<&str> {
            template.instructions.as_deref().map(trim).filter(|text| !text.is_empty())
        }
        let live = read_persona(&self.folder);
        let is_edited = live.is_some() && live.as_deref() != wanted(self.old);
        let folder = self.folder.clone();
        if let Some(new) = wanted(self.new) {
            if live.as_deref() == Some(new) {
                plan.add("persona", PERSONA_FILE, "unchanged", false);
                return;
            }
            let action = if live.is_none() { "create" } else { "update" };
            plan.add("persona", PERSONA_FILE, action, is_edited);
            let content = format!("{}\n", trim_end(self.new.instructions.as_deref().unwrap_or_default()));
            plan.step(move || replace_file(&writable(&folder, &[])?, PERSONA_FILE, &content));
        } else if wanted(self.old).is_some() && live.is_some() {
            plan.add("persona", PERSONA_FILE, "remove", is_edited);
            plan.step(move || writable(&folder, &[])?.remove_all(PERSONA_FILE));
        }
    }

    fn context(&self, plan: &mut Plan<'a>) -> Result<()> {
        let content = |of: &'a Template, name: &str| {
            of.context.iter().find(|(known, _)| known == name).map(|(_, content)| content.as_str())
        };
        let mut names: Vec<&'a str> = self.old.context.iter().map(|(name, _)| name.as_str()).collect();
        for (name, _) in &self.new.context {
            if !names.contains(&name.as_str()) {
                names.push(name);
            }
        }
        for name in names {
            let file = self.folder.join(name);
            let live = file.is_file().then(|| fs::read(&file)).transpose()?;
            let live = live.map(|text| String::from_utf8_lossy(&text).into_owned());
            let is_edited = live.is_some() && live.as_deref() != content(self.old, name);
            let mut path: Vec<&str> = name.split('/').collect();
            let last = path.pop().unwrap_or_default();
            let folder = self.folder.clone();
            match (content(self.new, name), &live) {
                (Some(new), Some(live)) if new == live => {
                    plan.add("context", name, "unchanged", false);
                }
                (Some(new), live) => {
                    plan.add("context", name, if live.is_none() { "create" } else { "update" }, is_edited);
                    plan.step(move || replace_file(&writable(&folder, &path)?, last, new));
                }
                (None, Some(_)) => {
                    plan.add("context", name, "remove", is_edited);
                    plan.step(move || writable(&folder, &path)?.remove_all(last));
                }
                (None, None) => {}
            }
        }
        Ok(())
    }

    fn skills(&self, plan: &mut Plan<'a>) -> Result<()> {
        let claude = self.host.claude_folder(&self.group.id);
        let old_source = |name: &str| self.old.skills.iter().find(|(known, _)| known == name).map(|(_, dir)| dir);
        for (name, source) in &self.new.skills {
            let here = claude.join("skills").join(name);
            let old = old_source(name);
            if !here.exists() {
                let change = plan.add("skill", name, "create", old.is_some());
                change.note = old.map(|_| "was removed locally; recreated".into());
            } else if is_same(&here, source)? {
                plan.add("skill", name, "unchanged", false);
                continue;
            } else {
                let is_edited = !old.map(|old| is_same(&here, old)).transpose()?.unwrap_or(false);
                plan.add("skill", name, "update", is_edited);
            }
            let claude = claude.clone();
            plan.step(move || {
                let files = plugin::files(source)?;
                let from = AnchoredDir::open(source, &[], false)?;
                let from = from.with_context(|| format!("Skill source disappeared: {}", source.display()))?;
                let skills = writable(&claude, &["skills"])?;
                skills.remove_all(name)?;
                skills.copy_files(&from, name, &files)
            });
        }
        for (name, old) in &self.old.skills {
            let here = claude.join("skills").join(name);
            if here.exists() && !self.new.skills.iter().any(|(known, _)| known == name) {
                plan.add("skill", name, "remove", !is_same(&here, old)?);
                let claude = claude.clone();
                plan.step(move || writable(&claude, &["skills"])?.remove_all(name));
            }
        }
        Ok(())
    }

    fn mcp_servers(&self, stored: &str, plan: &mut Plan<'a>) -> Result<()> {
        let plugin = &self.new.name;
        let live: serde_json::Map<String, Value> = serde_json::from_str(stored)?;
        let (new, old) = (self.new.owned_servers(), self.old.owned_servers());
        let is_same =
            |a: Option<&Value>, b: &Value| a.is_some_and(|a| jsrt::json::stringify(a) == jsrt::json::stringify(b));
        let mut next = live.clone();
        let mut is_changed = false;
        for (name, server) in &new {
            let Some(existing) = live.get(name) else {
                plan.add("mcp-server", name, "create", false);
                next.insert(name.clone(), server.clone());
                is_changed = true;
                continue;
            };
            let owner = mcp_server::plugin_owner(existing);
            if owner != Some(plugin) {
                plan.add("mcp-server", name, "skip", false).note = Some(match owner {
                    Some(owner) => format!(
                        "a server owned by plugin \"{owner}\" has this name; the \"{plugin}\" version was not installed"
                    ),
                    None => "a server you added has this name; the plugin version was not installed".into(),
                });
            } else if is_same(Some(existing), server) {
                plan.add("mcp-server", name, "unchanged", false);
            } else {
                plan.add("mcp-server", name, "update", !is_same(old.get(name), existing));
                next.insert(name.clone(), server.clone());
                is_changed = true;
            }
        }
        for (name, existing) in &live {
            if mcp_server::plugin_owner(existing) == Some(plugin) && !new.contains_key(name) {
                plan.add("mcp-server", name, "remove", false);
                next.shift_remove(name);
                is_changed = true;
            }
        }
        if is_changed {
            let (host, id) = (self.host, &self.group.id);
            plan.step(move || host.db.set_container_config_json(id, JsonColumn::McpServers, &Value::Object(next)));
        }
        Ok(())
    }

    fn tasks(&self, prepared: Vec<Prepared>, plan: &mut Plan<'a>) -> Result<()> {
        let (host, id) = (self.host, self.group.id.as_str());
        let slug_of = |name: &str| scheduling::name_slug(name);
        for (task, prepared) in self.new.tasks.iter().zip(prepared) {
            let slug = slug_of(&task.name);
            let old = self.old.tasks.iter().find(|old| slug_of(&old.name) == slug);
            let found = host.find_series(id, &slug)?;
            let Some(found) = found.filter(|found| !found.is_over()) else {
                let note = if old.is_some() { "was removed locally; recreated paused" } else { "created paused" };
                plan.add("task", &task.name, "create", old.is_some()).note = Some(note.into());
                plan.step(move || {
                    host.create_task(id, &prepared, LiveTaskStatus::Paused, None, &Origin::default()).map(drop)
                });
                continue;
            };
            let series = found.series.clone();
            if !found.is_live() {
                plan.add("task", &task.name, "skip", false).note =
                    Some(format!("series {series} is re-arming between runs; re-run restamp to update it"));
                continue;
            }
            let content = parse_task_content(&found.row.content);
            let is_rescheduled = found.row.recurrence != prepared.recurrence;
            if !is_rescheduled && content.prompt == prepared.prompt && content.script == prepared.script {
                plan.add("task", &task.name, "unchanged", false).note = Some(format!("series {series}"));
                continue;
            }
            let is_edited = old.is_none_or(|old| {
                content.prompt != old.prompt
                    || content.script != old.script
                    || found.row.recurrence.as_ref() != Some(&old.schedule)
            });
            plan.add("task", &task.name, "update", is_edited).note =
                Some(format!("series {series}; status \"{}\" kept", found.status()));
            let mut update =
                TaskUpdate { prompt: Some(prepared.prompt), script: Some(prepared.script), ..Default::default() };
            if is_rescheduled {
                update.process_after = Some(match &content.schedule_timezone {
                    Some(zone) => scheduling::next_run(&task.schedule, zone)?,
                    None => prepared.process_after,
                });
                update.recurrence = Some(prepared.recurrence);
            }
            plan.step(move || match host.existing_mailbox(id, &found.session_id)? {
                Some(mailbox) => mailbox.update_task(&series, &update).map(drop),
                None => Ok(()),
            });
        }
        for old in &self.old.tasks {
            let slug = slug_of(&old.name);
            if self.new.tasks.iter().any(|task| slug_of(&task.name) == slug) {
                continue;
            }
            let Some(found) = host.find_series(id, &slug)?.filter(|found| !found.is_over()) else { continue };
            plan.add("task", &old.name, "remove", false).note =
                Some(format!("series {} deleted (was {})", found.series, found.status()));
            plan.step(move || match host.existing_mailbox(id, &found.session_id)? {
                Some(mailbox) => mailbox.delete_task(&found.series).map(drop),
                None => Ok(()),
            });
        }
        Ok(())
    }
}

impl Host {
    /// ts: src/templates/restamp.ts#groupsCarryingPlugin
    ///
    /// The groups that were made from this template.
    pub fn groups_with_template(&self, template: &str) -> Result<Vec<AgentGroup>> {
        let dir = resolve(&self.config.templates_dir(), template)?;
        let file = dir.join(MANIFEST_FILE);
        if !fs::symlink_metadata(&file).is_ok_and(|info| info.is_file()) {
            Template::read(&dir)?;
        }
        let manifest = plugin::parse_manifest(&serde_json::from_slice(&fs::read(file)?)?, &mut vec![])?;
        let mut groups = Vec::new();
        for group in self.db.agent_groups()? {
            let folder = resolve_group_folder_path(&self.config.groups_dir(), &group.folder)?;
            if folder.join("plugins").join(&manifest.name).join(MANIFEST_FILE).exists() {
                groups.push(group);
            }
        }
        Ok(groups)
    }

    fn find_series(&self, agent_group_id: &str, slug: &str) -> Result<Option<Found>> {
        if slug.is_empty() {
            return Ok(None);
        }
        for session in self.db.task_sessions(agent_group_id, false)?.into_iter().rev() {
            let Some(mailbox) = self.existing_mailbox(agent_group_id, &session.id)? else { continue };
            let Some(row) = mailbox.find_task_by_series_slug(slug)? else { continue };
            if let Some(series) = row.series_id.clone().filter(|series| !series.is_empty()) {
                return Ok(Some(Found { session_id: session.id, series, row }));
            }
        }
        Ok(None)
    }

    /// ts: src/templates/restamp.ts#restampAgentFromTemplate
    ///
    /// Without `apply`, only say what would change.
    pub fn restamp(&self, template: &str, agent_group_id: &str, apply: bool) -> Result<Restamped> {
        let group = self.db.agent_group(agent_group_id)?;
        let group = group.with_context(|| format!("Agent group not found: {agent_group_id}"))?;
        let config = self.db.container_config(&group.id)?;
        let config = config.with_context(|| format!("No container config for group: {}", group.id))?;
        let new = Template::read(&resolve(&self.config.templates_dir(), template)?)?;
        let folder = resolve_group_folder_path(&self.config.groups_dir(), &group.folder)?;
        let stamped = folder.join("plugins").join(&new.name);
        if !stamped.join(MANIFEST_FILE).exists() {
            bail!(
                "Group \"{}\" does not carry plugin \"{}\" — check the group id, or drop --id to stamp a new agent",
                group.name,
                new.name
            );
        }
        let old = Template::read(&stamped);
        let old =
            old.map_err(|error| anyhow!("Cannot read the previously stamped plugin at plugins/{}: {error}", new.name))?;
        let prepared = new.prepared_tasks(&self.group_timezone(&group.id)?)?;
        let mut plan = Plan::default();
        let restamp = Restamp { host: self, group: &group, folder, new: &new, old: &old };
        restamp.plugin(&mut plan)?;
        restamp.persona(&mut plan);
        restamp.context(&mut plan)?;
        restamp.skills(&mut plan)?;
        restamp.mcp_servers(&config.mcp_servers, &mut plan)?;
        restamp.tasks(prepared, &mut plan)?;
        for notice in &new.notices {
            log::warn("Template reader notice", json!({"ref": template, "notice": notice}));
        }
        let Plan { changes, steps } = plan;
        let count = steps.len();
        for (done, step) in steps.into_iter().enumerate().filter(|_| apply) {
            step().map_err(|error| {
                anyhow!(
                    "Restamp failed after applying {done} of {count} changes (re-run to converge the rest): {error}"
                )
            })?;
        }
        let note = if !apply {
            "DRY RUN — nothing was changed. Re-run with --yes to apply.".into()
        } else if changes.iter().all(|change| ["unchanged", "skip"].contains(&change.action)) {
            "Nothing to apply — the group already matches the template.".into()
        } else {
            format!(
                "Restamp applied. Run `ncl groups restart --id {}` for skill and MCP changes to take effect.",
                group.id
            )
        };
        let (plugin, report) = (new.name.clone(), new.notices.clone());
        Ok(Restamped { group: group.clone(), plugin, applied: apply, changes, report, note })
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::write_template;

    // verifies: src/templates/restamp.ts#restampAgentFromTemplate
    #[test]
    fn a_restamp_changes_what_the_template_changed() {
        let host = crate::host::testing::host();
        let dir = host.config.templates_dir().join("sales/sdr");
        write_template(&dir);
        let group = host.create_from_template("sales/sdr", None, None, None).unwrap().group;
        let changed = |apply| {
            let changes = host.restamp("sales/sdr", &group.id, apply).unwrap().changes;
            let changes = changes.into_iter().filter(|change| change.action != "unchanged");
            changes.map(|change| format!("{} {}", change.action, change.surface)).collect::<Vec<_>>().join(",")
        };
        assert_eq!(changed(true), "");
        std::fs::write(dir.join("ai.nanoco.nanoclaw/context/instructions.md"), "Sell more.").unwrap();
        std::fs::remove_dir_all(dir.join("skills/call")).unwrap();
        std::fs::write(dir.join("ai.nanoco.nanoclaw/tasks/report.md"), "---\nschedule: 0 8 * * 1\n---\nGo\n").unwrap();
        let expected = "update plugin,update persona,remove skill,update task";
        assert_eq!(changed(false), expected);
        assert_eq!(changed(true), expected);
        assert_eq!(changed(true), "");
        assert_eq!(host.db.task_sessions(&group.id, false).unwrap().len(), 1);
        // A series that is over, in a closed session, does not hide or replace the one in use.
        host.db.exec("UPDATE sessions SET status = 'closed'").unwrap();
        assert_eq!((changed(true).as_str(), changed(true).as_str()), ("create task", ""));
    }
}
