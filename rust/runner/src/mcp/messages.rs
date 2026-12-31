//! Tools that send to a named destination, or change what was sent.
//!
//! The host checks every send again: this process is the agent's, and not to be trusted.
use super::{Answer, Args, Tools, log};
use crate::destinations::{address, is_agent, names};
use crate::mailbox::draft;
use crate::message_id;
use crate::session::{Route, destination_thread, reply_route};
use anyhow::{Context, Result};
use jsrt::Value;
use nanoclaw_core::attachments::is_safe_attachment_name;
use nanoclaw_core::mailbox::OutboundWrite;

impl Tools {
    fn destination_names(&self) -> Result<String> {
        let all = self.mailbox.destinations()?;
        Ok(if all.is_empty() { "(none)".into() } else { names(&all) })
    }

    /// Where a send to `name` goes. Its thread is found as the poll loop finds it, so a tool
    /// and a `<message>` block end up in the same one.
    fn route_to(&self, name: &str) -> Result<std::result::Result<Route, String>> {
        let Some(destination) = self.mailbox.destination_by_name(name)? else {
            return Ok(Err(format!(r#"Unknown destination "{name}". Known: {}"#, self.destination_names()?)));
        };
        let replying_to = reply_route(&self.mailbox)?;
        let (channel, platform) = address(&destination);
        let thread = if is_agent(&destination) {
            None
        } else {
            destination_thread(&self.mailbox, channel, platform, replying_to.as_ref()).and_then(|(thread, _)| thread)
        };
        Ok(Ok(Route {
            in_reply_to: replying_to.and_then(|route| route.in_reply_to),
            channel_type: Some(channel.into()),
            platform_id: Some(platform.into()),
            thread_id: thread,
        }))
    }

    /// ts: container/agent-runner/src/mcp-tools/core.ts#sendMessage
    pub(super) fn send_message(&self, args: &Args) -> Result<Answer> {
        let Some(to) = args.text("to") else {
            return Ok(Err(format!("to is required. Options: {}", self.destination_names()?)));
        };
        let Some(text) = args.text("text") else { return Ok(Err("text is required".into())) };
        let route = match self.route_to(to)? {
            Ok(route) => route,
            Err(problem) => return Ok(Err(problem)),
        };
        let sequence =
            self.mailbox.write_message_out(&crate::poll_loop::reply(&route, &jsrt::json!({ "text": text })))?;
        log(&format!("send_message: #{sequence} → {to}"));
        Ok(Ok(format!("Message sent to {to} (id: {sequence})")))
    }

    /// ts: container/agent-runner/src/mcp-tools/core.ts#sendFile
    pub(super) fn send_file(&self, args: &Args) -> Result<Answer> {
        let Some(to) = args.text("to") else {
            return Ok(Err(format!("to is required. Options: {}", self.destination_names()?)));
        };
        let Some(path) = args.text("path") else { return Ok(Err("path is required".into())) };
        let route = match self.route_to(to)? {
            Ok(route) => route,
            Err(problem) => return Ok(Err(problem)),
        };
        let source = self.agent_dir.join(path);
        if !source.exists() {
            return Ok(Err(format!("File not found: {path}")));
        }
        let name = match args.text("filename") {
            Some(name) => name.into(),
            None => source.file_name().unwrap_or_default().to_string_lossy().into_owned(),
        };
        if !is_safe_attachment_name(&name) {
            return Ok(Err(format!("filename must be a plain file name: {name}")));
        }
        let message =
            crate::poll_loop::reply(&route, &jsrt::json!({ "text": args.text("text").unwrap_or(""), "files": [name] }));
        let outbox = self.outbox.join(&message.id);
        std::fs::create_dir_all(&outbox)?;
        std::fs::copy(&source, outbox.join(&name)).with_context(|| format!("cannot copy {path}"))?;
        self.mailbox.write_message_out(&message)?;
        log(&format!("send_file: {} → {to} ({name})", message.id));
        Ok(Ok(format!("File sent to {to} (id: {}, filename: {name})", message.id)))
    }

    /// ts: container/agent-runner/src/mcp-tools/core.ts#editMessage
    pub(super) fn edit_message(&self, args: &Args) -> Result<Answer> {
        let (Some(sequence), Some(text)) = (args.message(), args.text("text")) else {
            return Ok(Err("messageId and text are required".into()));
        };
        let changed =
            self.change(sequence, |id| jsrt::json!({ "operation": "edit", "messageId": id, "text": text }))?;
        Ok(changed.map(|()| format!("Message edit queued for #{sequence}")))
    }

    /// ts: container/agent-runner/src/mcp-tools/core.ts#addReaction
    pub(super) fn add_reaction(&self, args: &Args) -> Result<Answer> {
        let (Some(sequence), Some(emoji)) = (args.message(), args.text("emoji")) else {
            return Ok(Err("messageId and emoji are required".into()));
        };
        let changed =
            self.change(sequence, |id| jsrt::json!({ "operation": "reaction", "messageId": id, "emoji": emoji }))?;
        Ok(changed.map(|()| format!("Reaction queued for #{sequence}")))
    }

    /// Queue an operation on an earlier message, in the chat it is in.
    fn change(&self, sequence: i64, operation: impl Fn(&str) -> Value) -> Result<std::result::Result<(), String>> {
        let Some(id) = self.mailbox.message_id_by_seq(sequence)? else {
            return Ok(Err(format!("Message #{sequence} not found")));
        };
        let route = self.mailbox.routing_by_seq(sequence)?;
        let is_set = |field: &Option<String>| field.as_ref().is_some_and(|field| !field.is_empty());
        let Some(route) = route.filter(|route| is_set(&route.channel_type) && is_set(&route.platform_id)) else {
            return Ok(Err(format!("Cannot determine destination for message #{sequence}")));
        };
        self.mailbox.write_message_out(&OutboundWrite {
            platform_id: Some(route.platform_id),
            channel_type: Some(route.channel_type),
            thread_id: Some(route.thread_id),
            ..draft(message_id(), "chat", &operation(&id))
        })?;
        log(&format!("changed #{sequence} ({id})"));
        Ok(Ok(()))
    }
}
