//! What an agent can ask of the host itself, and who has to agree first.
use crate::db::pending::PendingApproval;
use crate::db::sessions::Session;
use crate::guard::Decision;
use crate::host::Host;
use anyhow::Result;
use jsrt::{Value, json};
use nanoclaw_core::log;
use std::rc::Rc;

impl Host {
    /// ts: src/delivery.ts#handleSystemAction
    pub(crate) async fn run_system_action(self: &Rc<Self>, content: Value, session: &Session) -> Result<()> {
        let action = content["action"].as_str().unwrap_or_default().to_string();
        log::info("System action from agent", json!({"sessionId": session.id, "action": action}));
        match action.as_str() {
            "cli_request" => self.answer_cli_request(&content, session).await,
            "create_agent" | "install_packages" | "add_mcp_server" => {
                self.run_guarded_action(&action, content, session, None).await
            }
            _ => {
                log::warn("Unknown system action", json!({"action": action}));
                Ok(())
            }
        }
    }

    /// ts: src/delivery-guard.ts#runGuarded
    /// ts: src/delivery.ts#reenterGuardedDeliveryAction
    ///
    /// Check the request, ask whoever has to approve it, and do it. Approved requests come here
    /// again with their `grant`.
    pub(crate) async fn run_guarded_action(
        self: &Rc<Self>,
        action: &str,
        payload: Value,
        session: &Session,
        grant: Option<&PendingApproval>,
    ) -> Result<()> {
        let checked = match action {
            "create_agent" => self.check_new_agent(&payload, session)?,
            "install_packages" => self.check_packages(&payload, session)?,
            _ => self.check_new_mcp_server(&payload, session)?,
        };
        if let Err(problem) = checked {
            return self.notify_agent(session, &problem).await;
        }
        let same = |key: &str, approved: &Value| approved.get(key).filter(|value| !value.is_null()) == payload.get(key);
        let decision = match action {
            "create_agent" => self.may_create_agent(session),
            // A change to its own container always needs an admin.
            _ => Ok(Decision::HOLD),
        };
        let covers =
            |approved: &Value| action != "create_agent" || same("name", approved) && same("template", approved);
        match self.settle(action, decision, grant, covers) {
            Decision::Allow => match action {
                "create_agent" => self.create_agent(&payload, session).await,
                "install_packages" => self.install_packages(&payload, session).await,
                _ => self.add_mcp_server(&payload, session).await,
            },
            Decision::Deny(reason) => {
                log::warn("Delivery action denied by guard", json!({"action": action, "reason": reason}));
                self.notify_agent(session, &format!("{action} denied: {reason}")).await
            }
            Decision::Hold { .. } => match action {
                "create_agent" => self.ask_for_agent(&payload, session).await,
                "install_packages" => self.ask_for_packages(&payload, session).await,
                _ => self.ask_for_mcp_server(&payload, session).await,
            },
        }
    }
}
