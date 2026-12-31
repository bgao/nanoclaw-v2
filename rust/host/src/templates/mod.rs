//! Agent templates: folders in `templates/` that new agents are made from.
pub mod library;
pub mod plugin;
pub mod restamp;

use crate::container_config::CONTAINER_PLUGINS_DIR;
use crate::db::agent_groups::AgentGroup;
use crate::db::container_configs::{JsonColumn, ScalarColumn};
use crate::db::destinations::normalize_name;
use crate::group_files::write_persona;
use crate::host::Host;
use crate::scheduling::{self, Origin, Prepared};
use anyhow::{Context, Result, anyhow, bail, ensure};
use jsrt::regex::{self, Regex};
use jsrt::{Map, Value, date, json, string};
use nanoclaw_core::group_folder::{assert_valid_group_folder, group_folder_exists_on_disk, lexical};
use nanoclaw_core::mailbox::LiveTaskStatus;
use nanoclaw_core::{id, log, timezone};
use plugin::{FrontMatterError, MANIFEST_FILE};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

/// ts: src/templates/extension.ts#NANOCLAW_EXTENSION_NS
///
/// The part of a plugin that only NanoClaw reads.
const EXTENSION: &str = "ai.nanoco.nanoclaw";

/// ts: src/templates/local-dir.ts#isValidTemplateRef
///
/// Whether this can name a template, such as `sales/sdr`.
pub fn is_ref(text: &str) -> bool {
    static PART: LazyLock<Regex> = LazyLock::new(|| regex::literal(r"^[A-Za-z0-9][A-Za-z0-9._-]*$", ""));
    text.len() <= 128 && text.split('/').all(|part| regex::test(&PART, part))
}

/// The folder of a template on this machine. `None` if there is none.
pub fn local_dir(base: &Path, name: &str) -> Result<Option<PathBuf>> {
    let folder = base.join(name);
    Ok((is_ref(name) && folder.join(MANIFEST_FILE).exists()).then_some(folder))
}

/// ts: src/templates/local-dir.ts#resolveLocalTemplate
pub fn resolve(base: &Path, name: &str) -> Result<PathBuf> {
    ensure!(!name.is_empty() && name == string::trim(name), "Invalid template ref: \"{name}\"");
    if name.starts_with(['/', '~']) {
        bail!("Template ref must be relative to the templates directory: \"{name}\"");
    }
    let base = lexical(base);
    let folder = lexical(&base.join(name));
    ensure!(folder.starts_with(&base), "Template ref escapes the templates directory: \"{name}\"");
    ensure!(folder.is_dir(), "Template not found: \"{name}\" (looked in {})", base.display());
    Ok(folder)
}

/// ts: src/templates/tasks.ts#TemplateTask
#[derive(Clone, Debug, PartialEq)]
pub struct TemplateTask {
    pub name: String,
    pub schedule: String,
    pub script: Option<String>,
    pub prompt: String,
    /// Its file in the template.
    pub source: String,
}

/// ts: src/templates/parse.ts#Template
#[derive(Clone, Debug)]
pub struct Template {
    /// The plugin's name.
    pub name: String,
    pub agent_name: Option<String>,
    pub mcp_servers: Map<String, Value>,
    pub instructions: Option<String>,
    /// More files for the agent's folder, with their content.
    pub context: Vec<(String, String)>,
    pub skills: Vec<(String, PathBuf)>,
    pub tasks: Vec<TemplateTask>,
    pub dir: PathBuf,
    /// What was ignored, and why.
    pub notices: Vec<String>,
}

