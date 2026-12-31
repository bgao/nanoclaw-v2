//! The host's side of `ncl`: what its commands are, who may run them, and what they do.
mod dispatch;
mod guard;
mod help;
mod resource;
mod resources;
pub mod server;

use anyhow::{Context, Result};
use jsrt::{Map, Value, json};
use nanoclaw_core::cli::flag_name;
use resource::Answer;

/// What a command was given, by name with underscores.
pub struct Args(pub Map<String, Value>);

impl Args {
    pub fn get(&self, name: &str) -> Option<&Value> {
        self.0.get(name)
    }
    /// The text of an argument, which may be empty.
    pub fn given(&self, name: &str) -> Option<String> {
        self.get(name).filter(|value| !value.is_null() && !value.is_boolean()).map(jsrt::json::to_text)
    }
    pub fn text(&self, name: &str) -> Option<String> {
        self.given(name).filter(|text| !text.is_empty())
    }
    pub fn required(&self, name: &str) -> Result<String> {
        self.text(name).with_context(|| format!("{} is required", flag_name(name)))
    }
    /// ts: src/cli/resources/tasks.ts#bool
    pub fn is_set(&self, name: &str) -> bool {
        self.get(name).is_some_and(|value| *value == json!(true) || value == "true" || value == "1")
    }
}
