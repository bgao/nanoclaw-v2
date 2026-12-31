//! "Is typing…" while an agent works.
use crate::channels::Route;
use crate::db::sessions::Session;
use crate::host::Host;
use jsrt::date;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::Duration;
use tokio::task::{AbortHandle, spawn_local};

/// Platforms drop the sign after five seconds or so.
const REFRESH: Duration = Duration::from_millis(4000);
/// A container needs this long to start and touch its heartbeat.
const GRACE_MS: i64 = 15_000;
const HEARTBEAT_FRESH_MS: i64 = 6000;
/// After an answer the agent looks done, even when it goes on.
const PAUSE_MS: i64 = 10_000;

struct Target {
    agent_group_id: String,
    channel: String,
    platform_id: String,
    thread_id: Option<String>,
    started_at: i64,
    paused_until: i64,
    refresher: AbortHandle,
}

#[derive(Default)]
pub struct Typing(RefCell<HashMap<String, Target>>);

/// ts: src/modules/typing/index.ts#{setTypingAdapter,startTypingRefresh,pauseTypingRefreshAfterDelivery,stopTypingRefresh}
impl Host {
    /// Show the sign now, and again until the session's container falls silent.
    pub fn show_typing(self: &Rc<Self>, session: &Session, route: Route<'_>) {
        let mut targets = self.typing.0.borrow_mut();
        let refresher = targets.remove(&session.id).map(|target| target.refresher).unwrap_or_else(|| {
            let (host, session_id) = (Rc::downgrade(self), session.id.clone());
            let refresh = async move {
                loop {
                    tokio::time::sleep(REFRESH).await;
                    let Some(host) = host.upgrade() else { return };
                    if !host.refresh_typing(&session_id) {
                        host.typing.0.borrow_mut().remove(&session_id);
                        return;
                    }
                }
            };
            spawn_local(refresh).abort_handle()
        });
        let target = Target {
            agent_group_id: session.agent_group_id.clone(),
            channel: route.instance.unwrap_or(route.channel_type).into(),
            platform_id: route.platform_id.into(),
            thread_id: route.thread_id.map(String::from),
            started_at: date::now(),
            paused_until: 0,
            refresher,
        };
        self.send_typing(&target);
        targets.insert(session.id.clone(), target);
    }

    fn send_typing(&self, target: &Target) {
        let Some(channel) = self.channels.exact(&target.channel) else { return };
        let (platform_id, thread_id) = (target.platform_id.clone(), target.thread_id.clone());
        spawn_local(async move { channel.set_typing(&platform_id, thread_id.as_deref()).await });
    }

    /// False when it is over.
    fn refresh_typing(&self, session_id: &str) -> bool {
        let targets = self.typing.0.borrow();
        let Some(target) = targets.get(session_id) else { return false };
        let now = date::now();
        if target.paused_until > now {
            return true;
        }
        let heartbeat = || self.heartbeat_at(&target.agent_group_id, session_id);
        let is_working = now - target.started_at < GRACE_MS
            || heartbeat().is_some_and(|heartbeat| now - heartbeat < HEARTBEAT_FRESH_MS);
        if is_working {
            self.send_typing(target);
        }
        is_working
    }

    pub fn pause_typing(&self, session_id: &str) {
        if let Some(target) = self.typing.0.borrow_mut().get_mut(session_id) {
            target.paused_until = date::now() + PAUSE_MS;
        }
    }

    pub fn stop_typing(&self, session_id: &str) {
        if let Some(target) = self.typing.0.borrow_mut().remove(session_id) {
            target.refresher.abort();
        }
    }
}
