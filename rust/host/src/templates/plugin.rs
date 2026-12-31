//! Agent plugins, the format of a template: a folder with a `plugin.json`.
use crate::self_mod::{is_secret, is_secret_name};
use anyhow::{Context, Result, anyhow, bail, ensure};
use jsrt::regex::{self, Regex};
use jsrt::{Map, Value, json, string};
use nanoclaw_core::mcp_server;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

pub const MANIFEST_FILE: &str = "plugin.json";
const MAX_FILES: usize = 2000;
const MAX_TOTAL_BYTES: u64 = 50 * 1024 * 1024;
const MAX_DEPTH: usize = 16;

/// ts: src/templates/plugin-dir.ts#walkPluginDir
///
/// Every file in the folder, as `folder/name`. Fails when it has links, or too much in it.
pub fn files(root: &Path) -> Result<Vec<String>> {
    ensure!(fs::symlink_metadata(root)?.is_dir(), "Plugin rejected: the plugin root must be a regular directory");
    let mut found = Vec::new();
    let (mut count, mut bytes) = (0, 0);
    visit(root, "", 1, &mut found, &mut count, &mut bytes)?;
    Ok(found)
}
fn visit(
    root: &Path,
    folder: &str,
    depth: usize,
    found: &mut Vec<String>,
    count: &mut usize,
    bytes: &mut u64,
) -> Result<()> {
    for entry in fs::read_dir(root.join(folder))? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.contains('\\') {
            let shown = if folder.is_empty() { "." } else { folder };
            bail!("Plugin rejected: entry name \"{name}\" in {shown} is not allowed");
        }
        let path = if folder.is_empty() { name } else { format!("{folder}/{name}") };
        let info = entry.metadata()?;
        if info.is_symlink() {
            bail!("Plugin rejected: \"{path}\" is a symlink (symlinks are not allowed in plugins)");
        }
        if depth > MAX_DEPTH {
            bail!("Plugin rejected: \"{path}\" exceeds the maximum nesting depth of {MAX_DEPTH}");
        }
        *count += 1;
        ensure!(*count <= MAX_FILES, "Plugin rejected: more than {MAX_FILES} entries");
        if info.is_dir() {
            visit(root, &path, depth + 1, found, count, bytes)?;
            continue;
        }
        ensure!(info.is_file(), "Plugin rejected: \"{path}\" is not a regular file or directory");
        *bytes += info.len();
        ensure!(*bytes <= MAX_TOTAL_BYTES, "Plugin rejected: total size exceeds {MAX_TOTAL_BYTES} bytes");
        found.push(path);
    }
    Ok(())
}

/// ts: src/templates/plugin-dir.ts#copyPluginDir
///
/// Replace `dest` with a copy of the plugin, or of a folder in it.
pub fn copy(source: &Path, dest: &Path) -> Result<()> {
    let files = files(source)?;
    if fs::symlink_metadata(dest).is_ok_and(|info| !info.is_dir()) {
        fs::remove_file(dest)?;
    } else if dest.exists() {
        fs::remove_dir_all(dest)?;
    }
    fs::create_dir_all(dest)?;
    for file in files {
        let (from, to) = (source.join(&file), dest.join(&file));
        fs::create_dir_all(to.parent().context("no folder")?)?;
        fs::copy(&from, &to)?;
        fs::set_permissions(&to, PermissionsExt::from_mode(fs::metadata(&from)?.permissions().mode() & 0o777))?;
    }
    Ok(())
}

/// ts: src/templates/manifest.ts#PluginSpec
///
/// A version of the format.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Spec {
    V1_0,
    V1_1,
}
impl Spec {
    const ALL: [Self; 2] = [Self::V1_0, Self::V1_1];
    /// ts: src/templates/manifest.ts#schemaUrl
    fn schema(self, file: &str) -> String {
        let version = if self == Self::V1_0 { "1.0.0" } else { "1.1.0" };
        format!("https://agent-plugins.org/schemas/{version}/{file}.schema.json")
    }
}

#[derive(Clone, Debug)]
pub struct Manifest {
    pub spec: Spec,
    pub name: String,
    pub description: Option<String>,
    pub extensions: Map<String, Value>,
}

