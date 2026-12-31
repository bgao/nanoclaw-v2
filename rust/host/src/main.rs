//! The NanoClaw host. Run it from the project root.
use anyhow::{Result, anyhow};
use jsrt::json;
use nanoclaw_core::config::Config;
use nanoclaw_core::log;
use nanoclaw_host::host::Host;
use nanoclaw_host::startup::{check_update, forget_crashes, pause_after_crashes};
use std::cell::OnceCell;
use std::process::ExitCode;
use tokio::signal::unix::{SignalKind, signal};
use tokio::task::LocalSet;

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    LocalSet::new().run_until(run()).await.unwrap_or_else(|error| {
        log::fatal("Startup failed", json!({"err": log::err(&error)}));
        ExitCode::FAILURE
    })
}

async fn run() -> Result<ExitCode> {
    log::info("NanoClaw starting", json!({}));
    let config = Config::load()?;
    let data_dir = config.data_dir();
    let (mut terminate, mut interrupt) = (signal(SignalKind::terminate())?, signal(SignalKind::interrupt())?);
    let stopped = async {
        tokio::select! {
            _ = terminate.recv() => "SIGTERM",
            _ = interrupt.recv() => "SIGINT",
        }
    };
    let host = OnceCell::new();
    let serve = async {
        pause_after_crashes(&data_dir).await?;
        if !check_update(config.root())? {
            return Ok(ExitCode::FAILURE);
        }
        let host = host.get_or_init(|| Host::new(config)).as_ref();
        let _server = host.map_err(|error| anyhow!("{error:#}"))?.start().await?;
        std::future::pending::<Result<ExitCode>>().await
    };
    let signal = tokio::select! {
        ended = serve => return ended,
        signal = stopped => signal,
    };
    log::info("Shutdown signal received", json!({"signal": signal}));
    if let Some(Ok(host)) = host.get() {
        host.stop().await;
    }
    forget_crashes(&data_dir);
    Ok(ExitCode::SUCCESS)
}
