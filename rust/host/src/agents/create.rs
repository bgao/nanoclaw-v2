//! An agent creates another one, which it can then write to.
use crate::approvals::Request;
use crate::db::agent_groups::AgentGroup;
use crate::db::destinations::{AgentDestination, TargetType, normalize_name};
use crate::db::sessions::Session;
use crate::guard::Decision;
use crate::host::Host;
use crate::templates;
use anyhow::Result;
use jsrt::{Value, date, json};
use nanoclaw_core::card_text::quote_for_card;
use nanoclaw_core::group_folder::{assert_valid_group_folder, new_group_folder};
use nanoclaw_core::{id, log};
use std::rc::Rc;

fn template_of(payload: &Value) -> Option<&str> {
    payload["template"].as_str().filter(|template| !template.is_empty())
}

impl Host {
    /// ts: src/modules/agent-to-agent/create-agent.ts#validateCreateAgent
    ///
    /// An error is for the agent.
    pub(crate) fn check_new_agent(&self, payload: &Value, session: &Session) -> Result<Result<(), String>> {
        let name = payload["name"].as_str().unwrap_or_default();
        if name.is_empty() {
            return Ok(Err("create_agent failed: name is required.".into()));
        }
        if let Some(template) = payload.get("template").filter(|template| !template.is_null())
            && !template.as_str().is_some_and(templates::is_ref)
        {
            return Ok(Err(format!(
                "create_agent failed: \"{}\" is not a template ref. Refs look like \"sales/sdr\"; list them with \
                 `ncl templates list`.",
                jsrt::json::to_text(template)
            )));
        }
        if self.db.agent_group(&session.agent_group_id)?.is_none() {
            let fields = json!({"sessionAgentGroup": session.agent_group_id, "name": name});
            log::warn("create_agent failed: missing source group", fields);
            return Ok(Err("create_agent failed: source agent group not found.".into()));
        }
        let base = normalize_name(name);
        if self.db.destination(&session.agent_group_id, &base)?.is_some() {
            return Ok(Ok(()));
        }
        Ok(assert_valid_group_folder(&base, &base).map_err(|error| refusal(name, &error)))
    }

    /// ts: src/modules/agent-to-agent/guard.ts#agentsCreate
    pub(crate) fn may_create_agent(&self, session: &Session) -> Result<Decision> {
        let config = self.db.container_config(&session.agent_group_id)?;
        let is_trusted = config.is_some_and(|config| config.cli_scope == "global");
        Ok(if is_trusted { Decision::Allow } else { Decision::HOLD })
    }

    /// ts: src/modules/agent-to-agent/create-agent.ts#{requestCreateAgentHold,createAgentHoldPayload,templateApprovalNote}
    pub(crate) async fn ask_for_agent(self: &Rc<Self>, payload: &Value, session: &Session) -> Result<()> {
        let Some(parent) = self.db.agent_group(&session.agent_group_id)? else { return Ok(()) };
        let name = payload["name"].as_str().unwrap_or_default();
        let mut held = json!({"name": name, "instructions": payload["instructions"].as_str()});
        let mut note = String::new();
        if let Some(template) = template_of(payload) {
            held = json!({"name": name, "instructions": null, "template": template});
            let source = if templates::local_dir(&self.config.templates_dir(), template).is_ok_and(|dir| dir.is_some())
            {
                "already on this machine"
            } else {
                "downloaded from the public template library"
            };
            note = format!(" It will be built from the template \"{template}\" ({source}).");
        }
        self.request_approval(Request {
            session,
            agent_name: &parent.name,
            action: "create_agent",
            payload: held,
            title: format!("Create agent: {}", quote_for_card(name)),
            question: format!(
                "Agent {} wants to create a new sub-agent {} (a new agent group with its own workspace and \
                 container).{note} Approve?",
                quote_for_card(&parent.name),
                quote_for_card(name)
            ),
            approver: None,
        })
        .await
    }

