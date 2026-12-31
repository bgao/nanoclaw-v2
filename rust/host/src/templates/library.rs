//! The public library of templates, a Git repository.
use super::plugin::{self, MANIFEST_FILE};
use super::{Template, is_ref, resolve};
use crate::host::Host;
use anyhow::{Context, Result, anyhow, bail, ensure};
use jsrt::{Value, json, string};
use nanoclaw_core::{id, log};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::process::Command;

const REPOSITORY: &str = "nanocoai/nanoclaw-templates";
const BRANCH: &str = "main";
/// What a template of the old format has.
const LEGACY_MARKER: &str = "context/instructions.md";

/// ts: src/templates/library.ts#LibraryTemplate
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub name: String,
    pub reference: String,
    pub description: String,
}

/// A folder that is removed at the end.
struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn scratch(parent: &Path, prefix: &str) -> Result<Scratch> {
    let folder = parent.join(format!("{prefix}{}", id::hex(&id::random_bytes::<6>())));
    std::os::unix::fs::DirBuilderExt::mode(&mut fs::DirBuilder::new(), 0o700).create(&folder)?;
    Ok(Scratch(folder))
}

/// ts: src/templates/library.ts#{cloneRegistry,cloneArgs}
///
/// A fresh copy of the library, without links or hooks, and its commit.
async fn clone_library() -> Result<(Scratch, String)> {
    let folder = scratch(&std::env::temp_dir(), "nanoclaw-tpl-")?;
    let git = || {
        let mut git = Command::new("git");
        git.env("GIT_TERMINAL_PROMPT", "0").env("GIT_LFS_SKIP_SMUDGE", "1").kill_on_drop(true);
        git
    };
    let mut clone = git();
    clone.args(["-c", "core.symlinks=false", "-c", "core.hooksPath=/dev/null", "clone", "--depth", "1", "--branch"]);
    clone.args([BRANCH, "--", &format!("https://github.com/{REPOSITORY}")]).arg(&folder.0);
    let done = tokio::time::timeout(Duration::from_secs(20), clone.output()).await;
    let problem = match done {
        Ok(Ok(output)) if output.status.success() => None,
        Ok(Ok(output)) => {
            let text = String::from_utf8_lossy(&output.stderr);
            Some(text.trim().lines().last().unwrap_or_default().to_string())
        }
        Ok(Err(error)) => Some(error.to_string()),
        Err(_) => Some("timed out".into()),
    };
    if let Some(detail) = problem {
        log::warn("Template library clone failed", json!({"detail": detail}));
        bail!("Could not clone the template library");
    }
    let commit = git().arg("-C").arg(&folder.0).args(["rev-parse", "HEAD"]).output().await?;
    Ok((folder, String::from_utf8_lossy(&commit.stdout).trim().into()))
}

/// ts: src/templates/library.ts#listTemplatesFromDir
///
/// The templates in a folder: what to call them, and their names.
pub fn list(folder: &Path) -> Result<Vec<(String, String)>> {
    let (mut found, mut legacy) = (BTreeSet::new(), Vec::new());
    if folder.exists() {
        find(folder, "", &mut found, &mut legacy)?;
    }
    legacy.retain(|name: &String| {
        !found.contains(".") && !found.iter().any(|known| name == known || name.starts_with(&format!("{known}/")))
    });
    if !legacy.is_empty() {
        bail!(
            "Templates predate the plugin format (no {MANIFEST_FILE}): {}. Re-fetch the template library (and update \
             NanoClaw if fetching does not help).",
            legacy.join(", ")
        );
    }
    let name_of = |reference: String| {
        let name = match reference.as_str() {
            "." => folder.file_name().unwrap_or_default().to_string_lossy().into_owned(),
            _ => reference.rsplit('/').next().unwrap_or_default().into(),
        };
        (reference, name)
    };
    let mut found: Vec<_> = found.into_iter().map(name_of).collect();
    found.sort_by(|a, b| string::compare(&a.0, &b.0));
    Ok(found)
}
fn find(root: &Path, folder: &str, found: &mut BTreeSet<String>, legacy: &mut Vec<String>) -> Result<()> {
    let here = root.join(folder);
    let name = if folder.is_empty() { "." } else { folder };
    if here.join(MANIFEST_FILE).symlink_metadata().is_ok() {
        found.insert(name.into());
    }
    if here.join(LEGACY_MARKER).symlink_metadata().is_ok() {
        legacy.push(name.into());
    }
    for entry in fs::read_dir(here)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if entry.file_type()?.is_dir() && !name.starts_with('.') {
            let path = if folder.is_empty() { name } else { format!("{folder}/{name}") };
            find(root, &path, found, legacy)?;
        }
    }
    Ok(())
}

/// ts: src/templates/library.ts#templateDescription
pub fn description(base: &Path, name: &str) -> Option<String> {
    let file = resolve(base, name).ok()?.join(MANIFEST_FILE);
    if !fs::symlink_metadata(&file).ok()?.is_file() {
        return None;
    }
    let raw = serde_json::from_slice(&fs::read(file).ok()?).ok()?;
    plugin::parse_manifest(&raw, &mut vec![]).ok()?.description
}

