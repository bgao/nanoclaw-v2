//! Runs a command for whoever asked, the owner's terminal or an agent.
use super::Args;
use super::guard::is_own_wiring;
use super::help::{HELP, overview, resource_help, verb_help};
use super::resource::{Access, Operation, Resource, Run, Verb, operation_args};
use super::resources::RESOURCES;
use crate::approvals::Request;
use crate::db::pending::PendingApproval;
use crate::db::sessions::Session;
use crate::guard::Decision;
use crate::host::Host;
use crate::sessions::NewMessage;
use anyhow::{Context, Result};
use jsrt::regex::{self, Regex};
use jsrt::string;
use jsrt::{Map, Value, json};
use nanoclaw_core::ask_question::{MAX_CARD_QUESTION_LENGTH, card_question_too_long};
use nanoclaw_core::card_text::{escape_invisibles, quote_for_card};
use nanoclaw_core::cli::localize_iso_timestamps;
use nanoclaw_core::cli::normalize_args;
use nanoclaw_core::cli::{CallerContext, ErrorCode, FrameError, RequestFrame, ResponseFrame};
use nanoclaw_core::log;
use nanoclaw_core::mailbox::InboundKind;
use std::rc::Rc;
use std::sync::LazyLock;

/// ts: src/cli/registry.ts#CommandDef
#[derive(Clone, Copy)]
pub enum Command {
    Help,
    /// For the setup scripts.
    Status,
    ResourceHelp(&'static Resource),
    Generic(&'static Resource, Verb),
    Own(&'static Resource, &'static Operation),
}

impl Command {
    /// Every command, by name.
    pub fn all() -> Vec<Self> {
        let mut all = vec![Self::Help, Self::Status];
        for resource in RESOURCES {
            let generic = Verb::ALL.into_iter().filter(|verb| resource.generic_access(*verb).is_some());
            all.extend(generic.map(|verb| Self::Generic(resource, verb)));
            all.extend(resource.operations.iter().map(|operation| Self::Own(resource, operation)));
            all.push(Self::ResourceHelp(resource));
        }
        all.sort_by(|a, b| string::compare(&a.name(), &b.name()));
        all
    }
    pub fn find(name: &str) -> Option<Self> {
        Self::all().into_iter().find(|command| command.name() == name)
    }

    pub fn name(&self) -> String {
        match self {
            Self::Help => "help".into(),
            Self::Status => "status".into(),
            Self::ResourceHelp(resource) => format!("{}-help", resource.plural),
            Self::Generic(resource, verb) => format!("{}-{}", resource.plural, verb.as_str()),
            Self::Own(resource, operation) => format!("{}-{}", resource.plural, operation.verb.replace(' ', "-")),
        }
    }
    pub fn resource(&self) -> Option<&'static Resource> {
        match self {
            Self::Help | Self::Status => None,
            Self::ResourceHelp(resource) | Self::Generic(resource, _) | Self::Own(resource, _) => Some(resource),
        }
    }
    pub fn access(&self) -> Access {
        match self {
            Self::Generic(resource, verb) => resource.generic_access(*verb).unwrap_or(Access::Approval),
            Self::Own(_, operation) => operation.access,
            _ => Access::Open,
        }
    }
    pub fn is_host_only(&self) -> bool {
        matches!(self, Self::Status) || matches!(self, Self::Own(_, operation) if operation.is_host_only)
    }

    /// ts: src/cli/dispatch.ts#commandHelp
    fn help(&self) -> String {
        match self {
            Self::Help => HELP.into(),
            Self::Status => "Show the running host process and connected channel adapters.".into(),
            Self::ResourceHelp(resource) => {
                let Resource { name, plural, .. } = resource;
                format!("Show {name} resource details; `{plural} help <verb>` for one verb in depth.")
            }
            Self::Generic(resource, verb) => verb_help(resource, verb.as_str()).unwrap_or_default(),
            Self::Own(resource, operation) => verb_help(resource, operation.verb).unwrap_or_default(),
        }
    }
}

/// The command, also when an id with dashes was joined to its name. What is left is that id.
fn find_with_id(name: &str) -> Option<(Command, Option<String>)> {
    if let Some(command) = Command::find(name) {
        return Some((command, None));
    }
    let mut end = name.len();
    while let Some(dash) = name[..end].rfind('-').filter(|dash| *dash > 0) {
        end = dash;
        if let Some(command) = Command::find(&name[..end]) {
            return Some((command, Some(name[end + 1..].into())));
        }
    }
    None
}

/// ts: src/cli/dispatch.ts#unknownCommandMessage
fn unknown_command(name: &str) -> String {
    let parts: Vec<&str> = name.split('-').collect();
    for end in (1..=parts.len()).rev() {
        let prefix = parts[..end].join("-");
        if let Some(resource) = RESOURCES.iter().find(|resource| resource.plural == prefix) {
            return format!(
                "no command \"{name}\" — verbs for {prefix}: {}. Run `ncl {prefix} help <verb>` for flags and examples.",
                resource.verbs().join(", ")
            );
        }
    }
    let known: Vec<String> =
        Command::all().iter().filter(|command| !matches!(command, Command::Status)).map(Command::name).collect();
    // The first of the nearest.
    let nearest = known.iter().map(|known| (edits(name, known), known)).min_by_key(|(edits, _)| *edits);
    let hint = match nearest.filter(|(edits, _)| *edits < 3) {
        Some((_, known)) => format!(" — did you mean \"{known}\"?"),
        None => String::new(),
    };
    format!("no command \"{name}\"{hint} Run `ncl help`.")
}

/// ts: src/cli/dispatch.ts#editDistance
fn edits(a: &str, b: &str) -> usize {
    let b: Vec<u16> = b.encode_utf16().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, x) in a.encode_utf16().enumerate() {
        let mut diagonal = std::mem::replace(&mut row[0], i + 1);
        for (j, y) in b.iter().enumerate() {
            let above = row[j + 1];
            row[j + 1] = (above + 1).min(row[j] + 1).min(diagonal + usize::from(x != *y));
            diagonal = above;
        }
    }
    row[b.len()]
}

