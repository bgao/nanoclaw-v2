//! Requests that the gateway holds until a person says yes. Whatever goes wrong, the answer is no.
use super::{ApprovalRequest, LEGACY_APPROVAL_ACTION};
use crate::db::pending::{ApprovalStatus, PendingApproval};
use crate::host::Host;
use crate::responses::{Card, Outcome, Response};
use anyhow::{Context, Result, ensure};
use jsrt::{Value, date, json, string};
use nanoclaw_core::approval_card::gateway_approval_presentation;
use nanoclaw_core::ask_question::{NormalizedOption, normalize_options};
use nanoclaw_core::{id, log};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::task::spawn_local;
use tokio::time::{sleep, timeout};

/// ts: src/gateway-approval-coordinator.ts#GATEWAY_APPROVAL_ACTION
pub const ACTION: &str = "gateway_request";
const TIMEOUT_MS: i64 = 120_000;
/// However long the gateway would hold it.
const MAX_WAIT_MS: i64 = 60 * 60_000;
const MAX_HELD: usize = 32;
/// Following the gateway for this long counts as connected.
const READY: Duration = Duration::from_secs(2);
const RECONNECT_MAX: Duration = Duration::from_secs(60);

struct Held {
    request_id: String,
    answer: oneshot::Sender<bool>,
}

#[derive(Default)]
pub struct Approvals {
    held: RefCell<HashMap<String, Held>>,
    is_up: Cell<bool>,
    /// Goes up when the connection is lost. What was asked before then is refused.
    connection: Cell<u64>,
    started_at: Cell<i64>,
}

impl Approvals {
    fn answer(&self, approval_id: &str, approved: bool) {
        if let Some(held) = self.held.borrow_mut().remove(approval_id) {
            let _ = held.answer.send(approved);
        }
    }
}

fn options() -> Vec<NormalizedOption> {
    normalize_options(&[
        json!({"label": "Approve", "selectedLabel": "✅ Approved", "value": "approve", "style": "primary"}),
        json!({"label": "Reject", "selectedLabel": "❌ Rejected", "value": "reject", "style": "danger"}),
    ])
}

/// ts: src/gateway-approval-coordinator.ts#editExpiredGatewayApprovalCard
const NO_RESPONSE: &str = "⏱️ Timed out — no response";
const RESTARTED: &str = "⏱️ Timed out — host restarted before resolution";
const DISCONNECTED: &str = "❌ Denied — approval bridge failed";

fn check(request: &ApprovalRequest) -> Result<()> {
    let is_long = |text: &str, max: usize| text.is_empty() || string::len(text) > max;
    ensure!(!is_long(&request.id, 200), "Gateway approval id is invalid");
    ensure!(!is_long(&request.agent_group_id, 200), "Gateway agent identity is invalid");
    ensure!(date::parse(&request.created_at).is_some(), "Gateway approval creation time is invalid");
    let expiry = request.expires_at.as_deref();
    ensure!(expiry.is_none_or(|expiry| date::parse(expiry).is_some()), "Gateway approval expiry is invalid");
    ensure!(!is_long(&request.title, 200), "Gateway approval title is invalid");
    ensure!(!is_long(&request.question, 2_600), "Gateway approval question is invalid");
    let is_odd = |(key, value): (&String, &Value)| is_long(key, 100) || value.is_array() || value.is_object();
    ensure!(!request.audit.as_object().into_iter().flatten().any(is_odd), "Gateway approval audit payload is invalid");
    ensure!(request.audit.to_string().len() <= 8_192, "Gateway approval audit payload is too large");
    Ok(())
}

fn is_ours(approval: &PendingApproval) -> bool {
    serde_json::from_str(&approval.payload).is_ok_and(|payload: Value| payload["gatewayProvider"] == "onecli")
}

fn is_overdue(approval: &PendingApproval) -> bool {
    approval.expires_at.as_deref().and_then(date::parse).is_none_or(|expiry| expiry <= date::now())
}

