//! Pure renderers for command help.
use jsrt::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColumnType {
    String,
    Number,
    Boolean,
    Json,
}

/// One column of a resource, or one flag of a verb.
#[derive(Clone, Debug)]
pub struct ColumnDef {
    pub name: &'static str,
    pub kind: ColumnType,
    pub description: &'static str,
    /// Auto-set on create, not user-provided.
    pub generated: bool,
    /// Must be provided on create (ignored if generated).
    pub required: bool,
    /// Can be changed via update.
    pub updatable: bool,
    /// Default value on create when not provided.
    pub default: Option<Value>,
    /// Default to another column's resolved value on create when not provided.
    pub default_from: Option<&'static str>,
    /// Allowed values (shown in help).
    pub values: &'static [&'static str],
}

/// ts: src/cli/help-render.ts#flagName
pub fn flag_name(column: &str) -> String {
    format!("--{}", column.replace('_', "-"))
}

/// ts: src/cli/help-render.ts#summaryLine
///
/// First line of a possibly multi-paragraph description.
pub fn summary_line(description: &str) -> &str {
    description.split('\n').next().unwrap_or("")
}

/// ts: src/cli/help-render.ts#indent
///
/// Indent every non-empty line of a block by `pad`.
pub fn indent(text: &str, pad: &str) -> String {
    let lines: Vec<String> =
        text.split('\n').map(|line| if line.is_empty() { String::new() } else { format!("{pad}{line}") }).collect();
    lines.join("\n")
}
