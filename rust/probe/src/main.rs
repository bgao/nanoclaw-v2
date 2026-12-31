//! Every ported function, under the name it has in TypeScript.
mod cli;
mod mailbox;
mod runner;
mod text;

use anyhow::Result;
use jsrt::Value;
use jsrt::probe::{Args, Probe};

/// Registration of functions that the host and the runner each have a copy of.
pub trait Shared {
    fn both(&mut self, paths: [&str; 2], name: &str, handler: impl Fn(&Args) -> Result<Value> + Clone + 'static);
}

impl Shared for Probe {
    fn both(&mut self, paths: [&str; 2], name: &str, handler: impl Fn(&Args) -> Result<Value> + Clone + 'static) {
        for path in paths {
            self.call(&format!("{path}#{name}"), handler.clone());
        }
    }
}

fn main() -> Result<()> {
    let mut probe = Probe::new();
    text::register(&mut probe);
    cli::register(&mut probe);
    mailbox::register(&mut probe);
    runner::register(&mut probe);
    nanoclaw_host::probe::register(&mut probe);
    probe.run(finish)?;
    Ok(())
}

/// Nothing registered so far waits for anything, so one poll finishes it.
fn finish(mut answer: std::pin::Pin<Box<dyn Future<Output = Value> + '_>>) -> Value {
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    loop {
        if let std::task::Poll::Ready(value) = answer.as_mut().poll(&mut context) {
            return value;
        }
    }
}
