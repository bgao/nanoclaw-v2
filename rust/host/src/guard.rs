//! May this be done now, does a person have to approve it, or not at all.
//!
//! An approved action runs again with its approval as a grant. The rules are asked again then, and
//! the grant only turns "a person has to approve it" into "yes".
use crate::db::pending::PendingApproval;
use crate::host::Host;
use anyhow::Result;
use jsrt::{Value, json};
use nanoclaw_core::log;

/// ts: src/guard/types.ts#{ALLOW,DENY,HOLD}
#[derive(Clone, Debug, PartialEq)]
pub enum Decision {
    Allow,
    /// Wait for a person: this one, or whoever administers the agent.
    Hold {
        approver: Option<String>,
    },
    /// The reason is for whoever asked.
    Deny(String),
}

impl Decision {
    pub const HOLD: Self = Self::Hold { approver: None };
    pub fn deny(reason: impl Into<String>) -> Self {
        Self::Deny(reason.into())
    }
}

/// ts: src/guard/types.ts#GuardDenyError
#[derive(Debug)]
pub struct Denied(pub String);
impl std::fmt::Display for Denied {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Denied {}

impl Host {
    /// ts: src/guard/guard.ts#guard
    ///
    /// The final decision on `action`. `covers` says whether what the person saw, the grant's
    /// payload, is what is asked for now.
    pub fn settle(
        &self,
        action: &str,
        decision: Result<Decision>,
        grant: Option<&PendingApproval>,
        covers: impl FnOnce(&Value) -> bool,
    ) -> Decision {
        let decision = decision.unwrap_or_else(|error| {
            log::error("Guard evaluation threw — failing closed", json!({"action": action, "err": log::err(&error)}));
            Decision::deny("guard failure (failing closed)")
        });
        let (Some(grant), Decision::Hold { .. }) = (grant, &decision) else { return decision };
        let is_live = || self.db.pending_approval(&grant.approval_id).ok()?.filter(|live| live.action == action);
        let payload = serde_json::from_str(&grant.payload).unwrap_or(Value::Null);
        if grant.action == action && is_live().is_some() && covers(&payload) {
            Decision::Allow
        } else {
            Decision::deny("replay carried an invalid or mismatched grant")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::pending::ApprovalStatus;
    use crate::host::testing::host;

    fn grant(action: &str) -> PendingApproval {
        PendingApproval {
            approval_id: "a1".into(),
            request_id: "a1".into(),
            action: action.into(),
            payload: r#"{"name":"x"}"#.into(),
            created_at: jsrt::date::now_iso(),
            status: ApprovalStatus::Approved,
            ..Default::default()
        }
    }

    // verifies: src/guard/guard.ts#guard
    #[test]
    fn a_grant_only_lifts_a_hold() {
        let host = host();
        let grant = grant("create_agent");
        let settle = |decision, grant: Option<&PendingApproval>, name: &str| {
            host.settle("create_agent", decision, grant, |payload| payload["name"] == name)
        };
        let is_denied = |decision| matches!(decision, Decision::Deny(_));
        assert_eq!(settle(Ok(Decision::HOLD), None, "x"), Decision::HOLD);
        assert!(is_denied(settle(Ok(Decision::HOLD), Some(&grant), "x")), "its row is gone");
        host.db.create_pending_approval(&grant).unwrap();
        assert_eq!(settle(Ok(Decision::HOLD), Some(&grant), "x"), Decision::Allow);
        assert!(is_denied(settle(Ok(Decision::HOLD), Some(&grant), "y")), "for something else");
        assert_eq!(settle(Ok(Decision::deny("no")), Some(&grant), "x"), Decision::deny("no"));
        assert!(is_denied(settle(Err(anyhow::anyhow!("boom")), None, "x")));
    }
}
