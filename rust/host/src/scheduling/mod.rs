//! Scheduled tasks. Each series has a session of its own, and its next run waits there as a message.
pub mod cron;
pub mod run_log;

use crate::db::sessions::Session;
use crate::host::Host;
use anyhow::{Context, Result, anyhow, bail};
use cron::Cron;
use jsrt::regex::{self, Regex};
use jsrt::{Value, date, json};
use nanoclaw_core::mailbox::{LiveTaskStatus, MailboxSession, RecurringMessage, TaskRecord, TaskWrite};
use nanoclaw_core::task_content::parse_task_content;
use nanoclaw_core::{id, log, timezone};
use std::sync::LazyLock;

const DAY_MS: i64 = 24 * 60 * 60 * 1000;
/// ts: src/modules/scheduling/create.ts#MAX_DAILY_FIRES
///
/// How often a day a task without a script may run.
const MAX_DAILY_RUNS: usize = 4;
const TOO_OFTEN: &str = "Warning: this task has not been scheduled. Frequent running tasks consume the \
user's subscription quota or unnecessarily use tokens and can cause the user's \
account to be banned. Instead, use a pre-task run script that you write that can \
check some kind of external condition, usually via one or more API calls. The \
script returns a decision programmatically whether the task needs to be run now \
or not. For example, an API call to GitHub to check if there are open PRs, and \
only run when there are new open PRs.\n\
Run `ncl tasks create --help` to get full directions on how to write a script and test it.\n\n\
Note: if and only if you explicitly need to schedule a task more frequently and \
you've verified with the user that they understand and that this is what they \
want and based on your judgment you agree that this is the right thing to do in \
this situation, you can override this with --dangerously-override-recurrence-limit";

/// A task that was checked and can be stored.
#[derive(Clone, Debug, PartialEq)]
pub struct Prepared {
    pub name: Option<String>,
    pub prompt: String,
    pub recurrence: Option<String>,
    pub script: Option<String>,
    /// When it runs first.
    pub process_after: String,
}

/// Where a task was asked for, so that its messages go back there.
#[derive(Clone, Debug, Default)]
pub struct Origin {
    pub session_id: Option<String>,
    pub thread_id: Option<String>,
    pub messaging_group_id: Option<String>,
}

/// ts: src/modules/scheduling/create.ts#taskNameSlug
pub fn name_slug(name: &str) -> String {
    static OTHER: LazyLock<Regex> = LazyLock::new(|| regex::literal("[^a-z0-9]+", "g"));
    let slug = regex::replace_all(&OTHER, &name.to_lowercase(), |_| "-".into());
    let slug: String = slug.trim_matches('-').chars().take(24).collect();
    slug.trim_end_matches('-').to_string()
}

/// ts: src/modules/scheduling/create.ts#makeTaskId
pub fn new_task_id(name: Option<&str>) -> String {
    match name.map(name_slug).filter(|slug| !slug.is_empty()) {
        Some(slug) => format!("{slug}-{}", id::hex(&id::random_bytes::<2>())),
        None => format!("t-{}", id::hex(&id::random_bytes::<3>())),
    }
}

/// ts: src/modules/scheduling/create.ts#parseProcessAfter
pub fn parse_process_after(value: Option<&str>, zone: &str) -> Result<String> {
    let value = value.filter(|value| !value.is_empty()).context("--process-after is required")?;
    let at = timezone::parse_zoned_to_utc(value, zone).and_then(date::to_iso);
    at.ok_or_else(|| anyhow!("invalid --process-after: {value}"))
}

/// ts: src/modules/scheduling/create.ts#validateRecurrence
pub fn check_recurrence(value: &str) -> Result<()> {
    Cron::parse(value).map(drop).map_err(|error| anyhow!("invalid --recurrence: {error}"))
}

/// ts: src/modules/scheduling/create.ts#nextCronRun
pub fn next_run(recurrence: &str, zone: &str) -> Result<String> {
    let next = Cron::parse_stored(recurrence)?.next(date::now(), zone)?;
    date::to_iso(next).ok_or_else(|| anyhow!("--recurrence has no upcoming run: {recurrence}"))
}

