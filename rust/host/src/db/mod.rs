//! The central database: everything that is not one session's mailbox.
//!
//! All of it runs on one thread, and a query takes no longer than a file read, so nothing
//! here waits. A transaction must not span an `await`: its closure cannot, being synchronous.
pub mod agent_groups;
pub mod container_configs;
pub mod coordination;
pub mod destinations;
pub mod dropped_messages;
pub mod members;
pub mod messaging_groups;
pub mod migrations;
pub mod pending;
mod roles;
pub mod sessions;
pub mod users;

pub use agent_groups::AgentGroup;
pub use container_configs::{ContainerConfigRow, JsonColumn, ScalarColumn};
pub use coordination::{DeliveryAttempt, HostInstance, SessionClaim, StopIntent, WakeSignal};
pub use destinations::{AgentDestination, AgentMessagePolicy, TargetType, normalize_name};
pub use dropped_messages::{DroppedMessage, UnregisteredSender};
pub use members::{Access, AgentGroupMember};
pub use messaging_groups::{MessagingGroup, UnknownSenderPolicy, Wiring};
pub use pending::{
    ApprovalStatus, AskQuestionRender, DeclineStamp, PendingApproval, PendingChannelApproval, PendingQuestion,
    PendingSenderApproval,
};
pub use roles::{Role, UserRole};
pub use sessions::{Session, TASKS_SYSTEM_THREAD_ID, is_task_thread, task_thread_id};
pub use users::{User, UserDm};

use anyhow::Result;
use jsrt::{Map, Value};
use rusqlite::types::{ToSql, ValueRef};
use rusqlite::{Connection, OpenFlags, OptionalExtension, Params, Row};
use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::path::Path;
use std::time::Duration;

/// What a table's row becomes.
pub trait FromRow: Sized {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self>;
}

/// A struct with one field for each column it reads, by name. `= value` is what NULL means.
macro_rules! row {
    (@get $row:ident $field:ident) => { $row.get(stringify!($field))? };
    (@get $row:ident $field:ident $null:expr) => {
        $row.get::<_, Option<_>>(stringify!($field))?.unwrap_or($null)
    };
    ($(#[$meta:meta])* $name:ident { $($(#[$field_meta:meta])* $field:ident: $type:ty $(= $null:expr)?),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Clone, Debug, PartialEq, serde::Serialize)]
        pub struct $name { $($(#[$field_meta])* pub $field: $type),+ }
        impl $crate::db::FromRow for $name {
            fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
                Ok(Self { $($field: $crate::db::row!(@get row $field $($null)?)),+ })
            }
        }
    };
}
/// A number that people set. SQLite keeps a fraction even in an INTEGER column, so one can be there.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Number(pub f64);

impl rusqlite::types::FromSql for Number {
    fn column_result(value: ValueRef<'_>) -> rusqlite::types::FromSqlResult<Self> {
        match value {
            ValueRef::Integer(n) => Ok(Self(n as f64)),
            ValueRef::Real(n) => Ok(Self(n)),
            _ => Err(rusqlite::types::FromSqlError::InvalidType),
        }
    }
}
impl ToSql for Number {
    fn to_sql(&self, target: rusqlite::types::Assign<'_>) -> rusqlite::Result<()> {
        self.0.to_sql(target)
    }
}
impl serde::Serialize for Number {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        jsrt::json::number(self.0).serialize(serializer)
    }
}

/// An enum the database keeps as text.
macro_rules! text_enum {
    ($(#[$meta:meta])* $name:ident { $($(#[$variant_meta:meta])* $variant:ident = $text:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum $name { $($(#[$variant_meta])* $variant),+ }
        impl $name {
            pub const ALL: &[Self] = &[$(Self::$variant),+];
            pub fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $text),+ }
            }
            pub fn from_name(name: &str) -> Option<Self> {
                match name { $($text => Some(Self::$variant),)+ _ => None }
            }
        }
        impl serde::Serialize for $name {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(self.as_str())
            }
        }
        impl rusqlite::types::ToSql for $name {
            fn to_sql(&self, target: rusqlite::types::Assign) -> rusqlite::Result<()> {
                self.as_str().to_sql(target)
            }
        }
        impl rusqlite::types::FromSql for $name {
            fn column_result(value: rusqlite::types::ValueRef<'_>) -> rusqlite::types::FromSqlResult<Self> {
                let text = value.as_str()?;
                Self::from_name(text)
                    .ok_or_else(|| rusqlite::types::FromSqlError::Other(format!("unknown value {text:?}").into()))
            }
        }
    };
}
pub(crate) use {row, text_enum};

/// ts: src/db/drivers/sqlite.ts#SqliteDriver
pub struct Db {
    conn: Connection,
    tables: RefCell<HashSet<String>>,
    depth: Cell<usize>,
}

