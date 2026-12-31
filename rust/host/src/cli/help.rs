//! Help texts for `ncl`.
use super::Args;
use super::guard::GROUP_RESOURCES;
use super::resource::{Column, Resource, Verb};
use super::resources::RESOURCES;
use anyhow::{Context, Result};
use jsrt::string::pad_end;
use nanoclaw_core::cli::{flag_name, indent, summary_line};

/// ts: src/cli/help-render.ts#flagLine
fn flag_line(column: &Column, description: &str, mut tags: Vec<String>) -> String {
    if let Some(default) = column.default() {
        tags.push(format!("default: {}", jsrt::json::to_text(&default)));
    }
    if !column.choices.is_empty() {
        tags.push(format!("values: {}", column.choices.join(" | ")));
    }
    let tags = if tags.is_empty() { String::new() } else { format!(" ({})", tags.join(", ")) };
    format!("  {} {description}{tags}", pad_end(&flag_name(column.name), 28, ' '))
}

/// ts: src/cli/help-render.ts#renderVerbHelp
///
/// How to use one verb. `None` if there is no such verb.
pub fn verb_help(resource: &Resource, verb: &str) -> Option<String> {
    let Resource { name, plural, .. } = resource;
    let (access, is_with_id, summary, flags, examples): (_, _, _, Vec<Column>, &[&str]);
    if let Some(operation) = resource.operations.iter().find(|operation| operation.verb == verb) {
        access = operation.access;
        is_with_id = false;
        summary = operation.description.to_string();
        flags = operation.args.unwrap_or_default().to_vec();
        examples = operation.examples;
    } else {
        let verb = Verb::ALL.into_iter().find(|generic| generic.as_str() == verb)?;
        access = resource.generic_access(verb)?;
        is_with_id = matches!(verb, Verb::Get | Verb::Update | Verb::Delete);
        examples = &[];
        let only = |wanted: fn(&Column) -> bool| resource.columns.iter().filter(|c| wanted(c)).copied().collect();
        (summary, flags) = match verb {
            Verb::List => {
                let mut flags: Vec<Column> = only(|column| !column.is_generated);
                flags.iter_mut().for_each(|column| column.is_required = false);
                flags.push(Column::number("limit", "Max rows returned.").or_number(200));
                (format!("List {plural}. Flags below act as equality filters."), flags)
            }
            Verb::Get => (format!("Get a {name} by ID."), vec![]),
            Verb::Create => (format!("Create a new {name}."), only(|column| !column.is_generated)),
            Verb::Update => (
                format!("Update a {name} by ID. Provide at least one updatable flag."),
                only(|column| column.is_updatable),
            ),
            Verb::Delete => (format!("Delete a {name} by ID."), vec![]),
        };
    }
    let id = if is_with_id { " <id>" } else { "" };
    let mut lines = vec![format!("ncl {plural} {verb}{id}{}", access.tag()), String::new(), summary];
    if !flags.is_empty() {
        lines.extend([String::new(), "Flags:".into()]);
        for flag in &flags {
            let required = flag.is_required.then(|| "required".to_string());
            lines.push(flag_line(flag, summary_line(flag.description), required.into_iter().collect()));
        }
    }
    if !examples.is_empty() {
        lines.extend([String::new(), "Examples:".into()]);
        lines.extend(examples.iter().map(|example| indent(example, "  ")));
    }
    Some(lines.join("\n"))
}

/// ts: src/cli/commands/help.ts#registerResourceHelpCommands
///
/// `is_scoped` is for an agent that can only see its own group.
pub fn resource_help(resource: &Resource, args: &Args, own_group: Option<&str>, is_scoped: bool) -> Result<String> {
    let plural = resource.plural;
    // The dispatcher may have put the agent's own group there.
    let verb = args.text("id").filter(|id| Some(id.as_str()) != own_group);
    if let Some(verb) = verb {
        return verb_help(resource, &verb)
            .with_context(|| format!("no verb \"{verb}\" on {plural} — run `ncl {plural} help`"));
    }
    let mut lines = vec![format!("{plural}: {}", resource.description)];
    if is_scoped && GROUP_RESOURCES.contains(&plural) {
        let note = "Note: --id and group args are auto-filled to your agent group. You do not need to pass them.";
        lines.extend([String::new(), note.into()]);
    }
    lines.extend([String::new(), "Verbs:".into()]);
    let id = if is_scoped && ["groups", "destinations"].contains(&plural) { "" } else { " <id>" };
    for verb in Verb::ALL {
        if let Some(access) = resource.generic_access(verb) {
            let id = if matches!(verb, Verb::List | Verb::Create) { "" } else { id };
            lines.push(format!("  {}{id}{}", verb.as_str(), access.tag()));
        }
    }
    for operation in resource.operations {
        let summary = summary_line(operation.description);
        lines.push(format!("  {}{} — {summary}", operation.verb, operation.access.tag()));
    }
    lines.push(String::new());
    lines.push(format!("Run `ncl {plural} help <verb>` (or add --help to any command) for flags and examples."));
    lines.extend([String::new(), "Fields:".into()]);
    for column in resource.columns {
        let is_filled_in = is_scoped && ["id", "agent_group_id", "group"].contains(&column.name);
        let tags = [
            (is_filled_in, "auto-filled"),
            (column.is_generated, "auto"),
            (column.is_required, "required"),
            (column.is_updatable, "updatable"),
        ];
        let tags = tags.into_iter().filter(|(is_so, _)| *is_so).map(|(_, tag)| tag.to_string()).collect();
        lines.push(flag_line(column, column.description, tags));
    }
    Ok(lines.join("\n"))
}

pub const HELP: &str = "List available resources and commands.";

/// Everything there is.
pub fn overview(is_scoped: bool) -> String {
    let mut lines = Vec::new();
    if is_scoped {
        lines.push("CLI scope: group (--id and group args are auto-filled to your agent group)".to_string());
        lines.push(String::new());
    }
    lines.push("Resources:".into());
    for resource in RESOURCES.iter().filter(|resource| !is_scoped || GROUP_RESOURCES.contains(&resource.plural)) {
        lines.push(format!("  {} {}", pad_end(resource.plural, 20, ' '), resource.description));
        lines.push(format!("  {} verbs: {}", pad_end("", 20, ' '), resource.verbs().join(", ")));
    }
    lines.extend([String::new(), "Commands:".into()]);
    lines.push(format!("  {} {HELP}", pad_end("help", 20, ' ')));
    lines.extend([String::new(), "Run `ncl <resource> help` for detailed field information.".into()]);
    lines.join("\n")
}