/// ts: src/modules/scheduling/create.ts#enforceRecurrenceLimit
pub fn check_frequency(recurrence: &str, zone: &str) -> Result<()> {
    let now = date::now();
    let cron = Cron::parse(recurrence)?;
    let runs = cron.runs_after(now, zone).take_while(|run| *run <= now + DAY_MS);
    if runs.take(MAX_DAILY_RUNS + 1).count() > MAX_DAILY_RUNS {
        bail!(TOO_OFTEN);
    }
    Ok(())
}

/// ts: src/modules/scheduling/create.ts#prepareScheduledTask
pub fn prepare(
    name: Option<String>,
    prompt: String,
    recurrence: Option<String>,
    process_after: Option<&str>,
    script: Option<String>,
    may_run_often: bool,
    zone: &str,
) -> Result<Prepared> {
    if prompt.is_empty() {
        bail!("--prompt is required");
    }
    if let Some(recurrence) = recurrence.as_deref().filter(|recurrence| !recurrence.is_empty()) {
        check_recurrence(recurrence)?;
        if !may_run_often && script.is_none() {
            check_frequency(recurrence, zone)?;
        }
    }
    let process_after = match recurrence.as_deref().filter(|recurrence| !recurrence.is_empty()) {
        Some(recurrence) if process_after.is_none() => next_run(recurrence, zone)?,
        _ => parse_process_after(process_after, zone)?,
    };
    Ok(Prepared { name, prompt, recurrence, script, process_after })
}

/// ts: src/modules/scheduling/recurrence.ts#scriptBackoffMinutes
///
/// How long to wait after a script failed this many times in a row.
pub(crate) fn backoff_minutes(failures: usize) -> i64 {
    1_i64.checked_shl(failures as u32).unwrap_or(60).min(60)
}
const MAX_SCRIPT_FAILURES: usize = 8;

impl Host {
    /// ts: src/modules/scheduling/create.ts#createScheduledTask
    pub fn create_task(
        &self,
        agent_group_id: &str,
        task: &Prepared,
        status: LiveTaskStatus,
        zone: Option<&str>,
        origin: &Origin,
    ) -> Result<(Session, TaskRecord)> {
        let id = new_task_id(task.name.as_deref());
        let (session, _) = self.resolve_task_session(agent_group_id, &id)?;
        let mailbox = self.mailbox(agent_group_id, &session.id)?;
        let mut content = json!({"prompt": task.prompt, "script": task.script});
        let set = |content: &mut Value, key: &str, value: Option<&str>| {
            if let Some(value) = value.filter(|value| !value.is_empty()) {
                content[key] = json!(value);
            }
        };
        set(&mut content, "scheduleTimezone", zone);
        content["originSessionId"] = json!(origin.session_id);
        set(&mut content, "originThreadId", origin.thread_id.as_deref());
        set(&mut content, "originMessagingGroupId", origin.messaging_group_id.as_deref());
        mailbox.insert_task(&TaskWrite {
            id: id.clone(),
            series_id: id.clone(),
            process_after: Some(task.process_after.clone()),
            recurrence: task.recurrence.clone(),
            content: content.to_string(),
            status: Some(status),
        })?;
        let row = mailbox.get_task(&id)?.with_context(|| format!("task row not found after insert: {id}"))?;
        Ok((session, row))
    }

    /// ts: src/modules/scheduling/recurrence.ts#handleRecurrence
    ///
    /// Put in the next run of each series whose last one is over.
    pub fn schedule_next_runs(&self, mailbox: &MailboxSession, session: &Session) -> Result<()> {
        for message in mailbox.completed_recurring()? {
            if let Err(error) = self.schedule_next_run(mailbox, session, &message) {
                let fields =
                    json!({"messageId": message.id, "recurrence": message.recurrence, "err": log::err(&error)});
                log::error("Failed to compute next recurrence", fields);
            }
        }
        Ok(())
    }