/// ts: src/templates/library.ts#fetchTemplateIndex
pub async fn fetch_index() -> Result<Vec<Entry>> {
    let url = format!("https://raw.githubusercontent.com/{REPOSITORY}/{BRANCH}/index.json");
    let request = reqwest::Client::new().get(url).timeout(Duration::from_secs(10));
    let answer = request.send().await.ok().context("Could not reach the template library")?;
    let status = answer.status();
    ensure!(status.is_success(), "Could not fetch the template library index (HTTP {})", status.as_u16());
    parse_index(&answer.json().await?)
}

/// ts: src/templates/library.ts#parseTemplateIndex
pub fn parse_index(raw: &Value) -> Result<Vec<Entry>> {
    let categories = match &raw["categories"] {
        Value::Object(categories) => categories.values().cloned().collect(),
        Value::Array(categories) => categories.clone(),
        _ => vec![],
    };
    if raw["schema"].as_f64() != Some(1.0) || !(raw["categories"].is_object() || raw["categories"].is_array()) {
        bail!("The template library index has a format this NanoClaw does not read; update NanoClaw");
    }
    let entries = categories.into_iter().flat_map(|category| match category {
        Value::Array(entries) => entries,
        entry => vec![entry],
    });
    let read = |entry: Value| {
        let text = |key: &str| entry[key].as_str().map(String::from);
        Some(Entry {
            reference: text("ref").filter(|reference| is_ref(reference))?,
            name: text("name")?,
            description: text("description").unwrap_or_default(),
        })
    };
    let mut entries: Vec<Entry> = entries.filter_map(read).collect();
    entries.sort_by(|a, b| string::compare(&a.reference, &b.reference));
    Ok(entries)
}

impl Host {
    /// ts: src/templates/library.ts#ensureTemplateLocal
    ///
    /// Fetch a template from the library if it is not here yet. The commit it is from, if it did.
    pub async fn ensure_template(&self, name: &str) -> Result<Option<String>> {
        ensure!(is_ref(name), "Invalid template ref: \"{name}\"");
        let dest = self.config.templates_dir().join(name);
        if dest.exists() {
            if !dest.join(MANIFEST_FILE).exists() {
                bail!(
                    "templates/{name} exists but is not a template (no {MANIFEST_FILE}); remove it to fetch \"{name}\""
                );
            }
            return Ok(None);
        }
        let (library, commit) = clone_library().await?;
        install(&library.0, name, &dest)?;
        Ok(Some(commit))
    }
}

/// Copy a template out of the library, if it is a good one.
fn install(library: &Path, name: &str, dest: &Path) -> Result<()> {
    ensure!(library.join(name).join(MANIFEST_FILE).exists(), "\"{name}\" is not in the template library");
    let source = resolve(library, name)?;
    if !source.canonicalize()?.starts_with(library.canonicalize()?) {
        bail!("Template \"{name}\" leaves the template library");
    }
    let parent = dest.parent().context("no folder")?;
    fs::create_dir_all(parent)?;
    let last = dest.file_name().unwrap_or_default().to_string_lossy();
    let staging = scratch(parent, &format!(".{last}.fetch-"))?;
    plugin::copy(&source, &staging.0)?;
    Template::read(&staging.0)?;
    match fs::rename(&staging.0, dest) {
        // Someone else was faster.
        Err(_) if dest.exists() => Ok(()),
        renamed => renamed.map_err(|error| anyhow!(error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // verifies: src/templates/library.ts#{ensureTemplateLocal,listTemplatesFromDir,parseTemplateIndex}
    #[test]
    fn a_library_template_is_installed_and_listed() {
        let root = scratch(&std::env::temp_dir(), "nanoclaw-library-test-").unwrap();
        let (library, local) = (root.0.join("library"), root.0.join("templates"));
        super::super::tests::write_template(&library.join("sales/sdr"));
        install(&library, "sales/sdr", &local.join("sales/sdr")).unwrap();
        assert!(install(&library, "sales/none", &local.join("sales/none")).is_err());
        assert_eq!(list(&local).unwrap(), [("sales/sdr".to_string(), "sdr".to_string())]);
        fs::create_dir_all(local.join("old/context")).unwrap();
        fs::write(local.join("old/context/instructions.md"), "").unwrap();
        assert!(list(&local).unwrap_err().to_string().contains("(no plugin.json): old."));
        let index = json!({"schema": 1, "categories": {"b": [{"ref": "b/x", "name": "X"}, {"ref": "../y", "name": "Y"}],
            "a": [{"ref": "a/z", "name": "Z", "description": "Zed"}]}});
        let names: Vec<String> = parse_index(&index).unwrap().into_iter().map(|entry| entry.reference).collect();
        assert_eq!(names, ["a/z", "b/x"]);
    }
}
