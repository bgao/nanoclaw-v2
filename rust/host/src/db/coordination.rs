//! Who does what: which host runs a session's container, and what is to be tried again.
use super::{Db, row, text_enum};
use anyhow::Result;
use nanoclaw_core::id::random_uuid;
use nanoclaw_core::log;
use rusqlite::params;

text_enum!(
    /// What is to happen to a container that a host asked to stop.
    StopIntent { Stop = "stop", RespawnAfterStop = "respawn_after_stop" }
);
row!(HostInstance {
    instance_id: String,
    install_id: String,
    hostname: Option<String>,
    pid: Option<i64>,
    started_at: String,
    lease_expires_at: String,
    stopped_at: Option<String>,
});
row!(
    /// The incarnation goes up with every claim, so an older one can be told apart.
    SessionClaim {
        session_id: String,
        incarnation: i64,
        claimed_by: Option<String>,
        claimed_at: Option<String>,
        container_ref: Option<String>,
        stop_intent: Option<StopIntent>,
        updated_at: String,
    }
);
row!(DeliveryAttempt {
    message_id: String,
    session_id: String,
    attempts: i64,
    last_attempt_at: Option<String>,
    next_attempt_at: Option<String>,
    last_error: Option<String>,
});
row!(WakeSignal {
    id: String,
    session_id: String,
    reason: String,
    created_at: String,
    consumed_at: Option<String>,
    consumed_by: Option<String>,
});

/// ts: src/db/coordination.ts#shadowWrite
///
/// A record of what was done, for other hosts. Losing one must not undo the work itself.
pub fn shadow<T>(label: &str, write: Result<T>) -> Option<T> {
    let report = |error: &anyhow::Error| {
        log::warn("Coordination shadow write failed", jsrt::json!({ "label": label, "err": log::err(error) }));
    };
    write.inspect_err(report).ok()
}

/// ts: src/db/coordination.ts#{registerHostInstance,renewHostInstanceLease,markHostInstanceStopped,getLiveHostInstance,listLiveHostInstances}
impl Db {
    pub fn register_host_instance(&self, host: &HostInstance) -> Result<()> {
        self.run(
            "INSERT INTO host_instances (instance_id, install_id, hostname, pid, started_at, lease_expires_at)
             VALUES (?, ?, ?, ?, ?, ?)
             ON CONFLICT (instance_id) DO UPDATE SET lease_expires_at = excluded.lease_expires_at, stopped_at = NULL",
            params![host.instance_id, host.install_id, host.hostname, host.pid, host.started_at, host.lease_expires_at],
        )?;
        Ok(())
    }
    pub fn renew_host_lease(&self, instance_id: &str, lease_expires_at: &str) -> Result<bool> {
        let renewed = self.run(
            "UPDATE host_instances SET lease_expires_at = ? WHERE instance_id = ? AND stopped_at IS NULL",
            [lease_expires_at, instance_id],
        )?;
        Ok(renewed > 0)
    }
    pub fn mark_host_stopped(&self, instance_id: &str, now: &str) -> Result<()> {
        self.update("host_instances", ("instance_id", instance_id), &[("stopped_at", &now)])
    }
    pub fn live_host(&self, instance_id: &str, now: &str) -> Result<Option<HostInstance>> {
        self.get(
            "SELECT * FROM host_instances WHERE instance_id = ? AND stopped_at IS NULL AND lease_expires_at > ?",
            [instance_id, now],
        )
    }
    pub fn live_hosts(&self, now: &str) -> Result<Vec<HostInstance>> {
        self.all(
            "SELECT * FROM host_instances WHERE stopped_at IS NULL AND lease_expires_at > ? ORDER BY started_at",
            [now],
        )
    }
}