type Failure = (ErrorCode, String);
fn failed(code: ErrorCode) -> impl Fn(anyhow::Error) -> Failure {
    move |error| (code, error.to_string())
}

impl Host {
    /// ts: src/cli/dispatch.ts#dispatch
    pub(super) async fn dispatch(
        self: &Rc<Self>,
        request: RequestFrame,
        caller: &CallerContext,
        grant: Option<&PendingApproval>,
    ) -> ResponseFrame {
        let id = request.id.clone();
        match self.try_dispatch(request, caller, grant).await {
            Ok((data, human)) => ResponseFrame::Ok { id, ok: true, data: Some(data), human },
            Err((code, message)) => {
                let error = FrameError { code: code.as_str().into(), message };
                ResponseFrame::Err { id, ok: false, error }
            }
        }
    }

    async fn try_dispatch(
        self: &Rc<Self>,
        request: RequestFrame,
        caller: &CallerContext,
        grant: Option<&PendingApproval>,
    ) -> Result<(Value, Option<String>), Failure> {
        let mut args = normalize_args(&Value::Object(request.args.clone())).map_err(failed(ErrorCode::InvalidArgs))?;
        let Some((command, joined_id)) = find_with_id(&request.command) else {
            return Err((ErrorCode::UnknownCommand, unknown_command(&request.command)));
        };
        if let Some(id) = joined_id
            && args.get("id").is_none_or(Value::is_null)
        {
            args.insert("id".into(), json!(id));
        }
        let name = command.name();
        let mut is_scoped = false;
        if let CallerContext::Agent { agent_group_id, messaging_group_id, .. } = caller {
            let scope = self.cli_scope(agent_group_id).map_err(failed(ErrorCode::HandlerError))?;
            is_scoped = scope != "global";
            if scope == "group" {
                self.fill_in_scope(&command, &mut args, agent_group_id, messaging_group_id)?;
            }
        }
        let decision = self.may_run(&command, &args, caller);
        let covers = |payload: &Value| payload["frame"]["command"] == name.as_str();
        let decision = self.settle("cli_command", decision, grant, covers);
        if let Decision::Deny(reason) = decision {
            return Err((ErrorCode::Forbidden, reason));
        }
        if args.get("help") == Some(&json!(true)) {
            let help = command.help();
            return Ok((json!(help), Some(help)));
        }
        if let Decision::Hold { .. } = decision {
            let frame = RequestFrame { id: request.id, command: name, args };
            return Err(self.ask_for_command(&frame, caller).await);
        }
        self.run_command(command, args, caller, is_scoped).await
    }