/// ts: src/templates/manifest.ts#isValidPluginName
fn is_valid_name(name: &str) -> bool {
    static NAME: LazyLock<Regex> = LazyLock::new(|| regex::literal(r"^[a-z0-9](?:[a-z0-9.-]*[a-z0-9])?$", ""));
    name.len() <= 64 && regex::test(&NAME, name) && !name.contains("--") && !name.contains("..")
}

/// ts: src/templates/manifest.ts#isExtensionData
fn is_extension_data(value: &Value) -> bool {
    value.as_object().is_some_and(|fields| fields.values().all(Value::is_object))
}

/// ts: src/templates/manifest.ts#parsePluginManifest
///
/// What was ignored goes to `notices`.
pub fn parse_manifest(raw: &Value, notices: &mut Vec<String>) -> Result<Manifest> {
    let fields = raw.as_object().context("plugin.json must be a JSON object")?;
    let Some(spec) = Spec::ALL.into_iter().find(|spec| raw["$schema"] == spec.schema("plugin").as_str()) else {
        let accepted = Spec::ALL.map(|spec| format!("\"{}\"", spec.schema("plugin")));
        bail!("plugin.json $schema must be {}", accepted.join(" or "));
    };
    let mut texts = vec!["version", "description", "homepage", "repository", "license"];
    if spec == Spec::V1_1 {
        texts.extend(["displayName", "privacyPolicyUrl", "termsOfServiceUrl"]);
    }
    let name = raw["name"].as_str().filter(|name| is_valid_name(name)).context(
        "plugin.json name must be 1-64 chars of lowercase alphanumerics, hyphens, and periods, \
         starting and ending alphanumeric, with no \"--\" or \"..\" runs",
    )?;
    for field in &texts {
        ensure!(fields.get(*field).is_none_or(Value::is_string), "plugin.json {field} must be a string");
    }
    if let Some(keywords) = fields.get("keywords") {
        let is_valid = keywords.as_array().is_some_and(|keywords| keywords.iter().all(Value::is_string));
        ensure!(is_valid, "plugin.json keywords must be an array of strings");
    }
    if let Some(author) = fields.get("author") {
        for (key, value) in author.as_object().context("plugin.json author must be an object")? {
            let is_known = ["name", "email", "url"].contains(&key.as_str());
            ensure!(is_known, "plugin.json author has unknown field \"{key}\"");
            ensure!(value.is_string(), "plugin.json author.{key} must be a string");
        }
    }
    let mut extensions = Map::new();
    if let Some(given) = fields.get("extensions") {
        if spec == Spec::V1_1 && !is_extension_data(given) {
            bail!("plugin.json extensions must be an object whose values are objects");
        }
        match given.as_object() {
            Some(given) => extensions = given.clone(),
            None => notices.push("plugin.json: extensions is not an object; ignored".into()),
        }
    }
    texts.extend(["$schema", "name", "author", "keywords", "extensions"]);
    for key in fields.keys().filter(|key| !texts.contains(&key.as_str())) {
        notices.push(format!("plugin.json: unknown field \"{key}\" ignored"));
    }
    let description = raw["description"].as_str().map(String::from);
    Ok(Manifest { spec, name: name.into(), description, extensions })
}

/// ts: src/templates/skills.ts#readPluginSkills
///
/// The plugin's skills: their names and folders.
pub fn skills(plugin: &Path, notices: &mut Vec<String>) -> Result<Vec<(String, PathBuf)>> {
    let folder = plugin.join("skills");
    if !folder.exists() {
        return Ok(vec![]);
    }
    if !fs::symlink_metadata(&folder)?.is_dir() {
        notices.push("skills: not a directory; skills component skipped".into());
        return Ok(vec![]);
    }
    let mut names: Vec<(String, fs::FileType)> = Vec::new();
    for entry in fs::read_dir(&folder)? {
        let entry = entry?;
        names.push((entry.file_name().to_string_lossy().into_owned(), entry.file_type()?));
    }
    names.sort_by(|a, b| string::compare(&a.0, &b.0));
    let mut skills = Vec::new();
    for (name, kind) in names {
        if kind.is_symlink() {
            notices.push(format!("skills/{name}: skipped: symlinks are not allowed in plugins"));
        } else if kind.is_dir() {
            match check_skill(&folder.join(&name)) {
                Ok(()) => skills.push((name.clone(), folder.join(name))),
                Err(problem) => notices.push(format!("skills/{name}: skipped: {problem}")),
            }
        }
    }
    Ok(skills)
}