    /// ts: src/modules/agent-to-agent/create-agent.ts#createAgent
    pub(crate) async fn create_agent(self: &Rc<Self>, payload: &Value, session: &Session) -> Result<()> {
        let name = payload["name"].as_str().unwrap_or_default();
        let Some(parent) = self.db.agent_group(&session.agent_group_id)? else { return Ok(()) };
        let local_name = normalize_name(name);
        if self.db.destination(&parent.id, &local_name)?.is_some() {
            let what =
                format!("Cannot create agent \"{name}\": you already have a destination named \"{local_name}\".");
            return self.notify_agent(session, &what).await;
        }
        let config = self.db.container_config(&parent.id)?;
        let provider = config.and_then(|config| config.provider).unwrap_or_else(|| "claude".into());
        let folder = match self.free_group_folder(&local_name) {
            Ok(folder) => folder,
            Err(error) => return self.notify_agent(session, &refusal(name, &error)).await,
        };
        let mut from = String::new();
        let mut notices = String::new();
        let mut fields = json!({"name": name, "localName": local_name, "parent": parent.id});
        let group = if let Some(template) = template_of(payload) {
            let fetched = match self.ensure_template(template).await {
                Ok(fetched) => fetched,
                Err(error) => {
                    let fields = json!({"template": template, "err": log::err(&error)});
                    log::warn("create_agent template fetch failed", fields);
                    let what = format!(
                        "Cannot create agent \"{name}\" from template \"{template}\": {error}. Nothing was created."
                    );
                    return self.notify_agent(session, &what).await;
                }
            };
            let stamped = match self.create_from_template(template, Some(name), None, Some(&provider)) {
                Ok(stamped) => stamped,
                Err(error) => {
                    let fields = json!({"template": template, "err": log::err(&error)});
                    log::error("create_agent template stamp failed", fields);
                    let what = format!(
                        "Cannot create agent \"{name}\": template \"{template}\" could not be applied: {error}."
                    );
                    return self.notify_agent(session, &what).await;
                }
            };
            from = format!(" from template \"{template}\"");
            fields["template"] = json!(template);
            fields["fetched"] = json!(fetched.is_some());
            if !stamped.report.is_empty() {
                notices = format!("\n{}", stamped.report.join("\n"));
            }
            stamped.group
        } else {
            let group = AgentGroup {
                id: id::stamped("ag"),
                name: name.into(),
                folder,
                agent_provider: None,
                created_at: date::now_iso(),
            };
            self.db.create_agent_group(&group)?;
            self.init_group_files(&group, payload["instructions"].as_str(), Some(&provider))?;
            group
        };
        self.introduce(&parent.id, &local_name, &group.id, session)?;
        fields["agentGroupId"] = json!(group.id);
        log::info("Agent group created", fields);
        let what = format!(
            "Agent \"{local_name}\" created{from}. You can now message it with send_message({{ to: \"{local_name}\", \
             ... }}).{notices}"
        );
        self.notify_agent(session, &what).await
    }

    /// A folder name for a new group that nothing uses yet.
    pub(crate) fn free_group_folder(&self, base: &str) -> Result<String> {
        let is_taken = |folder: &str| Ok(self.db.agent_group_by_folder(folder)?.is_some());
        new_group_folder(&self.config.groups_dir(), base, is_taken)
    }

    /// Let the two agents write to each other.
    fn introduce(&self, parent: &str, local_name: &str, child: &str, session: &Session) -> Result<()> {
        let created_at = date::now_iso();
        let link = |from: &str, name: &str, to: &str| {
            self.db.create_destination(&AgentDestination {
                agent_group_id: from.into(),
                local_name: name.into(),
                target_type: TargetType::Agent,
                target_id: to.into(),
                created_at: created_at.clone(),
            })
        };
        link(parent, local_name, child)?;
        let mut name = String::from("parent");
        let mut count = 2;
        while self.db.destination(child, &name)?.is_some() {
            name = format!("parent-{count}");
            count += 1;
        }
        link(child, &name, parent)?;
        self.write_destinations(&session.agent_group_id, &session.id)
    }
}

fn refusal(name: &str, error: &anyhow::Error) -> String {
    log::warn("create_agent refused: invalid folder", json!({"name": name, "err": error.to_string()}));
    format!("Cannot create agent \"{name}\": {error}. Nothing was created.")
}