    /// Point a command at the agent's own group.
    fn fill_in_scope(
        &self,
        command: &Command,
        args: &mut Map<String, Value>,
        own: &str,
        messaging_group_id: &str,
    ) -> Result<(), Failure> {
        let name = command.name();
        let resource = command.resource().map_or("", |resource| resource.plural);
        let mut fill = |key: &str| {
            if args.get(key).is_none_or(Value::is_null) {
                args.insert(key.into(), json!(own));
            }
        };
        fill("agent_group_id");
        fill("group");
        if resource == "groups" || resource == "destinations" {
            fill("id");
        }
        if is_own_wiring(&name) && args.get("help") != Some(&json!(true)) {
            let wiring = self.db.wiring_between(messaging_group_id, own).map_err(failed(ErrorCode::HandlerError))?;
            let none = || (ErrorCode::Forbidden, "Wiring not found for this conversation.".into());
            args.insert("id".into(), json!(wiring.ok_or_else(none)?.id));
        }
        if let Some(id) = args.get("id").and_then(Value::as_str)
            && (name == "sessions-get" || name == "sessions-history")
        {
            let session = self.db.session(id).map_err(failed(ErrorCode::HandlerError))?;
            if session.is_none_or(|session| session.agent_group_id != own) {
                return Err((ErrorCode::HandlerError, format!("session not found: {id}")));
            }
        }
        Ok(())
    }

    /// Ask an admin. The answer for the agent, which is never the result.
    async fn ask_for_command(self: &Rc<Self>, frame: &RequestFrame, caller: &CallerContext) -> Failure {
        static PLAIN: LazyLock<Regex> = LazyLock::new(|| regex::literal(r"^[\w-]+$", ""));
        let ask = async {
            let CallerContext::Agent { session_id, agent_group_id, messaging_group_id, thread_id } = caller else {
                return Ok((ErrorCode::Forbidden, format!("\"{}\" requires admin approval", frame.command)));
            };
            let Some(session) = self.db.session(session_id)? else {
                return Ok((ErrorCode::HandlerError, "Session not found.".into()));
            };
            let agent = self.db.agent_group(agent_group_id)?;
            let agent_name = agent.map_or_else(|| agent_group_id.clone(), |agent| agent.name);
            let mut line = format!("ncl {}", frame.command);
            for (key, value) in &frame.args {
                let key = if regex::test(&PLAIN, key) { key.clone() } else { jsrt::json::quote(key) };
                line += &format!(" --{key} {}", jsrt::json::stringify(value));
            }
            let title = format!("CLI: {}", frame.command);
            let name = quote_for_card(&agent_name);
            let question = format!("Agent {name} wants to run:\n```\n{}\n```", escape_invisibles(&line));
            if let Some(problem) = card_question_too_long(&title, &question, MAX_CARD_QUESTION_LENGTH) {
                let what = format!("{problem}. Shorten the arguments and try again.");
                return Ok((ErrorCode::InvalidArgs, what));
            }
            let context = json!({"caller": "agent", "sessionId": session_id, "agentGroupId": agent_group_id,
                "messagingGroupId": messaging_group_id, "threadId": thread_id});
            self.request_approval(Request {
                session: &session,
                agent_name: &agent_name,
                action: "cli_command",
                payload: json!({"frame": frame, "callerContext": context}),
                title,
                question,
                approver: None,
            })
            .await?;
            let what = "Approval request sent to admin. You will be notified of the result.";
            Ok((ErrorCode::ApprovalPending, what.into()))
        };
        ask.await.unwrap_or_else(failed(ErrorCode::HandlerError))
    }

