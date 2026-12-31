//! What `ncl` can work on. Most resources are a table, and most commands follow from its columns.
use super::Args;
use super::help::verb_help;
use crate::db::is_unique_violation;
use crate::host::Host;
use anyhow::{Context, Result, anyhow, bail, ensure};
use jsrt::{Map, Value, date, json};
use nanoclaw_core::cli::CallerContext;
use nanoclaw_core::cli::flag_name;
use nanoclaw_core::id;
use rusqlite::ParamsFromIter;
use rusqlite::types::Value as Sql;
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;

/// ts: src/cli/registry.ts#Access
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    Open,
    /// An agent needs an admin's approval.
    Approval,
}
impl Access {
    /// What help shows after a verb.
    pub fn tag(self) -> &'static str {
        if self == Self::Approval { " [approval]" } else { "" }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Text,
    Number,
    Flag,
    Json,
}

#[derive(Clone, Copy, Debug)]
pub enum Fallback {
    Text(&'static str),
    Number(i64),
    /// The value of another column.
    Same(&'static str),
}

/// ts: src/cli/crud.ts#ColumnDef
///
/// A column, or an argument of a command.
#[derive(Clone, Copy, Debug)]
pub struct Column {
    pub name: &'static str,
    pub kind: Kind,
    pub description: &'static str,
    pub is_generated: bool,
    pub is_required: bool,
    pub is_updatable: bool,
    pub fallback: Option<Fallback>,
    pub choices: &'static [&'static str],
}
impl Column {
    const fn new(name: &'static str, kind: Kind, description: &'static str) -> Self {
        Self {
            name,
            kind,
            description,
            is_generated: false,
            is_required: false,
            is_updatable: false,
            fallback: None,
            choices: &[],
        }
    }
    pub const fn text(name: &'static str, description: &'static str) -> Self {
        Self::new(name, Kind::Text, description)
    }
    pub const fn number(name: &'static str, description: &'static str) -> Self {
        Self::new(name, Kind::Number, description)
    }
    pub const fn flag(name: &'static str, description: &'static str) -> Self {
        Self::new(name, Kind::Flag, description)
    }
    pub const fn json(name: &'static str, description: &'static str) -> Self {
        Self::new(name, Kind::Json, description)
    }
    pub const fn generated(mut self) -> Self {
        self.is_generated = true;
        self
    }
    pub const fn required(mut self) -> Self {
        self.is_required = true;
        self
    }
    pub const fn updatable(mut self) -> Self {
        self.is_updatable = true;
        self
    }
    pub const fn one_of(mut self, choices: &'static [&'static str]) -> Self {
        self.choices = choices;
        self
    }
    pub const fn or(mut self, text: &'static str) -> Self {
        self.fallback = Some(Fallback::Text(text));
        self
    }
    pub const fn or_number(mut self, number: i64) -> Self {
        self.fallback = Some(Fallback::Number(number));
        self
    }
    pub const fn or_same_as(mut self, column: &'static str) -> Self {
        self.fallback = Some(Fallback::Same(column));
        self
    }

    /// The default to show or use, unless it comes from another column.
    pub fn default(&self) -> Option<Value> {
        match self.fallback? {
            Fallback::Text(text) => Some(json!(text)),
            Fallback::Number(number) => Some(json!(number)),
            Fallback::Same(_) => None,
        }
    }
    fn check_choice(&self, value: &Value, name: &str) -> Result<()> {
        let is_known = self.choices.is_empty() || self.choices.contains(&jsrt::json::to_text(value).as_str());
        ensure!(is_known, "{name} must be one of: {}", self.choices.join(", "));
        Ok(())
    }
}

pub type Answer<'a> = Pin<Box<dyn Future<Output = Result<Value>> + 'a>>;
/// What a command does: at once, or with some waiting.
#[derive(Clone, Copy)]
pub enum Run {
    Now(fn(&Rc<Host>, &Args, &CallerContext) -> Result<Value>),
    Later(for<'a> fn(&'a Rc<Host>, &'a Args, &'a CallerContext) -> Answer<'a>),
}