impl Db {
    /// ts: src/db/connection.ts#initDb
    ///
    /// Open the database, creating it if needed.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let conn = Connection::open(path)?;
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        Self::new(conn)
    }

    /// Open an existing database without changing it.
    pub fn open_read_only(path: &Path) -> Result<Self> {
        let conn =
            Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
        conn.busy_timeout(Duration::from_secs(5))?;
        Self::new(conn)
    }

    pub fn in_memory() -> Result<Self> {
        Self::new(Connection::open_in_memory()?)
    }

    fn new(conn: Connection) -> Result<Self> {
        conn.pragma_update(None, "foreign_keys", true)?;
        conn.set_prepared_statement_cache_capacity(128);
        Ok(Self { conn, tables: RefCell::default(), depth: Cell::new(0) })
    }

    pub fn raw(&self) -> &Connection {
        &self.conn
    }

    pub fn get<T: FromRow>(&self, sql: &str, params: impl Params) -> Result<Option<T>> {
        Ok(self.conn.prepare_cached(sql)?.query_row(params, |row| T::from_row(row)).optional()?)
    }

    pub fn all<T: FromRow>(&self, sql: &str, params: impl Params) -> Result<Vec<T>> {
        let mut statement = self.conn.prepare_cached(sql)?;
        let rows = statement.query_map(params, |row| T::from_row(row))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The first column of the first row.
    pub fn value<T: rusqlite::types::FromSql>(&self, sql: &str, params: impl Params) -> Result<Option<T>> {
        Ok(self.conn.prepare_cached(sql)?.query_row(params, |row| row.get(0)).optional()?)
    }

    pub fn exists(&self, sql: &str, params: impl Params) -> Result<bool> {
        Ok(self.conn.prepare_cached(sql)?.exists(params)?)
    }

    /// Returns how many rows changed.
    pub fn run(&self, sql: &str, params: impl Params) -> Result<usize> {
        Ok(self.conn.prepare_cached(sql)?.execute(params)?)
    }

    pub fn exec(&self, sql: &str) -> Result<()> {
        Ok(self.conn.execute_batch(sql)?)
    }

    /// Rows as JSON objects, for code that does not know the table.
    pub fn json(&self, sql: &str, params: impl Params) -> Result<Vec<Map<String, Value>>> {
        let mut statement = self.conn.prepare(sql)?;
        let names: Vec<String> = statement.column_names().map(String::from).collect();
        let rows = statement.query_map(params, |row| {
            let cell = |(at, name): (usize, &String)| Ok((name.clone(), to_json(row.get_ref(at)?)));
            names.iter().enumerate().map(cell).collect::<rusqlite::Result<Map<_, _>>>()
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Set some columns of the row with this id. Does nothing when there are none to set.
    pub(crate) fn update(&self, table: &str, key: (&str, &str), values: &[(&str, &dyn ToSql)]) -> Result<()> {
        if values.is_empty() {
            return Ok(());
        }
        let set: Vec<String> = values.iter().map(|(column, _)| format!("{column} = ?")).collect();
        let sql = format!("UPDATE {table} SET {} WHERE {} = ?", set.join(", "), key.0);
        let mut params: Vec<&dyn ToSql> = values.iter().map(|(_, value)| *value).collect();
        params.push(&key.1);
        self.run(&sql, params.as_slice())?;
        Ok(())
    }

    /// Everything `work` does, or nothing. Inside another transaction, a part of that one.
    pub fn transaction<T>(&self, work: impl FnOnce() -> Result<T>) -> Result<T> {
        let depth = self.depth.get();
        let (begin, commit, undo) = if depth == 0 {
            ("BEGIN IMMEDIATE".into(), "COMMIT".into(), "ROLLBACK".into())
        } else {
            (
                format!("SAVEPOINT sp_{depth}"),
                format!("RELEASE sp_{depth}"),
                format!("ROLLBACK TO sp_{depth}; RELEASE sp_{depth}"),
            )
        };
        self.exec(&begin)?;
        self.depth.set(depth + 1);
        let done = work();
        self.depth.set(depth);
        let done = done.and_then(|value| self.exec(&commit).map(|()| value));
        if done.is_err() && !self.conn.is_autocommit() {
            self.exec(&undo)?;
        }
        done
    }

    /// ts: src/db/connection.ts#hasTable
    pub fn has_table(&self, name: &str) -> Result<bool> {
        if self.tables.borrow().contains(name) {
            return Ok(true);
        }
        let found = self.exists("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?", [name])?;
        if found {
            self.tables.borrow_mut().insert(name.into());
        }
        Ok(found)
    }

    /// The tables that have a column of this name.
    pub fn column_owners(&self, column: &str) -> Result<Vec<String>> {
        let mut statement = self.conn.prepare(
            "SELECT DISTINCT m.name
               FROM sqlite_master m
               JOIN pragma_table_info(m.name) p ON p.name = ?
              WHERE m.type = 'table'
              ORDER BY m.name",
        )?;
        let names = statement.query_map([column], |row| row.get(0))?;
        Ok(names.collect::<rusqlite::Result<_>>()?)
    }
}

fn to_json(value: ValueRef<'_>) -> Value {
    match value {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(n) => n.into(),
        ValueRef::Real(n) => jsrt::json::number(n),
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => String::from_utf8_lossy(bytes).into(),
    }
}

/// ts: src/db/errors.ts#isUniqueViolation
pub fn is_unique_violation(error: &anyhow::Error) -> bool {
    use rusqlite::ffi::{SQLITE_CONSTRAINT_PRIMARYKEY, SQLITE_CONSTRAINT_UNIQUE};
    matches!(error.downcast_ref::<rusqlite::Error>(), Some(rusqlite::Error::SqliteFailure(failure, _))
        if [SQLITE_CONSTRAINT_UNIQUE, SQLITE_CONSTRAINT_PRIMARYKEY].contains(&failure.extended_code.get()))
}