fn check_skill(folder: &Path) -> Result<()> {
    let file = folder.join("SKILL.md");
    ensure!(file.exists(), "no SKILL.md");
    ensure!(fs::symlink_metadata(&file)?.is_file(), "SKILL.md is not a regular file");
    let (metadata, _) = match front_matter(&String::from_utf8_lossy(&fs::read(&file)?)) {
        Ok(parts) => parts,
        Err(FrontMatterError::Missing) => bail!("SKILL.md is missing YAML frontmatter"),
        Err(FrontMatterError::Open) => bail!("SKILL.md frontmatter is missing the closing ---"),
        Err(FrontMatterError::Yaml(_)) => bail!("SKILL.md frontmatter is not valid YAML"),
    };
    ensure!(metadata.is_object(), "SKILL.md frontmatter must be a YAML mapping");
    for field in ["name", "description"] {
        let is_given = metadata[field].as_str().is_some_and(|value| !string::trim(value).is_empty());
        ensure!(is_given, "SKILL.md frontmatter is missing \"{field}\"");
    }
    Ok(())
}

pub enum FrontMatterError {
    Missing,
    Open,
    Yaml(String),
}
/// A file's YAML front matter, and the text below it.
pub fn front_matter(text: &str) -> Result<(Value, String), FrontMatterError> {
    let lines: Vec<&str> = text.split('\n').map(|line| line.strip_suffix('\r').unwrap_or(line)).collect();
    if lines[0] != "---" {
        return Err(FrontMatterError::Missing);
    }
    let end = lines.iter().skip(1).position(|line| *line == "---").ok_or(FrontMatterError::Open)? + 1;
    let metadata = serde_yaml_ng::from_str(&lines[1..end].join("\n"));
    let metadata = metadata.map_err(|error| FrontMatterError::Yaml(error.to_string()))?;
    Ok((metadata, lines[end + 1..].join("\n")))
}

/// What a plugin has in place of a secret.
const PLACEHOLDER: &str = "placeholder";

/// ts: src/templates/mcp.ts#readPluginMcp
///
/// The servers in the plugin's `mcp.json`.
pub fn mcp_servers(plugin: &Path, spec: Spec, notices: &mut Vec<String>) -> Result<Map<String, Value>> {
    if plugin.join(".mcp.json").exists() {
        notices.push(".mcp.json: ignored (legacy name); rename it to mcp.json".into());
    }
    let file = plugin.join("mcp.json");
    if !file.exists() {
        return Ok(Map::new());
    }
    let entries = match read_servers(&fs::read(&file)?, spec) {
        Ok(entries) => entries,
        Err(problem) => {
            notices.push(format!("mcp.json: {problem}; MCP component skipped"));
            return Ok(Map::new());
        }
    };
    let mut servers = Map::new();
    for (name, entry) in entries {
        match read_server(&name, &entry, spec) {
            Err(problem) => notices.push(format!("mcp.json: server \"{name}\" skipped: {problem}")),
            Ok(server) => {
                let (kind, values) = match server.get("headers") {
                    Some(headers) => ("header", Some(headers)),
                    None => ("env", server.get("env")),
                };
                check_secrets(&name, kind, values, notices)
                    .map_err(|error| anyhow!("mcp.json server \"{name}\": {error}"))?;
                servers.insert(name, Value::Object(server));
            }
        }
    }
    Ok(servers)
}

fn read_servers(text: &[u8], spec: Spec) -> Result<Map<String, Value>> {
    let raw: Value = serde_json::from_slice(text).ok().context("not valid JSON")?;
    let fields = raw.as_object().context("not a JSON object")?;
    let expected = spec.schema("mcp");
    ensure!(raw["$schema"] == expected.as_str(), "$schema must be \"{expected}\" to match plugin.json");
    if let Some(key) = fields.keys().find(|key| !["$schema", "mcpServers"].contains(&key.as_str())) {
        bail!("allows exactly $schema and mcpServers (found \"{key}\")");
    }
    raw["mcpServers"].as_object().cloned().context("mcpServers must be an object")
}

