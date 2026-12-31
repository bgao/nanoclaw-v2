//! The time zone messages are shown in.
use nanoclaw_core::timezone::{
    format_local_stamp, format_local_time, local, normalize_stored_timezone, resolve_timezone,
};

/// ts: container/agent-runner/src/timezone.ts#{TIMEZONE,getTimezone,getTimezoneSource}
#[derive(Clone, Debug, PartialEq)]
pub struct Clock {
    pub timezone: String,
    /// Who chose the zone. `unknown` means nobody did, so it says nothing about the user.
    pub source: Option<String>,
}

impl Clock {
    pub fn from_env() -> Self {
        let setting = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
        let timezone = setting("TZ")
            .and_then(|tz| normalize_stored_timezone(&tz))
            .unwrap_or_else(|| resolve_timezone(&nanoclaw_core::config::system_timezone().unwrap_or("UTC".into())));
        Self { timezone, source: setting("NANOCLAW_TIMEZONE_SOURCE") }
    }
    /// The zone's name for the agent.
    pub fn label(&self) -> &str {
        if self.source.as_deref() == Some("unknown") { "unknown" } else { &self.timezone }
    }
    pub fn time(&self, utc_iso: &str) -> String {
        format_local_time(utc_iso, &self.timezone)
    }
    pub fn stamp(&self, ms: Option<i64>) -> String {
        format_local_stamp(ms, &self.timezone)
    }
    /// The date part of [`Clock::stamp`].
    pub fn day(&self, ms: i64) -> String {
        jsrt::string::slice(&self.stamp(Some(ms)), 0, Some(10))
    }
}

/// `toLocaleString('en-US', { dateStyle: 'full', timeStyle: 'short' })`
pub fn full_date_and_time(ms: i64, timezone: &str) -> String {
    local(ms, timezone).map_or_else(|| "Invalid Date".into(), |at| at.format("%A, %B %-d, %Y at %-I:%M %p").to_string())
}