/// ts: src/cli/crud.ts#CustomOperation
pub struct Operation {
    pub verb: &'static str,
    pub access: Access,
    pub description: &'static str,
    /// Without these, any argument is let through.
    pub args: Option<&'static [Column]>,
    pub examples: &'static [&'static str],
    /// Never from inside a container.
    pub is_host_only: bool,
    pub run: Run,
    /// The answer as people read it.
    pub human: Option<fn(&Host, &Value) -> String>,
}
impl Operation {
    pub const BASE: Self = Self {
        verb: "",
        access: Access::Open,
        description: "",
        args: None,
        examples: &[],
        is_host_only: false,
        run: Run::Now(|_, _, _| bail!("this command does nothing")),
        human: None,
    };
}

type Fill = fn(&Host, &mut Map<String, Value>);
type CheckUpdate = fn(&Host, &mut Map<String, Value>, &Map<String, Value>) -> Result<()>;

/// ts: src/cli/crud.ts#ResourceDef
pub struct Resource {
    pub name: &'static str,
    pub plural: &'static str,
    pub table: &'static str,
    pub description: &'static str,
    pub id_column: &'static str,
    /// The column with the agent group a row belongs to. An agent sees only its own group's rows.
    pub scope_field: Option<&'static str>,
    pub columns: &'static [Column],
    pub list: Option<Access>,
    pub get: Option<Access>,
    pub create: Option<Access>,
    pub update: Option<Access>,
    pub delete: Option<Access>,
    pub list_order: Option<&'static str>,
    /// Creating a row that has these already gives the row that is there.
    pub natural_key: &'static [&'static str],
    /// Fill in what was not given to `create`.
    pub fill: Option<Fill>,
    /// Check and complete an update of the current row.
    pub check_update: Option<CheckUpdate>,
    pub operations: &'static [Operation],
}
impl Resource {
    pub const BASE: Self = Self {
        name: "",
        plural: "",
        table: "",
        description: "",
        id_column: "id",
        scope_field: None,
        columns: &[],
        list: None,
        get: None,
        create: None,
        update: None,
        delete: None,
        list_order: None,
        natural_key: &[],
        fill: None,
        check_update: None,
        operations: &[],
    };

    /// The access that a verb every table has needs here, if this one has it.
    pub fn generic_access(&self, verb: Verb) -> Option<Access> {
        match verb {
            Verb::List => self.list,
            Verb::Get => self.get,
            Verb::Create => self.create,
            Verb::Update => self.update,
            Verb::Delete => self.delete,
        }
    }
    /// ts: src/cli/help-render.ts#listVerbs
    pub fn verbs(&self) -> Vec<&'static str> {
        let generic = Verb::ALL.into_iter().filter(|verb| self.generic_access(*verb).is_some()).map(Verb::as_str);
        generic.chain(self.operations.iter().map(|operation| operation.verb)).collect()
    }
    fn visible(&self) -> String {
        let names: Vec<&str> = self.columns.iter().map(|column| column.name).collect();
        names.join(", ")
    }
}

/// A verb that works the same for every table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verb {
    List,
    Get,
    Create,
    Update,
    Delete,
}
impl Verb {
    pub const ALL: [Self; 5] = [Self::List, Self::Get, Self::Create, Self::Update, Self::Delete];
    pub fn as_str(self) -> &'static str {
        match self {
            Self::List => "list",
            Self::Get => "get",
            Self::Create => "create",
            Self::Update => "update",
            Self::Delete => "delete",
        }
    }
}

/// JSON values for a query, as the original's driver takes them.
fn bound<'a>(values: impl IntoIterator<Item = &'a Value>) -> Result<ParamsFromIter<Vec<Sql>>> {
    let values = values.into_iter().map(|value| {
        Ok(match value {
            Value::Null => Sql::Null,
            Value::String(text) => Sql::Text(text.clone()),
            Value::Number(number) => {
                number.as_i64().map_or_else(|| Sql::Real(number.as_f64().unwrap_or_default()), Sql::Integer)
            }
            _ => bail!("SQLite3 can only bind numbers, strings, bigints, buffers, and null"),
        })
    });
    Ok(rusqlite::params_from_iter(values.collect::<Result<_>>()?))
}