impl Template {
    /// ts: src/templates/parse.ts#parseTemplate
    pub fn read(dir: &Path) -> Result<Self> {
        let shown = dir.display();
        ensure!(dir.exists(), "Template folder not found: {shown}");
        if !dir.join(MANIFEST_FILE).exists() {
            if dir.join("context/instructions.md").exists() {
                bail!(
                    "This template predates the plugin format (no {MANIFEST_FILE}); re-fetch it from the template \
                     library"
                );
            }
            bail!("Not an agent plugin: {MANIFEST_FILE} not found in {shown}");
        }
        plugin::files(dir)?;
        let raw = serde_json::from_slice(&fs::read(dir.join(MANIFEST_FILE))?);
        let raw = raw.map_err(|error| anyhow!("{MANIFEST_FILE} is not valid JSON: {error}"))?;
        let mut notices = Vec::new();
        let manifest = plugin::parse_manifest(&raw, &mut notices)?;
        let skills = plugin::skills(dir, &mut notices)?;
        let mcp_servers = plugin::mcp_servers(dir, manifest.spec, &mut notices)?;
        if manifest.spec == plugin::Spec::V1_1 && dir.join("hooks.json").exists() {
            notices.push("hooks.json: NanoClaw does not run plugin hooks yet; ignored".into());
        }
        let agent_name = agent_name(manifest.extensions.get(EXTENSION), &mut notices);
        let context = dir.join(EXTENSION).join("context");
        Ok(Self {
            name: manifest.name,
            agent_name,
            mcp_servers,
            instructions: read_instructions(&context.join("instructions.md"))?,
            context: read_context(&context)?,
            skills,
            tasks: read_tasks(&dir.join(EXTENSION).join("tasks"))?,
            dir: lexical(dir),
            notices,
        })
    }

    /// ts: src/templates/create-agent.ts#markPluginServers
    ///
    /// Its servers, as they go into the container config: with the plugin they belong to.
    fn owned_servers(&self) -> Map<String, Value> {
        let own = |(name, server): (&String, &Value)| {
            let mut fields = Map::new();
            let is_http = server["type"] == "http";
            if !is_http {
                fields.insert("cwd".into(), json!("${PLUGIN_ROOT}"));
            }
            fields.extend(server.as_object().cloned().unwrap_or_default());
            fields.insert("plugin".into(), json!(self.name));
            if !is_http {
                fields.insert("pluginRoot".into(), json!(format!("{CONTAINER_PLUGINS_DIR}/{}", self.name)));
            }
            (name.clone(), Value::Object(fields))
        };
        self.mcp_servers.iter().map(own).collect()
    }

    /// ts: src/templates/tasks.ts#prepareTemplateTasks
    ///
    /// Its tasks in the same order, checked.
    fn prepared_tasks(&self, zone: &str) -> Result<Vec<Prepared>> {
        let mut slugs: Vec<(String, &str)> = Vec::new();
        for task in &self.tasks {
            let (name, source) = (&task.name, &task.source);
            let slug = scheduling::name_slug(name);
            if slug.is_empty() {
                bail!("Template task {source}: name \"{name}\" produces an empty id slug; rename it");
            }
            if let Some((_, other)) = slugs.iter().find(|(known, _)| *known == slug) {
                bail!("Template tasks \"{other}\" and \"{name}\" collide on id slug \"{slug}\"; rename one");
            }
            slugs.push((slug, name));
        }
        let prepare = |task: &TemplateTask| {
            let (name, schedule) = (Some(task.name.clone()), Some(task.schedule.clone()));
            scheduling::prepare(name, task.prompt.clone(), schedule, None, task.script.clone(), false, zone)
                .map_err(|error| anyhow!("Invalid template task {}: {error}", task.source))
        };
        self.tasks.iter().map(prepare).collect()
    }
}

/// ts: src/templates/extension.ts#readNanoclawExtension
fn agent_name(ours: Option<&Value>, notices: &mut Vec<String>) -> Option<String> {
    let place = format!("plugin.json: extensions[\"{EXTENSION}\"]");
    let Some(ours) = ours?.as_object() else {
        notices.push(format!("{place} is not an object; ignored"));
        return None;
    };
    let given = ours.get("agentName");
    let name = given.and_then(Value::as_str).map(string::trim).filter(|name| !name.is_empty());
    if given.is_some() && name.is_none() {
        notices.push(format!("{place}.agentName must be a nonempty string; ignored"));
    }
    for key in ours.keys().filter(|key| *key != "agentName") {
        notices.push(format!("{place}.{key} is not recognized; ignored"));
    }
    name.map(String::from)
}

fn read_text(file: &Path) -> Result<String> {
    Ok(String::from_utf8_lossy(&fs::read(file)?).into_owned())
}

fn read_instructions(file: &Path) -> Result<Option<String>> {
    if !file.exists() {
        return Ok(None);
    }
    let is_file = fs::symlink_metadata(file)?.is_file();
    ensure!(is_file, "{EXTENSION}/context/instructions.md must be a regular file");
    Ok(Some(string::trim_end(&read_text(file)?).into()))
}

