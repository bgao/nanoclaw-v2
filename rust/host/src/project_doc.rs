//! The document an agent starts with: its persona, how NanoClaw works, and what its tools need it
//! to know, in one file.
use crate::container_config::valid_mcp_servers;
use crate::db::agent_groups::AgentGroup;
use crate::group_files::read_persona;
use crate::host::Host;
use anyhow::Result;
use jsrt::{Value, json, string};
use nanoclaw_core::{id, log};
use std::path::Path;

/// ts: src/project-doc-compose.ts#DEFAULT_PROJECT_DOC
pub const FILE_NAME: &str = "CLAUDE.md";
/// Claude Code reads no more than this.
const MAX_BYTES: usize = 4 * 1024 * 1024;
/// ts: src/project-doc-compose.ts#BASE_INSTRUCTIONS_PATH
pub const BASE_INSTRUCTIONS: &str = "container/CLAUDE.md";
/// ts: src/project-doc-compose.ts#MEMORY_NOTE_PLACEHOLDER
///
/// Where other providers get a note about their memory files. Claude needs none.
const MEMORY_NOTE: &str = "\n\n{{provider-memory-note}}";
const HEADER: &str =
    "<!-- Composed at spawn - do not edit. Standing instructions: instructions.prepend.md. Memory: memory/. -->";
/// These explain `ncl`, which not every agent may use.
const NEED_NCL: &[&str] = &["cli", "scheduling"];

struct Section {
    name: String,
    body: String,
    /// Whether it can go when the document is too long.
    is_optional: bool,
}

impl Section {
    fn render(&self) -> String {
        format!("# {}\n\n{}", self.name, self.body)
    }
}

/// The names in a folder, sorted. None when there is no folder.
fn names_in(folder: &Path) -> Result<Vec<String>> {
    if !folder.exists() {
        return Ok(vec![]);
    }
    let names = std::fs::read_dir(folder)?.map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()));
    let mut names = names.collect::<Result<Vec<_>>>()?;
    names.sort();
    Ok(names)
}

/// The document. The largest optional sections go until it fits.
fn compose(mut sections: Vec<Section>, max_bytes: usize, group_name: &str) -> String {
    let mut dropped: Vec<String> = Vec::new();
    loop {
        let mut parts = vec![HEADER.to_string()];
        parts.extend(sections.iter().map(Section::render));
        if !dropped.is_empty() {
            parts.push(format!(
                "# Omitted for size\n\nThese instruction sections were omitted to fit the project-document size cap: \
                 {}. Their tools still work; consult each tool's own description.",
                dropped.join(", ")
            ));
        }
        let content = parts.join("\n\n") + "\n";
        let mut largest: Option<(usize, usize)> = None;
        for (at, section) in sections.iter().enumerate().filter(|(_, section)| section.is_optional) {
            let size = section.render().len();
            if largest.is_none_or(|(_, most)| size > most) {
                largest = Some((at, size));
            }
        }
        if let Some((at, _)) = largest.filter(|_| content.len() > max_bytes) {
            dropped.push(sections.remove(at).name);
            continue;
        }
        let sizes: Vec<Value> =
            sections.iter().map(|part| json!({"section": part.name, "bytes": part.render().len()})).collect();
        let mut fields = json!({"file": FILE_NAME, "group": group_name, "bytes": content.len(),
            "maxBytes": max_bytes, "sections": sizes});
        if !dropped.is_empty() {
            fields["dropped"] = json!(dropped);
            log::error("Project document exceeded its size cap — dropped the largest instruction sections", fields);
        } else if content.len() >= max_bytes - max_bytes.div_ceil(8) {
            log::warn("Project document is near its size cap", fields);
        }
        return content;
    }
}

impl Host {
    /// ts: src/project-doc-compose.ts#composeGroupProjectDoc
    pub fn write_project_doc(&self, group: &AgentGroup, folder: &Path, skills: &[String]) -> Result<()> {
        std::fs::create_dir_all(folder)?;
        let config = self.db.container_config(&group.id)?;
        let mut sections = Vec::new();
        let mut push = |name: String, body: &str, is_optional: bool| {
            let body = string::trim(body);
            if !body.is_empty() {
                sections.push(Section { name, body: body.into(), is_optional });
            }
        };
        if let Some(persona) = read_persona(folder) {
            push("Persona".into(), &persona, false);
        }
        let base = self.config.root().join(BASE_INSTRUCTIONS);
        if base.exists() {
            let text = std::fs::read_to_string(&base)?.replacen(MEMORY_NOTE, "", 1);
            push("NanoClaw Runtime Contract".into(), &text, false);
        } else {
            let fields = json!({"file": FILE_NAME, "group": group.name, "baseDoc": base.to_string_lossy()});
            log::warn("Project document composed without its base document", fields);
        }
        let has_ncl = config.as_ref().is_none_or(|config| config.cli_scope != "disabled");
        let modules = self.config.root().join("container/agent-runner/src/mcp-tools");
        for file in names_in(&modules)? {
            let Some(name) = file.strip_suffix(".instructions.md").filter(|name| !name.is_empty()) else { continue };
            if has_ncl || !NEED_NCL.contains(&name) {
                push(format!("NanoClaw Module: {name}"), &std::fs::read_to_string(modules.join(&file))?, true);
            }
        }
        let shared = self.config.root().join("container/skills");
        for name in names_in(&shared)? {
            let instructions = shared.join(&name).join("instructions.md");
            if skills.contains(&name) && instructions.exists() {
                push(format!("NanoClaw Skill: {name}"), &std::fs::read_to_string(instructions)?, true);
            }
        }
        if let Some(config) = &config {
            for (name, server) in valid_mcp_servers(&serde_json::from_str(&config.mcp_servers)?, &group.name) {
                push(format!("MCP Server: {name}"), server["instructions"].as_str().unwrap_or_default(), true);
            }
        }
        let content = compose(sections, MAX_BYTES, &group.name);
        // A container that is starting must not see half of it.
        let draft = folder.join(format!("{FILE_NAME}.tmp-{}", id::random_uuid()));
        let written = std::fs::write(&draft, content).and_then(|()| std::fs::rename(&draft, folder.join(FILE_NAME)));
        if written.is_err() {
            let _ = std::fs::remove_file(&draft);
        }
        Ok(written?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // verifies: src/project-doc-compose.ts#composeGroupProjectDoc
    #[test]
    fn the_largest_optional_sections_go_first() {
        let section =
            |name: &str, size: usize, is_optional| Section { name: name.into(), body: "x".repeat(size), is_optional };
        let sections = vec![section("core", 900, false), section("small", 100, true), section("large", 500, true)];
        let doc = compose(sections, 1500, "g");
        assert!(doc.contains("# core") && doc.contains("# small") && !doc.contains("# large"));
        assert!(doc.contains("size cap: large. Their tools"));
    }
}