/// ts: src/gateway-approval-coordinator.ts#{startGatewayApprovalCoordinator,stopGatewayApprovalCoordinator}
impl Host {
    /// Start to ask people about what the gateway holds. Returns once the gateway answers, or does not.
    pub async fn start_gateway_approvals(self: &Rc<Self>) -> Result<()> {
        self.gateway_approvals.started_at.set(date::now());
        for action in [ACTION, LEGACY_APPROVAL_ACTION] {
            for approval in self.db.pending_approvals(action)? {
                let is_overdue = is_overdue(&approval);
                // The gateway may still hold the request, and name it again.
                if action == ACTION && approval.expires_at.is_some() && !is_overdue && is_ours(&approval) {
                    continue;
                }
                let why = if approval.expires_at.is_some() && is_overdue { NO_RESPONSE } else { RESTARTED };
                self.edit_gateway_card(&approval, why).await;
                self.db.delete_pending_approval(&approval.approval_id)?;
            }
        }
        let host = self.clone();
        spawn_local(async move {
            loop {
                sleep(Duration::from_secs(60)).await;
                if let Err(error) = host.expire_overdue().await {
                    log::error("Gateway approval expiry sweep failed", json!({"err": log::err(&error)}));
                }
            }
        });
        let (ready, is_ready) = oneshot::channel();
        spawn_local(self.clone().keep_following(ready));
        let _ = is_ready.await;
        Ok(())
    }

    async fn keep_following(self: Rc<Self>, ready: oneshot::Sender<()>) {
        let mut ready = Some(ready);
        let mut pause = Duration::from_secs(1);
        loop {
            let approvals = &self.gateway_approvals;
            // Up from the start, so that a request in the first seconds is not refused.
            let is_first = ready.is_some();
            approvals.is_up.set(is_first || approvals.is_up.get());
            let decide = |request: ApprovalRequest| {
                let host = self.clone();
                async move {
                    let owner = host.db.agent_group(&request.agent_group_id)?;
                    // Installations share the gateway. An error leaves the request to the others.
                    owner.context("OneCLI approval belongs to another installation")?;
                    Ok(host.decide_gateway_request(&request).await)
                }
            };
            let mut following = Box::pin(self.gateway.follow_approvals(decide));
            let mut ended = timeout(READY, &mut following).await.ok();
            if ended.is_none() {
                if !approvals.is_up.replace(true) {
                    log::info("Gateway approval subscription restored", json!({"gatewayProvider": "onecli"}));
                    self.open_admission();
                }
                pause = Duration::from_secs(1);
                if let Some(ready) = ready.take() {
                    let _ = ready.send(());
                }
                ended = Some(following.await);
            } else {
                drop(following);
            }
            let mut why = "Gateway approval subscription ended";
            if let Some(Err(error)) = ended {
                let fields = json!({"gatewayProvider": "onecli", "err": log::err(&error)});
                why = "Gateway approval subscription failed";
                log::error(why, fields);
            }
            if approvals.is_up.replace(false) {
                approvals.connection.set(approvals.connection.get() + 1);
                self.close_admission(why);
                self.refuse_held(DISCONNECTED).await;
            }
            if let Some(ready) = ready.take() {
                let _ = ready.send(());
            }
            sleep(pause).await;
            pause = (pause * 2).min(RECONNECT_MAX);
        }
    }

    /// Refuse what is still held, and give the gateway a moment to hear it.
    pub async fn stop_gateway_approvals(&self) {
        self.gateway_approvals.is_up.set(false);
        self.refuse_held(RESTARTED).await;
        let heard = async {
            while self.gateway.is_deciding() {
                sleep(Duration::from_millis(20)).await;
            }
        };
        let _ = timeout(Duration::from_secs(5), heard).await;
    }

    async fn refuse_held(&self, why: &str) {
        let held: Vec<String> = self.gateway_approvals.held.borrow().keys().cloned().collect();
        for approval_id in held {
            if let Err(error) = self.expire_gateway_approval(&approval_id, why).await {
                let fields = json!({"approvalId": approval_id, "err": log::err(&error)});
                log::error("Gateway approval expiry failed", fields);
            }
        }
    }