/// JavaScript's `Number(value)`. `None` is NaN.
fn to_number(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::Bool(flag) => Some(f64::from(u8::from(*flag))),
        Value::Null => Some(0.0),
        Value::String(text) => match jsrt::string::trim(text) {
            "" => Some(0.0),
            text if text.bytes().any(|byte| byte.is_ascii_alphabetic() && !matches!(byte, b'e' | b'E')) => {
                let digits = |prefix: &str, radix| {
                    let rest = text.to_lowercase();
                    rest.strip_prefix(prefix).and_then(|rest| i64::from_str_radix(rest, radix).ok())
                };
                Some(digits("0x", 16).or_else(|| digits("0o", 8)).or_else(|| digits("0b", 2))? as f64)
            }
            text => text.parse().ok(),
        },
        _ => None,
    }
}
pub fn as_number(value: &Value) -> Value {
    to_number(value).map_or(Value::Null, jsrt::json::number)
}
/// JavaScript's idea of the same thing said as a word, a number or a boolean.
pub fn as_flag(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(flag) => Some(*flag),
        Value::String(text) if text == "true" || text == "1" => Some(true),
        Value::String(text) if text == "false" || text == "0" => Some(false),
        Value::Number(number) if number.as_f64() == Some(1.0) => Some(true),
        Value::Number(number) if number.as_f64() == Some(0.0) => Some(false),
        _ => None,
    }
}
/// ts: src/cli/resources/wirings.ts#normalizeThreads
///
/// A flag as the database holds it.
pub fn stored_flag(name: &str, value: &Value) -> Result<Value> {
    let flag = as_flag(value).with_context(|| {
        format!("{} must be true or false, got \"{}\"", flag_name(name), jsrt::json::to_text(value))
    })?;
    Ok(json!(u8::from(flag)))
}

/// ts: src/cli/crud.ts#{genericList,genericGet,genericCreate,genericUpdate,genericDelete}
impl Host {
    pub(super) fn run_generic(&self, resource: &Resource, verb: Verb, args: &Args) -> Result<Value> {
        match verb {
            Verb::List => self.list_rows(resource, args),
            Verb::Get => {
                let id = row_id(resource, args)?;
                Ok(Value::Object(self.row(resource, &id)?))
            }
            Verb::Create => self.create_row(resource, args),
            Verb::Update => self.update_row(resource, args),
            Verb::Delete => {
                let id = row_id(resource, args)?;
                let sql = format!("DELETE FROM {} WHERE {} = ?", resource.table, resource.id_column);
                ensure!(self.db.run(&sql, [&id])? > 0, "{} not found: {id}", resource.name);
                Ok(json!({"deleted": id}))
            }
        }
    }

    fn row(&self, resource: &Resource, id: &str) -> Result<Map<String, Value>> {
        let (columns, table) = (resource.visible(), resource.table);
        let rows = self.db.json(&format!("SELECT {columns} FROM {table} WHERE {} = ?", resource.id_column), [id])?;
        rows.into_iter().next().with_context(|| format!("{} not found: {id}", resource.name))
    }

    fn list_rows(&self, resource: &Resource, args: &Args) -> Result<Value> {
        let (mut filters, mut values) = (Vec::new(), Vec::new());
        for (name, value) in args.0.iter().filter(|(name, _)| *name != "id" && *name != "limit") {
            let column = resource.columns.iter().find(|column| column.name == name && !column.is_generated);
            if let Some(column) = column {
                filters.push(format!("{name} = ?"));
                values.push(filter_value(column, value)?);
            }
        }
        let filter = if filters.is_empty() { String::new() } else { format!(" WHERE {}", filters.join(" AND ")) };
        let created = resource.columns.iter().find(|column| column.name.ends_with("_at"));
        let order = match (resource.list_order, created) {
            (Some(order), _) => order.to_string(),
            (None, Some(created)) => format!("{} DESC, {}", created.name, resource.id_column),
            (None, None) => resource.id_column.into(),
        };
        let limit = args.get("limit").map_or(Some(200.0), to_number).map(|limit| limit.max(1.0));
        values.push(limit.map_or(Value::Null, jsrt::json::number));
        let (columns, table) = (resource.visible(), resource.table);
        let sql = format!("SELECT {columns} FROM {table}{filter} ORDER BY {order} LIMIT ?");
        let rows = self.db.json(&sql, bound(&values)?)?;
        Ok(Value::Array(rows.into_iter().map(Value::Object).collect()))
    }