/// ts: src/templates/extension.ts#readContextExtras
fn read_context(folder: &Path) -> Result<Vec<(String, String)>> {
    if !folder.exists() {
        return Ok(vec![]);
    }
    let mut names = plugin::files(folder)?;
    names.retain(|name| name.ends_with(".md") && name != "instructions.md");
    names.sort();
    names.into_iter().map(|name| Ok((name.clone(), read_text(&folder.join(name))?))).collect()
}

/// ts: src/templates/tasks.ts#readTasks
fn read_tasks(folder: &Path) -> Result<Vec<TemplateTask>> {
    if !folder.exists() {
        return Ok(vec![]);
    }
    let mut names = Vec::new();
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if entry.file_type()?.is_file() && name.ends_with(".md") {
            names.push(name);
        }
    }
    names.sort_by(|a, b| string::compare(a, b));
    let read = |name: String| parse_task(&name, &read_text(&folder.join(&name))?);
    names.into_iter().map(read).collect()
}

/// ts: src/templates/tasks.ts#parseTaskFile
fn parse_task(file: &str, text: &str) -> Result<TemplateTask> {
    let source = format!("{EXTENSION}/tasks/{file}");
    let what = format!("Template task {source}");
    // A file called just `.md` has that as its name.
    let name = file.strip_suffix(".md").filter(|name| !name.is_empty()).unwrap_or(file);
    let (metadata, prompt) = match plugin::front_matter(text) {
        Ok(parts) => parts,
        Err(FrontMatterError::Missing) => bail!("{what} must start with --- frontmatter"),
        Err(FrontMatterError::Open) => bail!("{what} is missing the closing ---"),
        Err(FrontMatterError::Yaml(error)) => bail!("{what} has invalid YAML frontmatter: {error}"),
    };
    let fields = metadata.as_object().with_context(|| format!("{what} frontmatter must be a YAML mapping"))?;
    let is_known = fields.keys().all(|key| key == "schedule" || key == "script");
    ensure!(is_known, "{what} frontmatter accepts only schedule and script");
    let text_of = |key: &str| metadata[key].as_str().filter(|text| !string::trim(text).is_empty());
    let schedule = text_of("schedule").with_context(|| format!("{what} schedule must be a nonempty string"))?;
    let script = text_of("script").map(String::from);
    ensure!(script.is_some() || !fields.contains_key("script"), "{what} script must be a nonempty string");
    let prompt = string::trim(&prompt).to_string();
    ensure!(!prompt.is_empty(), "{what} prompt is required");
    Ok(TemplateTask { name: name.into(), schedule: string::trim(schedule).into(), script, prompt, source })
}

/// ts: src/templates/create-agent.ts#CreateAgentResult
pub struct Stamped {
    pub group: AgentGroup,
    pub report: Vec<String>,
}

impl Host {
    /// ts: src/templates/create-agent.ts#groupSkillsOverlayDir
    fn group_skills(&self, agent_group_id: &str) -> PathBuf {
        self.claude_folder(agent_group_id).join("skills")
    }

    /// ts: src/templates/create-agent.ts#templateFolder
    fn template_group_folder(&self, name: &str) -> Result<String> {
        let base = normalize_name(name);
        assert_valid_group_folder(&base, &base)?;
        let is_taken = group_folder_exists_on_disk(&self.config.groups_dir(), &base)?
            || self.db.agent_group_by_folder(&base)?.is_some();
        if !is_taken {
            return Ok(base);
        }
        let folder = format!("{base}-{}", id::hex(&id::random_bytes::<4>()));
        assert_valid_group_folder(&folder, &base)?;
        Ok(folder)
    }