/// ts: src/db/coordination.ts#{getSessionClaim,tryClaimSession,releaseSessionClaim,listSessionsWithStopIntent,setStopIntent}
impl Db {
    pub fn session_claim(&self, session_id: &str) -> Result<Option<SessionClaim>> {
        self.get("SELECT * FROM session_claims WHERE session_id = ?", [session_id])
    }
    /// The new incarnation, or `None` when the claim is no longer the expected one.
    pub fn try_claim_session(
        &self,
        session_id: &str,
        instance_id: &str,
        expected_incarnation: i64,
        container_ref: Option<&str>,
        now: &str,
    ) -> Result<Option<i64>> {
        let next = expected_incarnation + 1;
        if expected_incarnation == 0 {
            let inserted = self.run(
                "INSERT INTO session_claims (session_id, incarnation, claimed_by, claimed_at, container_ref, updated_at)
                 VALUES (?, ?, ?, ?, ?, ?)
                 ON CONFLICT (session_id) DO NOTHING",
                params![session_id, next, instance_id, now, container_ref, now],
            )?;
            if inserted > 0 {
                return Ok(Some(next));
            }
        }
        let updated = self.run(
            "UPDATE session_claims
                SET incarnation = ?, claimed_by = ?, claimed_at = ?, container_ref = ?, updated_at = ?
              WHERE session_id = ? AND incarnation = ?",
            params![next, instance_id, now, container_ref, now, session_id, expected_incarnation],
        )?;
        Ok((updated > 0).then_some(next))
    }
    pub fn release_session_claim(
        &self,
        session_id: &str,
        instance_id: &str,
        incarnation: i64,
        now: &str,
    ) -> Result<bool> {
        let released = self.run(
            "UPDATE session_claims SET claimed_by = NULL, claimed_at = NULL, container_ref = NULL, updated_at = ?
              WHERE session_id = ? AND claimed_by = ? AND incarnation = ?",
            params![now, session_id, instance_id, incarnation],
        )?;
        Ok(released > 0)
    }
    pub fn claims_with_stop_intent(&self) -> Result<Vec<SessionClaim>> {
        self.all("SELECT * FROM session_claims WHERE stop_intent IS NOT NULL", [])
    }
    pub fn set_stop_intent(&self, session_id: &str, intent: Option<StopIntent>, now: &str) -> Result<()> {
        if intent.is_none() {
            let sql = "UPDATE session_claims SET stop_intent = NULL, updated_at = ? WHERE session_id = ?";
            self.run(sql, [now, session_id])?;
            return Ok(());
        }
        // Not for a session that was deleted meanwhile: nothing would clean it up.
        self.run(
            "INSERT INTO session_claims (session_id, incarnation, stop_intent, updated_at)
             SELECT ?1, 0, ?2, ?3 WHERE EXISTS (SELECT 1 FROM sessions WHERE id = ?1)
             ON CONFLICT (session_id) DO UPDATE SET stop_intent = excluded.stop_intent, updated_at = excluded.updated_at",
            params![session_id, intent, now],
        )?;
        Ok(())
    }
}

/// ts: src/db/coordination.ts#{recordDeliveryAttempt,getDeliveryAttempt,clearDeliveryAttempt}
impl Db {
    /// Returns how many there were, with this one.
    pub fn record_delivery_attempt(
        &self,
        message_id: &str,
        session_id: &str,
        now: &str,
        next_attempt_at: Option<&str>,
        error: Option<&str>,
    ) -> Result<i64> {
        self.run(
            "INSERT INTO delivery_attempts (message_id, session_id, attempts, last_attempt_at, next_attempt_at, last_error)
             SELECT ?1, ?2, 1, ?3, ?4, ?5 WHERE EXISTS (SELECT 1 FROM sessions WHERE id = ?2)
             ON CONFLICT (message_id) DO UPDATE SET
               attempts = delivery_attempts.attempts + 1,
               last_attempt_at = excluded.last_attempt_at,
               next_attempt_at = excluded.next_attempt_at,
               last_error = excluded.last_error",
            params![message_id, session_id, now, next_attempt_at, error],
        )?;
        Ok(self.delivery_attempt(message_id)?.map_or(1, |attempt| attempt.attempts))
    }
    pub fn delivery_attempt(&self, message_id: &str) -> Result<Option<DeliveryAttempt>> {
        self.get("SELECT * FROM delivery_attempts WHERE message_id = ?", [message_id])
    }
    pub fn clear_delivery_attempt(&self, message_id: &str) -> Result<()> {
        self.run("DELETE FROM delivery_attempts WHERE message_id = ?", [message_id])?;
        Ok(())
    }
}

/// ts: src/db/coordination.ts#{writeWakeSignal,takeWakeSignals}
impl Db {
    pub fn write_wake_signal(&self, session_id: &str, reason: &str, now: &str) -> Result<()> {
        self.run(
            "INSERT INTO wake_signals (id, session_id, reason, created_at)
             SELECT ?1, ?2, ?3, ?4 WHERE EXISTS (SELECT 1 FROM sessions WHERE id = ?2)",
            params![random_uuid(), session_id, reason, now],
        )?;
        Ok(())
    }
    /// The signals nobody took before, for one session or for all.
    pub fn take_wake_signals(&self, consumer: &str, now: &str, session_id: Option<&str>) -> Result<Vec<WakeSignal>> {
        let mut taken: Vec<WakeSignal> = self.all(
            "UPDATE wake_signals SET consumed_at = ?, consumed_by = ?
              WHERE consumed_at IS NULL AND (?3 IS NULL OR session_id = ?3)
          RETURNING *",
            params![now, consumer, session_id],
        )?;
        taken.sort_by(|a, b| a.created_at.cmp(&b.created_at));
        Ok(taken)
    }
}
