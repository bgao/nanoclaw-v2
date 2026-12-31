use crate::cli::resource::{Access, Column, Operation, Resource, Run};
use crate::cli::{Answer, Args};
use crate::host::Host;
use crate::templates::library::{self, Entry};
use crate::templates::{is_ref, local_dir};
use anyhow::Result;
use jsrt::{Value, date, json};
use nanoclaw_core::cli::CallerContext;
use std::cell::RefCell;
use std::rc::Rc;
use tokio::sync::OnceCell;

pub static RESOURCE: Resource = Resource {
    name: "template",
    plural: "templates",
    table: "templates",
    description: "Agent templates: what create_agent and `groups create --template` can build from.",
    id_column: "ref",
    operations: &[Operation {
        verb: "list",
        access: Access::Open,
        description: "List agent templates. Without flags, the templates on this machine (no network). With --registry, the public template library.",
        args: Some(&[Column::flag("registry", "List the public template library instead.")]),
        examples: &["ncl templates list", "ncl templates list --registry"],
        run: Run::Later(list),
        human: Some(lines),
        ..Operation::BASE
    }],
    ..Resource::BASE
};

const REMEMBER_MS: i64 = 5 * 60_000;
type Library = Rc<OnceCell<Result<Vec<Entry>, String>>>;
thread_local! {
    /// The public library, or why it could not be fetched, and when that was asked. The host's
    /// deliveries wait for this command, so a network that does not work is tried only now and then.
    static LIBRARY: RefCell<Option<(i64, Library)>> = const { RefCell::new(None) };
}

async fn library_index() -> Result<Vec<Entry>> {
    let library = LIBRARY.with_borrow_mut(|remembered| {
        if remembered.as_ref().is_none_or(|(at, _)| date::now() - at > REMEMBER_MS) {
            *remembered = None;
        }
        remembered.get_or_insert_with(|| (date::now(), Library::default())).1.clone()
    });
    let fetched = library.get_or_init(async || library::fetch_index().await.map_err(|error| error.to_string())).await;
    fetched.clone().map_err(anyhow::Error::msg)
}

fn list<'a>(host: &'a Rc<Host>, args: &'a Args, _: &'a CallerContext) -> Answer<'a> {
    Box::pin(async move {
        let folder = host.config.templates_dir();
        if !args.is_set("registry") {
            let known = library::list(&folder)?.into_iter().filter(|(reference, _)| is_ref(reference));
            return Ok(known
                .map(|(reference, name)| {
                    let description = library::description(&folder, &reference).unwrap_or_default();
                    json!({"ref": reference, "name": name, "description": description})
                })
                .collect());
        }
        let mut rows = Vec::new();
        for Entry { name, reference, description } in library_index().await? {
            let is_here = local_dir(&folder, &reference)?.is_some();
            rows.push(json!({"ref": reference, "name": name, "description": description, "local": is_here}));
        }
        Ok(Value::Array(rows))
    })
}

fn lines(_: &Host, rows: &Value) -> String {
    let lines = rows.as_array().into_iter().flatten().map(|row| {
        let text = |key: &str| row[key].as_str().unwrap_or_default();
        let here = if row["local"] == true { " [on this machine]" } else { "" };
        format!("{}{here} - {}", text("ref"), text("description"))
    });
    let lines: Vec<String> = lines.collect();
    if lines.is_empty() { "No templates.".into() } else { lines.join("\n") }
}