    async fn run_command(
        self: &Rc<Self>,
        command: Command,
        args: Map<String, Value>,
        caller: &CallerContext,
        is_scoped: bool,
    ) -> Result<(Value, Option<String>), Failure> {
        let handler_error = failed(ErrorCode::HandlerError);
        let own_group = match caller {
            CallerContext::Agent { agent_group_id, .. } => Some(agent_group_id.as_str()),
            CallerContext::Host => None,
        };
        let data = match command {
            Command::Help => json!(overview(is_scoped)),
            Command::Status => self.status().map_err(handler_error)?,
            Command::ResourceHelp(resource) => {
                json!(resource_help(resource, &Args(args), own_group, is_scoped).map_err(handler_error)?)
            }
            Command::Generic(resource, verb) => {
                let data = self.run_generic(resource, verb, &Args(args)).map_err(handler_error)?;
                match own_group.filter(|_| is_scoped && matches!(verb, Verb::List | Verb::Get)) {
                    Some(own) => only_own(resource, data, own)?,
                    None => data,
                }
            }
            Command::Own(resource, operation) => {
                let args = operation_args(resource, operation, args).map_err(failed(ErrorCode::InvalidArgs))?;
                let data = match operation.run {
                    Run::Now(run) => run(self, &args, caller),
                    Run::Later(run) => run(self, &args, caller).await,
                };
                let data = data.map_err(handler_error)?;
                let human = operation.human.map(|human| human(self, &data));
                return Ok((data, human));
            }
        };
        Ok((data, None))
    }

    /// ts: src/cli/commands/status.ts
    fn status(&self) -> Result<Value> {
        let channels: Vec<Value> = self
            .channels
            .active()
            .iter()
            .map(|channel| {
                json!({"instance": channel.key, "type": channel.channel_type, "connected": channel.is_connected()})
            })
            .collect();
        Ok(json!({"pid": std::process::id(), "started_at": self.started_at, "instance_id": self.instance_id,
            "project_root": self.config.root().canonicalize()?.to_string_lossy(),
            "webhook": self.channels.webhook(), "channels": channels}))
    }

    /// ts: src/cli/delivery-action.ts
    ///
    /// Run a command that an agent wrote to its outbox, and put the answer in its inbox.
    pub(crate) async fn answer_cli_request(self: &Rc<Self>, content: &Value, session: &Session) -> Result<()> {
        let text = |key: &str| content[key].as_str().filter(|text| !text.is_empty());
        let (Some(request_id), Some(command)) = (text("requestId"), text("command")) else {
            log::warn("cli_request missing requestId or command", json!({"sessionId": session.id}));
            return Ok(());
        };
        let request = RequestFrame {
            id: request_id.into(),
            command: command.into(),
            args: content["args"].as_object().cloned().unwrap_or_default(),
        };
        let caller = CallerContext::Agent {
            session_id: session.id.clone(),
            agent_group_id: session.agent_group_id.clone(),
            messaging_group_id: session.messaging_group_id.clone().unwrap_or_default(),
            thread_id: self.caller_thread(session, text("inReplyTo"))?,
        };
        let fields = json!({"requestId": request_id, "command": command, "sessionId": session.id});
        log::info("CLI request from agent", fields);
        let response = self.dispatch(request, &caller, None).await;
        let content = json!({"type": "cli_response", "requestId": request_id, "frame": response});
        let mut answer = NewMessage::new(format!("cli-resp-{request_id}"), InboundKind::System, content.to_string());
        answer.trigger = false;
        self.write_session_message(&session.agent_group_id, &session.id, answer)?;
        let fields = json!({"requestId": request_id, "ok": response.is_ok(), "sessionId": session.id});
        log::info("CLI response written", fields);
        Ok(())
    }

    /// The thread of the message that the agent is answering, if it is in the session's own chat.
    fn caller_thread(&self, session: &Session, in_reply_to: Option<&str>) -> Result<Option<String>> {
        let Some(chat) = &session.messaging_group_id else { return Ok(None) };
        let mailbox = self.existing_mailbox(&session.agent_group_id, &session.id)?;
        let route = in_reply_to.zip(mailbox).map(|(id, mailbox)| mailbox.inbound_route(id)).transpose()?.flatten();
        let Some(route) = route.filter(|route| route.channel_type.as_deref() != Some("agent")) else {
            return Ok(session.thread_id.clone());
        };
        let chat = self.db.messaging_group(chat)?.filter(|chat| {
            route.channel_type.as_ref() == Some(&chat.channel_type)
                && route.platform_id.as_ref() == Some(&chat.platform_id)
        });
        Ok(chat.and(route.thread_id))
    }