    fn create_row(&self, resource: &Resource, args: &Args) -> Result<Value> {
        let mut values = Map::new();
        for column in resource.columns {
            let name = column.name;
            if column.is_generated {
                if name == resource.id_column {
                    values.insert(name.into(), json!(id::random_uuid()));
                } else if name.ends_with("_at") {
                    values.insert(name.into(), json!(date::now_iso()));
                }
            } else if let Some(value) = args.get(name) {
                column.check_choice(value, name)?;
                let value = if column.kind == Kind::Number { as_number(value) } else { value.clone() };
                values.insert(name.into(), value);
            } else if column.is_required {
                bail!("{} is required", flag_name(name));
            }
        }
        if let Some(fill) = resource.fill {
            fill(self, &mut values);
        }
        for column in resource.columns {
            if column.is_generated || values.contains_key(column.name) {
                continue;
            }
            let value = match column.fallback {
                Some(Fallback::Same(other)) => values.get(other).cloned(),
                _ => column.default(),
            };
            if let Some(value) = value {
                values.insert(column.name.into(), value);
            }
        }
        let existing = || -> Result<Option<Value>> {
            if resource.natural_key.is_empty() {
                return Ok(None);
            }
            let same: Vec<String> =
                resource.natural_key.iter().map(|column| format!("{column} IS NOT DISTINCT FROM ?")).collect();
            let sql = format!("SELECT {} FROM {} WHERE {}", resource.visible(), resource.table, same.join(" AND "));
            let key = resource.natural_key.iter().map(|column| values.get(*column).unwrap_or(&Value::Null));
            Ok(self.db.json(&sql, bound(key)?)?.into_iter().next().map(Value::Object))
        };
        if let Some(existing) = existing()? {
            return Ok(existing);
        }
        if let Err(error) = self.insert_row(resource.table, &values) {
            // Another process was faster.
            let winner = if is_unique_violation(&error) { existing()? } else { None };
            return winner.ok_or(error);
        }
        Ok(Value::Object(values))
    }

    pub(super) fn insert_row(&self, table: &str, values: &Map<String, Value>) -> Result<()> {
        let names: Vec<&str> = values.keys().map(String::as_str).collect();
        let marks = vec!["?"; names.len()].join(", ");
        self.db
            .run(&format!("INSERT INTO {table} ({}) VALUES ({marks})", names.join(", ")), bound(values.values())?)?;
        Ok(())
    }

    fn update_row(&self, resource: &Resource, args: &Args) -> Result<Value> {
        let id = row_id(resource, args)?;
        let mut updates = Map::new();
        for column in resource.columns.iter().filter(|column| column.is_updatable) {
            let Some(value) = args.get(column.name) else { continue };
            column.check_choice(value, column.name)?;
            let value = if column.kind == Kind::Number { as_number(value) } else { value.clone() };
            updates.insert(column.name.into(), value);
        }
        if updates.is_empty() {
            let known = resource.columns.iter().filter(|column| column.is_updatable);
            let flags: Vec<String> = known.map(|column| flag_name(column.name)).collect();
            bail!("nothing to update — provide at least one of: {}", flags.join(", "));
        }
        if let Some(check) = resource.check_update {
            check(self, &mut updates, &self.row(resource, &id)?)?;
        }
        let set: Vec<String> = updates.keys().map(|name| format!("{name} = ?")).collect();
        let sql = format!("UPDATE {} SET {} WHERE {} = ?", resource.table, set.join(", "), resource.id_column);
        let key = json!(id);
        let changed = self.db.run(&sql, bound(updates.values().chain([&key]))?)?;
        ensure!(changed > 0, "{} not found: {id}", resource.name);
        Ok(Value::Object(self.row(resource, &id)?))
    }
}

fn row_id(resource: &Resource, args: &Args) -> Result<String> {
    args.text("id").with_context(|| format!("{} id is required", resource.name))
}

/// ts: src/cli/crud.ts#coerceListFilter
fn filter_value(column: &Column, value: &Value) -> Result<Value> {
    let flag = flag_name(column.name);
    Ok(match column.kind {
        Kind::Number => jsrt::json::number(to_number(value).with_context(|| format!("{flag} must be a number"))?),
        Kind::Flag => json!(u8::from(as_flag(value).with_context(|| format!("{flag} must be true or false"))?)),
        Kind::Json if !value.is_string() => json!(jsrt::json::stringify(value)),
        _ => json!(jsrt::json::to_text(value)),
    })
}

