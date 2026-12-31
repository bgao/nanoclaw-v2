use super::{Db, row};
use anyhow::Result;
use rusqlite::params;

row!(
    /// One conversation of an agent, with a container of its own.
    Session {
        id: String,
        agent_group_id: String,
        messaging_group_id: Option<String>,
        thread_id: Option<String>,
        agent_provider: Option<String>,
        /// `active` or `closed`.
        status: String,
        /// `running`, `idle` or `stopped`.
        container_status: String,
        last_active: Option<String>,
        created_at: String,
    }
);

/// ts: src/db/sessions.ts#TASKS_SYSTEM_THREAD_ID
pub const TASKS_SYSTEM_THREAD_ID: &str = "system:tasks";

/// ts: src/db/sessions.ts#taskThreadId
///
/// Each series of a task runs in a session of its own.
pub fn task_thread_id(series_id: &str) -> String {
    format!("{TASKS_SYSTEM_THREAD_ID}:{series_id}")
}

/// The series whose own session this is.
pub fn series_of_thread(thread_id: &str) -> Option<&str> {
    thread_id.strip_prefix(TASKS_SYSTEM_THREAD_ID)?.strip_prefix(':')
}

/// ts: src/db/sessions.ts#isTaskThread
pub fn is_task_thread(thread_id: Option<&str>) -> bool {
    let rest = thread_id.and_then(|id| id.strip_prefix(TASKS_SYSTEM_THREAD_ID));
    rest.is_some_and(|rest| rest.is_empty() || rest.starts_with(':'))
}

/// ts: src/db/sessions.ts#{createSession,getSession,findSession,findSessionForAgent,findSessionByAgentGroup,getSessionsByAgentGroup,getRecentConversationSessions,findSystemSession,findTaskSessions,getActiveSessions,getRunningSessions,updateSession,bindUnboundSession,unbindSession,deleteSession}
impl Db {
    pub fn create_session(&self, session: &Session) -> Result<()> {
        self.run(
            "INSERT INTO sessions (id, agent_group_id, messaging_group_id, thread_id, agent_provider, status,
                                   container_status, last_active, created_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
            params![
                session.id,
                session.agent_group_id,
                session.messaging_group_id,
                session.thread_id,
                session.agent_provider,
                session.status,
                session.container_status,
                session.last_active,
                session.created_at
            ],
        )?;
        Ok(())
    }
    pub fn session(&self, id: &str) -> Result<Option<Session>> {
        self.get("SELECT * FROM sessions WHERE id = ?", [id])
    }
    /// The agent's active session for a chat, and for a thread of it when there is one.
    pub fn session_for_chat(
        &self,
        agent_group_id: &str,
        messaging_group_id: &str,
        thread_id: Option<&str>,
    ) -> Result<Option<Session>> {
        self.get(
            "SELECT * FROM sessions
              WHERE agent_group_id = ? AND messaging_group_id = ? AND thread_id IS ? AND status = 'active'",
            params![agent_group_id, messaging_group_id, thread_id.filter(|id| !id.is_empty())],
        )
    }
    /// The agent's newest active session that is not the system's own.
    pub fn session_of_agent(&self, agent_group_id: &str) -> Result<Option<Session>> {
        self.get(
            "SELECT * FROM sessions
              WHERE agent_group_id = ?
                AND status = 'active'
                AND NOT (messaging_group_id IS NULL AND thread_id IS NOT NULL AND thread_id LIKE 'system:%')
           ORDER BY created_at DESC
              LIMIT 1",
            [agent_group_id],
        )
    }
    pub fn sessions_of(&self, agent_group_id: &str) -> Result<Vec<Session>> {
        self.all("SELECT * FROM sessions WHERE agent_group_id = ?", [agent_group_id])
    }
    pub fn recent_sessions_in_chat(
        &self,
        agent_group_id: &str,
        messaging_group_id: &str,
        active_since: &str,
        limit: i64,
    ) -> Result<Vec<Session>> {
        self.all(
            "SELECT * FROM sessions
              WHERE agent_group_id = ? AND messaging_group_id = ? AND status = 'active'
                AND last_active IS NOT NULL AND last_active >= ?
           ORDER BY last_active DESC
              LIMIT ?",
            params![agent_group_id, messaging_group_id, active_since, limit],
        )
    }
    pub fn system_session(&self, agent_group_id: &str, thread_id: &str) -> Result<Option<Session>> {
        self.get(
            "SELECT * FROM sessions
              WHERE agent_group_id = ? AND messaging_group_id IS NULL AND thread_id = ? AND status = 'active'
           ORDER BY created_at DESC
              LIMIT 1",
            [agent_group_id, thread_id],
        )
    }
    pub fn task_sessions(&self, agent_group_id: &str, include_closed: bool) -> Result<Vec<Session>> {
        self.all(
            "SELECT * FROM sessions
              WHERE agent_group_id = ?
                AND messaging_group_id IS NULL
                AND (? OR status = 'active')
                AND (thread_id = 'system:tasks' OR thread_id LIKE 'system:tasks:%')
           ORDER BY created_at DESC",
            params![agent_group_id, include_closed],
        )
    }
    pub fn active_sessions(&self) -> Result<Vec<Session>> {
        self.all("SELECT * FROM sessions WHERE status = 'active'", [])
    }
    pub fn running_sessions(&self) -> Result<Vec<Session>> {
        self.all("SELECT * FROM sessions WHERE container_status IN ('running', 'idle')", [])
    }
    pub fn set_session_status(&self, id: &str, status: &str) -> Result<()> {
        self.update("sessions", ("id", id), &[("status", &status)])
    }
    pub fn set_session_container(&self, id: &str, container_status: &str) -> Result<()> {
        self.update("sessions", ("id", id), &[("container_status", &container_status)])
    }
    pub fn touch_session(&self, id: &str, now: &str) -> Result<()> {
        self.update("sessions", ("id", id), &[("last_active", &now)])
    }
    pub fn set_session_provider(&self, id: &str, provider: Option<&str>) -> Result<()> {
        self.update("sessions", ("id", id), &[("agent_provider", &provider)])
    }
    /// Give a session without a chat this one. False when it has one.
    pub fn bind_unbound_session(&self, id: &str, messaging_group_id: &str) -> Result<bool> {
        let bound = self.run(
            "UPDATE sessions SET messaging_group_id = ? WHERE id = ? AND messaging_group_id IS NULL",
            [messaging_group_id, id],
        )?;
        Ok(bound > 0)
    }
    pub fn unbind_session(&self, id: &str, messaging_group_id: &str) -> Result<()> {
        self.run(
            "UPDATE sessions SET messaging_group_id = NULL WHERE id = ? AND messaging_group_id = ?",
            [id, messaging_group_id],
        )?;
        Ok(())
    }
    pub fn delete_session(&self, id: &str) -> Result<()> {
        self.run("DELETE FROM sessions WHERE id = ?", [id])?;
        Ok(())
    }
}
