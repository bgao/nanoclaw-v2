//! The Rust side of the comparison. Register each ported function under its original name and call `run`.
use crate::{Map, Value, json, json::settle};
use anyhow::{Result, anyhow};
use std::any::Any;
use std::collections::HashMap;
use std::future::Future;
use std::io::{BufRead, Write};
use std::pin::Pin;
use std::rc::Rc;

type Answer = Pin<Box<dyn Future<Output = Result<Value>>>>;
type Handler = Rc<dyn Fn(Args) -> Answer>;

/// Values kept by a step's `as`, for later steps.
type Refs = Rc<std::cell::RefCell<HashMap<String, Rc<dyn Any>>>>;

pub struct Args {
    values: Vec<Value>,
    refs: Refs,
    keep: Option<String>,
}

impl Args {
    /// The argument, or `None` when it is missing or undefined. Null stays null.
    pub fn get(&self, at: usize) -> Option<&Value> {
        self.values.get(at).filter(|v| tag(v) != Some("undefined"))
    }
    /// The argument with null for a missing one.
    pub fn value(&self, at: usize) -> Value {
        self.get(at).cloned().unwrap_or(Value::Null)
    }
    pub fn text(&self, at: usize) -> Result<String> {
        self.opt_text(at).ok_or_else(|| anyhow!("argument {at} is not text"))
    }
    /// Text, or `None` for null, undefined and other types.
    pub fn opt_text(&self, at: usize) -> Option<String> {
        self.get(at)?.as_str().map(String::from)
    }
    pub fn number(&self, at: usize) -> Result<f64> {
        let value = self.value(at);
        match tag(&value) {
            Some("number") => Ok(crate::number::parse(value["v"].as_str().unwrap_or("NaN"))),
            _ => value.as_f64().ok_or_else(|| anyhow!("argument {at} is not a number")),
        }
    }
    /// A whole number, for functions whose Rust type is an integer.
    pub fn integer(&self, at: usize) -> Result<i64> {
        let number = self.number(at)?;
        let whole = number.fract() == 0.0 && number.abs() <= 9_007_199_254_740_991.0;
        if whole { Ok(number as i64) } else { Err(anyhow!("argument {at} is not a whole number")) }
    }
    pub fn flag(&self, at: usize) -> bool {
        self.get(at).is_some_and(|value| match tag(value) {
            Some("number") => self.number(at).is_ok_and(|n| n != 0.0 && !n.is_nan()),
            _ => crate::json::truthy(value),
        })
    }
    /// A `Date` argument in milliseconds, `None` when it is invalid.
    pub fn date(&self, at: usize) -> Option<i64> {
        self.get(at).filter(|v| tag(v) == Some("Date"))?["v"].as_i64()
    }
    pub fn parse<T: serde::de::DeserializeOwned>(&self, at: usize) -> Result<T> {
        serde_json::from_value(self.value(at)).map_err(|e| anyhow!("argument {at}: {e}"))
    }
    /// Keep a handle under the step's `as` name.
    pub fn keep<T: 'static>(&self, value: T) -> Result<Value> {
        if let Some(name) = &self.keep {
            self.refs.borrow_mut().insert(name.clone(), Rc::new(value));
        }
        Ok(Value::Null)
    }
    /// A handle an earlier step kept, passed as `{"$":"ref","v":"name"}`.
    pub fn handle<T: 'static>(&self, at: usize) -> Result<Rc<T>> {
        let name = self.values.get(at).filter(|v| tag(v) == Some("ref")).and_then(|v| v["v"].as_str());
        let name = name.ok_or_else(|| anyhow!("argument {at} is not a ref"))?;
        let kept = self.refs.borrow().get(name).cloned().ok_or_else(|| anyhow!("unknown ref {name}"))?;
        kept.downcast::<T>().map_err(|_| anyhow!("ref {name} has another type"))
    }
}

fn tag(value: &Value) -> Option<&str> {
    value.as_object()?.get("$")?.as_str()
}

pub fn undefined() -> Value {
    json!({"$": "undefined"})
}

/// `None` as undefined.
pub fn or_undefined(value: Option<impl Into<Value>>) -> Value {
    value.map_or_else(undefined, Into::into)
}

/// A number, with tags for what JSON cannot hold.
pub fn number(n: f64) -> Value {
    if n.is_nan() {
        json!({"$": "number", "v": "NaN"})
    } else if n.is_infinite() || (n == 0.0 && n.is_sign_negative()) {
        json!({"$": "number", "v": if n == 0.0 { "-0" } else if n > 0.0 { "Infinity" } else { "-Infinity" }})
    } else {
        crate::json::number(n)
    }
}

pub fn date(ms: Option<i64>) -> Value {
    json!({"$": "Date", "v": ms})
}

pub fn set(items: impl IntoIterator<Item = impl Into<Value>>) -> Value {
    json!({"$": "Set", "v": items.into_iter().map(Into::into).collect::<Vec<Value>>()})
}

/// Any serializable value. Fields that are `None` must be skipped by the type if the original leaves them undefined.
pub fn to_value(value: impl serde::Serialize) -> Result<Value> {
    Ok(escape(settle(serde_json::to_value(value)?)))
}