    async fn expire_overdue(&self) -> Result<()> {
        for approval in self.db.pending_approvals(ACTION)? {
            if is_ours(&approval) && is_overdue(&approval) {
                self.expire_gateway_approval(&approval.approval_id, NO_RESPONSE).await?;
            }
        }
        Ok(())
    }

    async fn expire_gateway_approval(&self, approval_id: &str, why: &str) -> Result<()> {
        let expire = async {
            let approval = self.db.pending_approval(approval_id)?;
            let is_pending = |id| self.db.transition_approval(id, ApprovalStatus::Pending, ApprovalStatus::Expired);
            match approval {
                Some(approval) if is_pending(approval_id)? => {
                    self.edit_gateway_card(&approval, why).await;
                    self.db.delete_pending_approval(approval_id)?;
                }
                // Somebody has just answered it. That answer counts.
                Some(_) => return Ok(()),
                None => {}
            }
            self.gateway_approvals.answer(approval_id, false);
            Ok(())
        };
        expire.await.inspect_err(|_| self.gateway_approvals.answer(approval_id, false))
    }

    async fn edit_gateway_card(&self, approval: &PendingApproval, resolution: &str) {
        let (Some(channel_type), Some(platform_id), Some(message_id)) =
            (&approval.channel_type, &approval.platform_id, &approval.platform_message_id)
        else {
            return;
        };
        let text = [&approval.title, &approval.question, resolution];
        let text: Vec<&str> = text.into_iter().filter(|part| !part.is_empty()).collect();
        let content = json!({
            "questionId": approval.approval_id,
            "operation": "edit",
            "messageId": message_id,
            "text": text.join("\n\n"),
            "terminalCard": {"title": approval.title, "question": approval.question, "resolution": resolution},
        });
        let route = crate::channels::Route {
            channel_type,
            instance: Some(approval.instance.as_deref().unwrap_or(channel_type)),
            platform_id,
            thread_id: None,
        };
        let edited = self.channels.deliver(route, crate::channels::Outgoing::new("chat-sdk", content)).await;
        if let Err(error) = edited {
            let fields = json!({"approvalId": approval.approval_id, "err": log::err(&error)});
            log::error("Failed to edit expired gateway approval card", fields);
        }
    }

    async fn decide_gateway_request(&self, request: &ApprovalRequest) -> bool {
        self.ask_about_request(request).await.unwrap_or_else(|error| {
            log::error(
                "Gateway approval request failed closed",
                json!({"gatewayProvider": "onecli", "requestId": request.id, "err": log::err(&error)}),
            );
            false
        })
    }