/// ts: src/cli/crud.ts#validateArgs
///
/// Check and convert a command's arguments.
pub fn check_args(columns: &[Column], args: Map<String, Value>) -> Result<Map<String, Value>> {
    // The dispatcher fills these in, also for commands that do not know them.
    let filled_in = ["id", "agent_group_id", "group"];
    let is_known = |name: &str| filled_in.contains(&name) || columns.iter().any(|column| column.name == name);
    if let Some(name) = args.keys().find(|name| !is_known(name)) {
        bail!("unknown flag {}", flag_name(name));
    }
    let mut checked = args.clone();
    for column in columns {
        let flag = flag_name(column.name);
        let Some(value) = args.get(column.name) else {
            ensure!(!column.is_required, "{flag} is required");
            if let Some(default) = column.default() {
                checked.insert(column.name.into(), default);
            }
            continue;
        };
        ensure!(*value != json!(true) || column.kind == Kind::Flag, "{flag} requires a value");
        let text = jsrt::json::to_text(value);
        let value = match column.kind {
            Kind::Number => {
                let number = to_number(value).with_context(|| format!("{flag} must be a number, got \"{text}\""))?;
                jsrt::json::number(number)
            }
            Kind::Flag => {
                let flagged = as_flag(value).filter(|_| !value.is_number());
                json!(flagged.with_context(|| format!("{flag} must be true or false, got \"{text}\""))?)
            }
            Kind::Json => match value {
                Value::String(text) => serde_json::from_str(text).map_err(|_| anyhow!("{flag} must be valid JSON"))?,
                value => value.clone(),
            },
            Kind::Text => json!(text),
        };
        column.check_choice(&value, &flag)?;
        checked.insert(column.name.into(), value);
    }
    Ok(checked)
}

/// Check the arguments of an operation. A mistake shows how it is used.
pub fn operation_args(resource: &Resource, operation: &Operation, args: Map<String, Value>) -> Result<Args> {
    let Some(columns) = operation.args else { return Ok(Args(args)) };
    let checked = check_args(columns, args).map_err(|error| match verb_help(resource, operation.verb) {
        Some(usage) => anyhow!("{error}\n\n{usage}"),
        None => error,
    });
    checked.map(Args)
}

#[cfg(test)]
mod tests {
    use super::*;

    // verifies: src/cli/crud.ts#validateArgs
    #[test]
    fn arguments_are_checked_and_converted() {
        const COLUMNS: &[Column] = &[
            Column::number("limit", "").or_number(50),
            Column::flag("all", ""),
            Column::json("env", ""),
            Column::text("status", "").one_of(&["pending", "paused"]),
        ];
        let check = |args: Value| {
            let checked = check_args(COLUMNS, args.as_object().unwrap().clone());
            checked.map(Value::Object).map_err(|error| error.to_string())
        };
        assert_eq!(check(json!({"all": "1", "env": "{}"})).unwrap(), json!({"all": true, "env": {}, "limit": 50}));
        assert_eq!(check(json!({"limit": "7"})).unwrap()["limit"], 7);
        assert_eq!(check(json!({"limit": true})).unwrap_err(), "--limit requires a value");
        assert_eq!(check(json!({"what_else": 1})).unwrap_err(), "unknown flag --what-else");
        assert_eq!(check(json!({"status": "done"})).unwrap_err(), "--status must be one of: pending, paused");
    }

    // verifies: src/cli/crud.ts#registerResource
    #[test]
    fn a_table_can_be_worked_on() {
        let host = crate::host::testing::host();
        let users = &super::super::resources::users::RESOURCE;
        let run = |verb, args: Value| host.run_generic(users, verb, &Args(args.as_object().unwrap().clone()));
        let user = run(Verb::Create, json!({"id": "tg:1", "kind": "telegram", "display_name": "Ann"})).unwrap();
        assert_eq!(run(Verb::Create, json!({"id": "tg:1", "kind": "other"})).unwrap(), user, "it is there already");
        let user = run(Verb::Update, json!({"id": "tg:1", "display_name": "Bo"})).unwrap();
        assert_eq!(user["display_name"], "Bo");
        assert_eq!(run(Verb::List, json!({"kind": "telegram"})).unwrap(), json!([user]));
        assert_eq!(run(Verb::Get, json!({"id": "tg:2"})).unwrap_err().to_string(), "user not found: tg:2");
    }
}