/// ts: src/templates/mcp.ts#readServerEntry
fn read_server(name: &str, entry: &Value, spec: Spec) -> Result<Map<String, Value>> {
    mcp_server::validate_name(name)?;
    let fields = entry.as_object().context("not an object")?;
    let allowed: &[&str] = match entry["type"].as_str() {
        Some("stdio") => &["type", "command", "args", "env", "cwd"],
        Some("streamable-http") => &["type", "url", "headers"],
        Some("sse") => bail!("unsupported transport \"sse\""),
        _ => bail!("type must be \"stdio\" or \"streamable-http\""),
    };
    for (key, value) in fields {
        if key == "extensions" && spec == Spec::V1_1 {
            ensure!(is_extension_data(value), "extensions must be an object whose values are objects");
        } else {
            ensure!(allowed.contains(&key.as_str()), "unknown field \"{key}\"");
        }
    }
    let mut fields = fields.clone();
    if entry["type"] == "streamable-http" {
        fields.insert("type".into(), json!("http"));
    }
    let server = mcp_server::parse(&fields)?;
    if let Some(url) = server.get("url").and_then(Value::as_str) {
        let url = url::Url::parse(url)?;
        let host = url.host_str().unwrap_or_default();
        let is_ours = ["host.docker.internal", "gateway.docker.internal", "172.17.0.1"].contains(&host);
        ensure!(!is_ours, "URL host \"{host}\" reaches the container host; not allowed");
        return Ok(server);
    }
    let command = server.get("command").and_then(Value::as_str).unwrap_or_default();
    ensure!(!command.contains(string::is_space), "command must be a single token (no shell strings)");
    ensure!(!command.contains("${"), "command does not support ${{PLUGIN_ROOT}}/${{PLUGIN_DATA}} expansion");
    if let Some(path) = command.strip_prefix("./") {
        ensure!(!path.split('/').any(|part| part.is_empty() || part == ".."), "command escapes the plugin root");
    } else if command.contains(['/', '\\']) {
        bail!("command must be a bare executable name or a ./-relative path");
    }
    for key in server.get("env").and_then(Value::as_object).into_iter().flat_map(Map::keys) {
        let is_ours = ["PLUGIN_ROOT", "PLUGIN_DATA"].contains(&key.as_str());
        ensure!(!is_ours, "env must not define \"{key}\" (the client always sets it)");
    }
    Ok(server)
}

/// ts: src/templates/mcp.ts#lintSecrets
///
/// Refuse a plugin that comes with a real secret.
fn check_secrets(server: &str, kind: &str, values: Option<&Value>, notices: &mut Vec<String>) -> Result<()> {
    static SCHEME: LazyLock<Regex> = LazyLock::new(|| regex::literal(r"^(Bearer|Token|Basic)\s+", "i"));
    for (key, value) in values.and_then(Value::as_object).into_iter().flatten() {
        let value = value.as_str().unwrap_or_default();
        if value == PLACEHOLDER {
            continue;
        }
        if is_secret(&regex::replace_all(&SCHEME, value, |_| String::new())) {
            bail!(
                "{kind} \"{key}\" looks like a real credential; ship the literal \"{PLACEHOLDER}\" instead \
                 (operators supply real values after stamping)"
            );
        }
        if is_secret_name(key) {
            notices.push(format!(
                "mcp.json: server \"{server}\" {kind} \"{key}\" has a non-\"{PLACEHOLDER}\" value; if it is a \
                 credential, use the placeholder convention"
            ));
        }
    }
    Ok(())
}

/// ts: src/templates/mcp.ts#pluginDataCwdSubpaths
///
/// The folders in the plugin's data folder that its servers start in.
pub fn data_folders(servers: &Map<String, Value>) -> Vec<&str> {
    let starts = servers.values().filter_map(|server| server["cwd"].as_str());
    starts.filter_map(|folder| folder.strip_prefix("${PLUGIN_DATA}/")).collect()
}
