//! One program for everything of ours in an agent container:
//!
//! ```text
//! agent-runner                                the runner itself
//! agent-runner mcp                            the agent's tools, for its MCP client
//! agent-runner memory-hook [folder] [budget]  prints the agent's memory when a session starts
//! agent-runner compact-instructions           prints what a compaction has to keep
//! agent-runner ncl ...                        the admin command line; also when run as `ncl`
//! ```
use anyhow::Result;
use jsrt::Map;
use nanoclaw_runner::browser_trust::{certutil, trust_gateway_ca};
use nanoclaw_runner::clock::Clock;
use nanoclaw_runner::compact::compact_instructions;
use nanoclaw_runner::config::RunnerConfig;
use nanoclaw_runner::destinations::{SessionMode, system_prompt_addendum};
use nanoclaw_runner::mailbox::{Mailbox, check_session_context};
use nanoclaw_runner::mcp::{Tools, serve};
use nanoclaw_runner::mcp_config::McpServer;
use nanoclaw_runner::memory::{MemoryHook, ensure_scaffold, files::HOOK_BUDGET, session_start};
use nanoclaw_runner::poll_loop::{self, Runner};
use nanoclaw_runner::{ncl, paths, provider, session};
use std::io::Read;
use std::path::PathBuf;
use std::process::ExitCode;
use std::rc::Rc;
use tokio::io::BufReader;
use tokio::task::LocalSet;

fn log(message: &str) {
    eprintln!("[agent-runner] {message}");
}

fn main() -> ExitCode {
    let mut argv: Vec<String> = std::env::args_os().map(|arg| arg.to_string_lossy().into_owned()).collect();
    let is_ncl = argv.first().is_some_and(|program| program.rsplit('/').next() == Some("ncl"));
    let command = match is_ncl {
        true => "ncl".into(),
        false => argv.get(1).cloned().unwrap_or_default(),
    };
    argv.drain(..argv.len().min(if is_ncl { 1 } else { 2 }));
    let (name, failed, result) = match command.as_str() {
        "" => ("[agent-runner] Fatal error", 1, block_on(run())),
        "mcp" => ("[mcp-tools] MCP server error", 1, block_on(mcp())),
        "memory-hook" => ("[memory-hook]", 0, memory_hook(&argv)),
        "compact-instructions" => ("[compact-instructions]", 1, print_compact_instructions()),
        "ncl" => match ncl::run(&argv) {
            Ok(code) => return ExitCode::from(code),
            Err(error) => ("ncl", 2, Err(error)),
        },
        other => {
            eprintln!("agent-runner: unknown command {other}");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{name}: {error:#}");
            ExitCode::from(failed)
        }
    }
}

/// Everything runs on one thread, as SQLite wants it.
fn block_on(work: impl Future<Output = Result<()>>) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let result = LocalSet::new().block_on(&runtime, work);
    // Stdin is read on a thread that may be blocked.
    runtime.shutdown_background();
    result
}

async fn run() -> Result<()> {
    let config = RunnerConfig::load(&paths::agent_dir().join("container.json"));
    let provider_name = provider::require_name(&config.provider)?;
    check_session_context(&paths::session_context())?;
    let mailbox = Rc::new(Mailbox::in_dir(&paths::workspace()));
    log(&format!("Starting v2 agent-runner (provider: {provider_name})"));
    ensure_scaffold(&paths::agent_dir())?;

    let ca = std::env::var_os("NODE_EXTRA_CA_CERTS").filter(|path| !path.is_empty()).map(PathBuf::from);
    let home = std::env::home_dir().unwrap_or_default();
    trust_gateway_ca(ca.as_deref(), &home, certutil, log);

    // The rest of what the agent is told is in the project document, which the host writes.
    // This part changes while the group stays the same.
    let mode = match session::task_series_id(&mailbox)? {
        Some(id) => SessionMode::Task { id },
        None => SessionMode::Chat,
    };
    let instructions = system_prompt_addendum(config.assistant_name.as_deref(), &mode, &mailbox.destinations()?);

    let program = std::env::current_exe()?.to_string_lossy().into_owned();
    let mut mcp_servers = vec![(
        "nanoclaw".to_string(),
        McpServer::Stdio {
            command: program.clone(),
            args: vec!["mcp".into()],
            env: Map::new(),
            plugin_root: None,
            cwd: None,
            rest: Map::new(),
        },
    )];
    for (name, server) in config.mcp_servers {
        let what = match &server {
            McpServer::Http(_) => "HTTP",
            McpServer::Stdio { command, .. } => command,
        };
        log(&format!("Additional MCP server: {name} ({what})"));
        mcp_servers.retain(|(known, _)| *known != name);
        mcp_servers.push((name, server.resolve_plugin()));
    }

    let options = provider::Options {
        assistant_name: config.assistant_name,
        mcp_servers,
        additional_directories: extra_directories()?,
        model: config.model,
        effort: config.effort,
        speed: config.speed,
    };
    let provider = provider::create(provider_name, options, mailbox.clone())?;
    provider.register_memory_hook(&MemoryHook::new(&program).with_budget(provider.traits().memory_budget));
    poll_loop::run(&Runner {
        commits: mailbox.host_commits(),
        mailbox,
        provider,
        provider_name,
        batch_limit: config.max_messages_per_prompt,
        clock: Clock::from_env(),
        cwd: paths::agent_dir(),
        instructions: Some(instructions),
        finished_scripts: Default::default(),
    })
    .await
}

/// What the operator has mounted for this group.
fn extra_directories() -> Result<Vec<PathBuf>> {
    let base = paths::workspace().join("extra");
    if !base.exists() {
        return Ok(Vec::new());
    }
    let mut found = Vec::new();
    for entry in std::fs::read_dir(base)? {
        let path = entry?.path();
        if path.is_dir() {
            found.push(path);
        }
    }
    found.sort();
    if !found.is_empty() {
        let names: Vec<String> = found.iter().map(|path| path.display().to_string()).collect();
        log(&format!("Additional directories: {}", names.join(", ")));
    }
    Ok(found)
}

async fn mcp() -> Result<()> {
    check_session_context(&paths::session_context())?;
    let tools = Tools {
        mailbox: Rc::new(Mailbox::in_dir(&paths::workspace())),
        agent_dir: paths::agent_dir(),
        outbox: paths::workspace().join("outbox"),
    };
    serve(tools, BufReader::new(tokio::io::stdin()), std::io::stdout()).await
}

fn memory_hook(args: &[String]) -> Result<()> {
    let mut input = Vec::new();
    std::io::stdin().read_to_end(&mut input)?;
    let base = args.first().map_or_else(paths::agent_dir, PathBuf::from);
    let budget = args.get(1).and_then(|budget| budget.parse().ok()).filter(|budget| *budget > 0);
    if let Some(text) = session_start(&String::from_utf8_lossy(&input), &base, budget.unwrap_or(HOOK_BUDGET)) {
        println!("{text}");
    }
    Ok(())
}

fn print_compact_instructions() -> Result<()> {
    let mailbox = Mailbox::in_dir(&paths::workspace());
    let names: Vec<String> = mailbox.destinations()?.into_iter().map(|destination| destination.name).collect();
    println!("{}", compact_instructions(&names, session::task_series_id(&mailbox)?.as_deref()));
    Ok(())
}
