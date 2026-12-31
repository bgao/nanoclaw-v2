//! `tasks/<series>.md` in a group's folder: what each run of a task did. The agent can write there,
//! so no link in that folder is followed.
use crate::anchored_dir::{AnchoredDir, errno};
use crate::host::Host;
use anyhow::{Context, Result, ensure};
use jsrt::{date, json};
use nanoclaw_core::{log, timezone};
use rustix::io::Errno;
use std::path::PathBuf;

fn is_series(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'-'))
}

/// ts: src/modules/scheduling/run-log.ts#{appendRunLog,readRunLogTail,deleteRunLog}
impl Host {
    fn task_group_folder(&self, agent_group_id: &str) -> Result<PathBuf> {
        let missing = || format!("agent group not found: {agent_group_id}");
        Ok(self.config.groups_dir().join(self.db.agent_group(agent_group_id)?.with_context(missing)?.folder))
    }

    /// The line's time and the file.
    pub fn append_run_log(&self, agent_group_id: &str, series: &str, text: &str) -> Result<(String, PathBuf)> {
        ensure!(is_series(series), "invalid task id: {series}");
        let folder = self.task_group_folder(agent_group_id)?;
        let stamp = timezone::format_local_stamp(Some(date::now()), &self.group_timezone(agent_group_id)?);
        let tasks = AnchoredDir::open(&folder, &["tasks"], true)?.context("could not open tasks dir")?;
        tasks.append(&format!("{series}.md"), format!("{stamp} — {text}\n").as_bytes())?;
        Ok((stamp, folder.join("tasks").join(format!("{series}.md"))))
    }

    /// The last lines, or none when they can't be read.
    pub fn run_log_tail(&self, agent_group_id: &str, series: &str, lines: usize) -> Vec<String> {
        let read = || -> Option<String> {
            let folder = self.task_group_folder(agent_group_id).ok().filter(|_| is_series(series))?;
            let tasks = AnchoredDir::open(&folder, &["tasks"], false).ok()??;
            Some(String::from_utf8_lossy(&tasks.read(&format!("{series}.md")).ok()?).into_owned())
        };
        let text = read().unwrap_or_default();
        let all: Vec<&str> = text.trim_end().split('\n').filter(|line| !line.is_empty()).collect();
        all[all.len().saturating_sub(lines)..].iter().map(ToString::to_string).collect()
    }

    pub fn delete_run_log(&self, agent_group_id: &str, series: &str) -> Result<()> {
        ensure!(is_series(series), "invalid task id: {series}");
        let folder = self.task_group_folder(agent_group_id)?;
        let delete = || match AnchoredDir::open(&folder, &["tasks"], false)? {
            Some(tasks) => tasks.unlink(&format!("{series}.md")),
            None => Ok(()),
        };
        if let Err(error) = delete()
            && errno(&error) != Some(Errno::NOENT)
        {
            let fields = json!({"series": series, "err": log::err(&error)});
            log::warn("run-log: skipped delete of unsafe or missing run log", fields);
        }
        Ok(())
    }
}