    /// Run a command that an admin approved, and tell the agent.
    pub(crate) async fn run_approved_command(
        self: &Rc<Self>,
        session: &Session,
        payload: Value,
        approval: &PendingApproval,
    ) -> Result<()> {
        let frame: RequestFrame = serde_json::from_value(payload["frame"].clone())?;
        let command = frame.command.clone();
        let caller = caller_of(&payload["callerContext"]).context("the request does not say which agent made it")?;
        let text = match self.dispatch(frame, &caller, Some(approval)).await {
            ResponseFrame::Ok { data, .. } => {
                let data = localize_iso_timestamps(&data.unwrap_or_default(), &self.config.timezone());
                let data = match data {
                    Value::String(text) => text,
                    data => jsrt::json::stringify_pretty(&data, 2),
                };
                format!("Your `ncl {command}` request was approved and executed.\n\n{data}")
            }
            ResponseFrame::Err { error, .. } => {
                format!("Your `ncl {command}` request was approved but failed: {}", error.message)
            }
        };
        self.leave_note(session, "appr-note", &text)
    }
}

/// ts: src/cli/dispatch.ts#parseCallerContext
fn caller_of(value: &Value) -> Option<CallerContext> {
    let text = |key: &str| value[key].as_str().map(String::from);
    if value["caller"] != "agent" {
        return None;
    }
    Some(CallerContext::Agent {
        session_id: text("sessionId")?,
        agent_group_id: text("agentGroupId")?,
        messaging_group_id: text("messagingGroupId")?,
        thread_id: text("threadId"),
    })
}

/// Leave out other groups' rows.
fn only_own(resource: &Resource, data: Value, own: &str) -> Result<Value, Failure> {
    let Some(field) = resource.scope_field else {
        let why = format!("\"{}\" is not available in group scope.", resource.plural);
        return Err((ErrorCode::Forbidden, why));
    };
    match data {
        Value::Array(rows) => Ok(rows.into_iter().filter(|row| row[field] == own).collect()),
        row if row[field] == own => Ok(row),
        _ => Err((ErrorCode::Forbidden, "Resource belongs to a different agent group.".into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // verifies: src/cli/dispatch.ts#dispatch
    #[tokio::test]
    async fn an_agent_sees_only_its_own_group() {
        tokio::task::LocalSet::new().run_until(check_scope()).await;
    }
    async fn check_scope() {
        let host = crate::host::testing::host();
        host.create_test_group("ag-1");
        host.create_test_group("ag-2");
        let (session, _) = host.resolve_session("ag-1", None, None, "agent-shared").unwrap();
        let agent = CallerContext::Agent {
            session_id: session.id,
            agent_group_id: "ag-1".into(),
            messaging_group_id: String::new(),
            thread_id: None,
        };
        let run = async |caller: &CallerContext, command: &str, args: Value| {
            let args = args.as_object().unwrap().clone();
            let request = RequestFrame { id: "1".into(), command: command.into(), args };
            json!(host.dispatch(request, caller, None).await)
        };
        let all = run(&CallerContext::Host, "groups-list", json!({})).await;
        assert_eq!(all["data"].as_array().unwrap().len(), 2);
        let own = run(&agent, "groups-list", json!({})).await;
        assert_eq!(own["data"].as_array().unwrap().len(), 1);
        assert_eq!(run(&agent, "groups-get", json!({"id": "ag-2"})).await["error"]["code"], "forbidden");
        assert_eq!(run(&agent, "users-list", json!({})).await["error"]["code"], "forbidden");
        let changed = run(&agent, "groups-config-update", json!({"cli-scope": "global"})).await;
        assert_eq!(changed["error"]["message"], "Cannot change cli_scope from a group-scoped agent.");
        // Nobody can approve it here, and it must not run.
        run(&agent, "groups-update", json!({"name": "new"})).await;
        assert_eq!(host.db.agent_group("ag-1").unwrap().unwrap().name, "ag-1");
        // An id with dashes is typed as part of the command.
        assert_eq!(run(&CallerContext::Host, "groups-get-ag-2", json!({})).await["data"]["id"], "ag-2");
        let unknown = run(&CallerContext::Host, "hlep", json!({})).await;
        assert_eq!(unknown["error"]["message"], "no command \"hlep\" — did you mean \"help\"? Run `ncl help`.");
    }
}
