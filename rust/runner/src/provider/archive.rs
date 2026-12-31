//! Conversation archive for providers that keep no transcript of their own.
//!
//! One markdown file per thread, `<date>-<provider>-<thread>.md`, appended to as exchanges
//! complete. The date is the day the thread was first archived and stays that way.
use super::{Exchange, clipped, slug};
use crate::clock::Clock;
use anyhow::Result;
use jsrt::string;
use std::io::Write;
use std::path::Path;

/// ts: container/agent-runner/src/provider-contracts/exchange-archive.ts#archiveProviderExchange
///
/// Returns the file's name, or `None` when there was no result to keep.
pub fn archive_exchange(
    folder: &Path,
    provider: &str,
    exchange: &Exchange,
    now: i64,
    clock: &Clock,
) -> Result<Option<String>> {
    let entries: Vec<String> = std::fs::read_dir(folder)
        .map(|entries| entries.flatten().map(|entry| entry.file_name().to_string_lossy().into_owned()).collect())
        // The first archive of this workspace: nothing to continue.
        .unwrap_or_default();
    let Some(plan) = plan_archive(provider, exchange, now, &entries, clock) else { return Ok(None) };
    std::fs::create_dir_all(folder)?;
    let path = folder.join(&plan.file);
    let header = if path.exists() { "" } else { &plan.header };
    let mut file = std::fs::File::options().create(true).append(true).open(&path)?;
    file.write_all(format!("{header}{}", plan.content).as_bytes())?;
    Ok(Some(plan.file))
}

#[derive(Clone, Debug, PartialEq)]
pub struct ArchivePlan {
    pub file: String,
    pub content: String,
    /// Written once, by whoever creates the file.
    pub header: String,
}

/// ts: container/agent-runner/src/provider-contracts/exchange-archive.ts#planProviderExchangeArchive
pub fn plan_archive(
    provider: &str,
    exchange: &Exchange,
    now: i64,
    entries: &[String],
    clock: &Clock,
) -> Option<ArchivePlan> {
    let result = Some(string::trim(&exchange.result)).filter(|result| !result.is_empty())?;
    let continuation = exchange.continuation.as_deref().filter(|id| !id.is_empty());
    let mut letters = provider.chars();
    let title =
        letters.next().map_or_else(|| "Provider".into(), |first| first.to_uppercase().to_string() + letters.as_str());
    Some(ArchivePlan {
        file: archive_file(entries, provider, continuation, now, clock),
        header: format!(
            "# {title} Conversation\n\nProvider: {provider}\nContinuation/thread id: {}\n",
            continuation.unwrap_or("(none)")
        ),
        // The blank line first keeps `---` a break rather than an underline of the line above.
        content: format!(
            "\n---\n\nArchived: {} · Status: {}\n\n**User**: {}\n\n**Assistant**: {}\n",
            clock.stamp(Some(now)),
            exchange.status.as_str(),
            clipped(&exchange.prompt),
            clipped(result)
        ),
    })
}

fn archive_file(entries: &[String], provider: &str, continuation: Option<&str>, now: i64, clock: &Clock) -> String {
    let thread = slug(continuation.unwrap_or("no-thread"));
    let thread = if thread.is_empty() { "no-thread" } else { string::head(&thread, 48) };
    let suffix = format!("{}-{thread}.md", slug(provider));
    // The thread's file, whatever day it was created.
    let dated = |file: &str| {
        let digits = |range: std::ops::Range<usize>| file.as_bytes()[range].iter().all(u8::is_ascii_digit);
        file.get(..11).is_some_and(|date| date.is_ascii() && [4, 7, 10].iter().all(|at| date.as_bytes()[*at] == b'-'))
            && digits(0..4)
            && digits(5..7)
            && digits(8..10)
    };
    let existing = entries.iter().find(|file| dated(file) && file[11..] == suffix);
    existing.cloned().unwrap_or_else(|| format!("{}-{suffix}", clock.day(now)))
}