    /// ts: src/templates/create-agent.ts#createAgentFromTemplate
    ///
    /// Its scheduled tasks start paused.
    pub fn create_from_template(
        &self,
        template: &str,
        name: Option<&str>,
        zone: Option<&str>,
        provider: Option<&str>,
    ) -> Result<Stamped> {
        let dir = resolve(&self.config.templates_dir(), template)?;
        let read = Template::read(&dir)?;
        let zone = zone.filter(|zone| timezone::is_valid_timezone(zone));
        let tasks = read.prepared_tasks(&zone.map_or_else(|| self.config.timezone(), String::from))?;
        let own_name = || dir.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let name = name.map(String::from).or_else(|| read.agent_name.clone()).unwrap_or_else(own_name);
        let group = AgentGroup {
            id: format!("ag-{}", id::random_uuid()),
            folder: self.template_group_folder(&name)?,
            name,
            agent_provider: None,
            created_at: date::now_iso(),
        };
        self.db.create_agent_group(&group)?;
        let provider = provider.map_or_else(|| self.config.default_agent_provider(), str::to_lowercase);
        self.db.ensure_container_config(&group.id, &provider)?;
        if let Some(zone) = zone {
            self.db.set_container_config(&group.id, &[(ScalarColumn::Timezone, &zone)])?;
        }
        let folder = self.config.groups_dir().join(&group.folder);
        fs::create_dir_all(&folder)?;
        if let Some(instructions) = &read.instructions {
            write_persona(&folder, instructions)?;
        }
        for (file, content) in &read.context {
            let file = folder.join(file);
            fs::create_dir_all(file.parent().context("no folder")?)?;
            fs::write(file, content)?;
        }
        plugin::copy(&dir, &folder.join("plugins").join(&read.name))?;
        let data = folder.join("plugin-data").join(&read.name);
        fs::create_dir_all(&data)?;
        for sub in plugin::data_folders(&read.mcp_servers) {
            fs::create_dir_all(data.join(sub))?;
        }
        let servers = Value::Object(read.owned_servers());
        self.db.set_container_config_json(&group.id, JsonColumn::McpServers, &servers)?;
        for (skill, source) in &read.skills {
            plugin::copy(source, &self.group_skills(&group.id).join(skill))?;
        }
        for task in &tasks {
            self.create_task(&group.id, task, LiveTaskStatus::Paused, None, &Origin::default())?;
        }
        for notice in &read.notices {
            log::warn("Template reader notice", json!({"ref": template, "notice": notice}));
        }
        Ok(Stamped { group, report: read.notices })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A template with one of everything.
    pub(crate) fn write_template(dir: &Path) {
        let write = |path: &str, text: &str| {
            let file = dir.join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, text).unwrap();
        };
        write(
            "plugin.json",
            r#"{"$schema":"https://agent-plugins.org/schemas/1.0.0/plugin.schema.json","name":"sdr","x":1,
                "extensions":{"ai.nanoco.nanoclaw":{"agentName":" Sam "}}}"#,
        );
        write(
            "mcp.json",
            r#"{"$schema":"https://agent-plugins.org/schemas/1.0.0/mcp.schema.json","mcpServers":{
                "crm":{"type":"stdio","command":"npx","args":["crm"],"cwd":"${PLUGIN_DATA}/crm"},
                "old":{"type":"sse","url":"https://x.test"}}}"#,
        );
        write("skills/call/SKILL.md", "---\nname: call\ndescription: Calls\n---\nHi");
        write("skills/bad/SKILL.md", "Hi");
        write("ai.nanoco.nanoclaw/context/instructions.md", "Sell.\n\n");
        write("ai.nanoco.nanoclaw/context/docs/price.md", "9");
        write("ai.nanoco.nanoclaw/tasks/report.md", "---\nschedule: 0 9 * * 1\n---\nWrite it\n");
    }

    // verifies: src/templates/create-agent.ts#createAgentFromTemplate
    // verifies: src/templates/parse.ts#parseTemplate
    #[test]
    fn an_agent_gets_everything_in_its_template() {
        let host = crate::host::testing::host();
        write_template(&host.config.templates_dir().join("sales/sdr"));
        let Stamped { group, report } = host.create_from_template("sales/sdr", None, None, None).unwrap();
        assert_eq!((group.name.as_str(), group.folder.as_str()), ("Sam", "sam"));
        assert_eq!(
            report,
            [
                "plugin.json: unknown field \"x\" ignored",
                "skills/bad: skipped: SKILL.md is missing YAML frontmatter",
                "mcp.json: server \"old\" skipped: unsupported transport \"sse\"",
            ]
        );
        let folder = host.config.groups_dir().join("sam");
        assert_eq!(fs::read_to_string(folder.join("instructions.prepend.md")).unwrap(), "Sell.\n");
        assert!(folder.join("docs/price.md").exists() && folder.join("plugin-data/sdr/crm").exists());
        assert!(host.group_skills(&group.id).join("call/SKILL.md").exists());
        let config = host.db.container_config(&group.id).unwrap().unwrap();
        assert!(config.mcp_servers.contains(r#""plugin":"sdr","pluginRoot":""#), "{}", config.mcp_servers);
        assert_eq!(host.db.task_sessions(&group.id, false).unwrap().len(), 1);
    }
}