/// An object with a `$` of its own must not look like one of our tags.
fn escape(value: Value) -> Value {
    match value {
        Value::Array(items) => items.into_iter().map(escape).collect(),
        Value::Object(map) => {
            let entries = map.into_iter().map(|(key, value)| (key, escape(value)));
            let map: Map<String, Value> = entries.collect();
            if !map.contains_key("$") {
                return Value::Object(map);
            }
            let entries: Vec<Value> = map.into_iter().map(|(key, value)| json!([key, value])).collect();
            json!({"$": "object", "v": entries})
        }
        other => other,
    }
}

/// Undo what the other side did to an object with a `$` of its own.
fn unescape(value: Value) -> Value {
    if tag(&value) == Some("object") {
        let entries = value["v"].as_array().into_iter().flatten();
        let entry = |entry: &Value| Some((entry[0].as_str()?.to_string(), unescape(entry[1].clone())));
        return Value::Object(entries.filter_map(entry).collect());
    }
    match value {
        Value::Array(items) => items.into_iter().map(unescape).collect(),
        Value::Object(map) => Value::Object(map.into_iter().map(|(key, value)| (key, unescape(value))).collect()),
        other => other,
    }
}

#[derive(Default)]
pub struct Probe {
    handlers: HashMap<String, Handler>,
}

impl Probe {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn call(&mut self, symbol: &str, handler: impl Fn(&Args) -> Result<Value> + 'static) -> &mut Self {
        self.call_async(symbol, move |args| std::future::ready(handler(&args)))
    }

    pub fn call_async<F>(&mut self, symbol: &str, handler: impl Fn(Args) -> F + 'static) -> &mut Self
    where
        F: Future<Output = Result<Value>> + 'static,
    {
        let before = self.handlers.insert(symbol.to_string(), Rc::new(move |args| Box::pin(handler(args))));
        assert!(before.is_none(), "{symbol} is registered twice");
        self
    }

    /// Answer requests from stdin. `block_on` drives futures with the port's own runtime.
    pub fn run(
        &self,
        mut block_on: impl FnMut(Pin<Box<dyn Future<Output = Value> + '_>>) -> Value,
    ) -> std::io::Result<()> {
        if std::env::args().any(|a| a == "--list") {
            let mut names: Vec<_> = self.handlers.keys().collect();
            names.sort();
            for name in names {
                println!("{name}");
            }
            return Ok(());
        }
        std::panic::set_hook(Box::new(|_| {}));
        for line in std::io::stdin().lock().lines() {
            let line = line?;
            if line.is_empty() {
                continue;
            }
            let request: Value = serde_json::from_str(&line)?;
            let answer = block_on(Box::pin(self.answer(request)));
            let mut out = std::io::stdout().lock();
            serde_json::to_writer(&mut out, &answer)?;
            out.write_all(b"\n")?;
        }
        Ok(())
    }

    async fn answer(&self, request: Value) -> Value {
        let mut clock = request["clock"].as_i64();
        crate::date::freeze(clock);
        let refs = Refs::default();
        let mut results = Vec::new();
        for step in request["steps"].as_array().into_iter().flatten() {
            if let Some(ms) = step["advance"].as_i64() {
                clock = clock.map(|at| at + ms);
                crate::date::freeze(clock);
                continue;
            }
            let result = self.step(step, &refs).await;
            // A kept value is only shown when the step asks for it, as on the other side.
            let hide = step.get("as").is_some() && !step["show"].as_bool().unwrap_or(false);
            results.push(match result {
                Ok(_) if hide => json!({"ok": null}),
                Ok(value) => json!({"ok": value}),
                Err(error) => json!({"err": error.to_string()}),
            });
        }
        let mut out = Map::new();
        out.insert("id".into(), request["id"].clone());
        out.insert("results".into(), results.into());
        Value::Object(out)
    }

    async fn step(&self, step: &Value, refs: &Refs) -> Result<Value> {
        let name = ["call", "new", "get"].iter().find_map(|k| step[k].as_str()).unwrap_or_default();
        let mut values: Vec<Value> = step["args"].as_array().into_iter().flatten().cloned().map(unescape).collect();
        // A method call is registered as "Class.method" by `method` and takes its object first.
        if let Some(on) = step["on"].as_str() {
            values.insert(0, json!({"$": "ref", "v": on}));
        }
        let symbol = step["as_symbol"].as_str().unwrap_or(name);
        let handler =
            self.handlers.get(symbol).ok_or_else(|| anyhow!("{symbol} is not registered in the Rust probe"))?.clone();
        let args = Args { values, refs: refs.clone(), keep: step["as"].as_str().map(String::from) };
        // Polling inside catch_unwind turns a panic into an answer instead of losing the rest of the run.
        let mut future =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handler(args))).map_err(panic_text)?;
        std::future::poll_fn(move |cx| {
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| future.as_mut().poll(cx))) {
                Ok(poll) => poll,
                Err(panic) => std::task::Poll::Ready(Err(panic_text(panic))),
            }
        })
        .await
    }
}

fn panic_text(panic: Box<dyn Any + Send>) -> anyhow::Error {
    let text = panic.downcast_ref::<String>().cloned().or_else(|| panic.downcast_ref::<&str>().map(|s| s.to_string()));
    anyhow!("Rust panicked: {}", text.unwrap_or_default())
}