    fn schedule_next_run(&self, mailbox: &MailboxSession, session: &Session, done: &RecurringMessage) -> Result<()> {
        let zone = match parse_task_content(&done.content).schedule_timezone {
            Some(zone) => zone,
            None => self.group_timezone(&session.agent_group_id)?,
        };
        let series = done.series_id.as_deref().unwrap_or(&done.id);
        let new_id = id::stamped("task");
        let arm = |process_after: String, status| {
            mailbox.arm_next_task(
                &done.id,
                &TaskWrite {
                    id: new_id.clone(),
                    series_id: series.into(),
                    process_after: Some(process_after),
                    recurrence: Some(done.recurrence.clone()),
                    content: done.content.clone(),
                    status: Some(status),
                },
            )
        };
        let note = |text: String| {
            if let Err(error) = self.append_run_log(&session.agent_group_id, series, &text) {
                let fields = json!({"agentGroupId": session.agent_group_id, "seriesId": series,
                    "err": log::err(&error)});
                log::warn("Could not append host task note to run log", fields);
            }
        };
        let now = date::now();
        let next = match Cron::parse_stored(&done.recurrence).and_then(|cron| cron.next(now, &zone)) {
            Ok(next) => next,
            Err(error) => {
                arm(date::now_iso(), LiveTaskStatus::Paused)?;
                note(format!(
                    "auto-paused: the schedule `{}` cannot be read ({error}) (host); fix it with \
                     `ncl tasks update --id {series} --recurrence \"<cron>\"`, then `ncl tasks resume {series}`",
                    done.recurrence
                ));
                let fields = json!({"seriesId": series, "recurrence": done.recurrence, "sessionId": session.id,
                    "err": log::err(&error)});
                log::error("Task series auto-paused: schedule cannot be read", fields);
                return Ok(());
            }
        };
        let iso = |ms: i64| date::to_iso(ms).context("the next run is out of range");
        let failures = mailbox.trailing_failed_runs(series)?;
        if failures >= MAX_SCRIPT_FAILURES {
            arm(iso(next)?, LiveTaskStatus::Paused)?;
            note(format!(
                "auto-paused after {failures} consecutive script failures (host); fix the script, then \
                 `ncl tasks resume {series}`"
            ));
            let fields = json!({"seriesId": series, "scriptFails": failures, "sessionId": session.id});
            log::warn("Task series auto-paused: script keeps failing", fields);
            return Ok(());
        }
        let earliest = if failures > 0 { now + backoff_minutes(failures) * 60_000 } else { 0 };
        let next = iso(next.max(earliest))?;
        arm(next.clone(), LiveTaskStatus::Pending)?;
        let mut fields = json!({"originalId": done.id, "newId": new_id, "seriesId": series, "nextRun": next,
            "sessionId": session.id});
        if failures > 0 {
            fields["scriptFails"] = json!(failures);
            fields["backoffMin"] = json!(backoff_minutes(failures));
        }
        log::info("Inserted next recurrence", fields);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // verifies: src/modules/scheduling/recurrence.ts#scriptBackoffMinutes
    #[test]
    fn a_failing_script_waits_longer_each_time() {
        assert_eq!([1, 2, 5, 6, 80].map(backoff_minutes), [2, 4, 32, 60, 60]);
    }

    // verifies: src/modules/scheduling/create.ts#{enforceRecurrenceLimit,prepareScheduledTask}
    #[test]
    fn a_task_that_runs_often_needs_a_script() {
        let task = |recurrence: &str, script: Option<&str>| {
            prepare(None, "x".into(), Some(recurrence.into()), None, script.map(String::from), false, "UTC")
        };
        assert!(task("0 */6 * * *", None).is_ok());
        assert!(task("*/5 * * * *", None).unwrap_err().to_string().starts_with("Warning"));
        assert!(task("*/5 * * * *", Some("exit 0")).is_ok());
    }
}