    async fn ask_about_request(&self, request: &ApprovalRequest) -> Result<bool> {
        let approvals = &self.gateway_approvals;
        let connection = approvals.connection.get();
        let is_connected = || approvals.is_up.get() && connection == approvals.connection.get();
        check(request)?;
        if !is_connected() {
            return Ok(false);
        }
        let is_held = || approvals.held.borrow().values().any(|held| held.request_id == request.id);
        if approvals.held.borrow().len() >= MAX_HELD || is_held() {
            return Ok(false);
        }
        let now = date::now();
        let expiry = request.expires_at.as_deref().and_then(date::parse);
        let mut deadline = expiry.map_or(now + TIMEOUT_MS, |expiry| (expiry - 1_000).min(now + MAX_WAIT_MS));
        if deadline <= now {
            return Ok(false);
        }
        let known = self.db.pending_approvals(ACTION)?.into_iter().find(|known| {
            known.request_id == request.id
                && known.agent_group_id.as_deref() == Some(&request.agent_group_id)
                && known.status == ApprovalStatus::Pending
                && is_ours(known)
        });
        let approval_id = if let Some(known) = known {
            // Its card is there already, from before the host restarted.
            if is_overdue(&known) {
                self.expire_gateway_approval(&known.approval_id, NO_RESPONSE).await?;
                return Ok(false);
            }
            deadline = deadline.min(known.expires_at.as_deref().and_then(date::parse).unwrap_or(deadline));
            known.approval_id
        } else {
            if date::parse(&request.created_at).is_none_or(|created| created < approvals.started_at.get()) {
                return Ok(false);
            }
            let approvers = self.approvers(Some(&request.agent_group_id))?;
            let Some((user, chat)) = self.reach_approver(&approvers, None).await? else { return Ok(false) };
            if !is_connected() {
                return Ok(false);
            }
            let shown = gateway_approval_presentation(&serde_json::to_value(request)?)?;
            let approval_id = format!("ga-{}", id::hex(&id::random_bytes::<10>()));
            let options = options();
            let card = json!({"type": "ask_question", "requirePresentation": false, "questionId": approval_id,
                "title": shown.title, "question": shown.question, "options": options});
            let message_id = self.send_to(&chat, None, card).await?;
            let payload = json!({"gatewayProvider": "onecli", "audit": request.audit, "threadId": null});
            let is_new = self.db.create_pending_approval(&PendingApproval {
                approval_id: approval_id.clone(),
                session_id: None,
                request_id: request.id.clone(),
                action: ACTION.into(),
                payload: payload.to_string(),
                created_at: date::now_iso(),
                agent_group_id: Some(request.agent_group_id.clone()),
                channel_type: Some(chat.channel_type),
                platform_id: Some(chat.platform_id),
                instance: Some(chat.instance),
                platform_message_id: message_id,
                expires_at: date::to_iso(deadline),
                status: ApprovalStatus::Pending,
                title: shown.title,
                question: shown.question,
                options_json: serde_json::to_string(&options)?,
                approver_user_id: Some(user),
            })?;
            if !is_new {
                return Ok(false);
            }
            if !is_connected() {
                self.expire_gateway_approval(&approval_id, DISCONNECTED).await?;
                return Ok(false);
            }
            approval_id
        };
        let (answer, answered) = oneshot::channel();
        let held = Held { request_id: request.id.clone(), answer };
        approvals.held.borrow_mut().insert(approval_id.clone(), held);
        let mut answered = Box::pin(answered);
        let wait = Duration::from_millis(u64::try_from(deadline - date::now()).unwrap_or(0).max(1));
        if let Ok(answer) = timeout(wait, &mut answered).await {
            return Ok(answer.unwrap_or(false));
        }
        self.expire_gateway_approval(&approval_id, NO_RESPONSE).await?;
        Ok(answered.await.unwrap_or(false))
    }

    /// ts: src/gateway-approval-coordinator.ts#handleGatewayApprovalResponse
    pub(crate) async fn answer_gateway_approval(
        &self,
        response: &Response,
        card: &mut Card,
    ) -> Result<Option<Outcome>> {
        let approval = self.db.pending_approval(&response.question_id)?;
        let Some(approval) = approval.filter(|approval| approval.action == ACTION) else { return Ok(None) };
        let id = &approval.approval_id;
        let settle = async {
            if !self.may_approve(&approval, response.user().as_deref())? {
                return Ok(Outcome::Refused);
            }
            if is_overdue(&approval) {
                self.expire_gateway_approval(id, NO_RESPONSE).await?;
                return Ok(Outcome::Ignored);
            }
            let approved = response.value == "approve";
            let status = if approved { ApprovalStatus::Approved } else { ApprovalStatus::Rejected };
            if !self.db.transition_approval(id, ApprovalStatus::Pending, status)? {
                return Ok(Outcome::Ignored);
            }
            card.accept();
            let shown = if approved { "✅ Approved" } else { "❌ Rejected" };
            self.edit_gateway_card(&approval, shown).await;
            self.db.delete_pending_approval(id)?;
            let is_held = self.gateway_approvals.held.borrow().contains_key(id);
            self.gateway_approvals.answer(id, approved);
            if approved && !is_held {
                let late = "✅ Approved — recorded, but the original request ended when the host restarted. \
                            Ask the agent to retry the action.";
                self.edit_gateway_card(&approval, late).await;
            }
            Ok(Outcome::Accepted)
        };
        let settled: Result<Outcome> = settle.await;
        Ok(Some(settled.unwrap_or_else(|error| {
            self.gateway_approvals.answer(id, false);
            let fields = json!({"approvalId": id, "err": log::err(&error)});
            log::error("Gateway approval response failed closed", fields);
            Outcome::Ignored
        })))
    }
}
