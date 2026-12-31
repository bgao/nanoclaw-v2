use crate::cli::resource::{Access, Column, Operation, Resource, Run};
use crate::cli::{Answer, Args};
use crate::host::Host;
use crate::templates::library::{self, Entry};
use crate::templates::{is_ref, local_dir};
use jsrt::{Value, date, json};
use nanoclaw_core::cli::CallerContext;
use std::cell::RefCell;
use std::rc::Rc;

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
thread_local! {
    /// The public library, and when it was fetched.
    static LIBRARY: RefCell<Option<(i64, Vec<Entry>)>> = const { RefCell::new(None) };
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
        let fresh = |(at, _): &(i64, Vec<Entry>)| date::now() - at <= REMEMBER_MS;
        let remembered = LIBRARY.with_borrow(|library| library.clone().filter(fresh));
        let library = match remembered {
            Some((_, library)) => library,
            None => {
                let library = library::fetch_index().await?;
                LIBRARY.set(Some((date::now(), library.clone())));
                library
            }
        };
        let mut rows = Vec::new();
        for Entry { name, reference, description } in library {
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
