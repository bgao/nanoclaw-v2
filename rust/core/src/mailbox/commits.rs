//! Tells at once when the other side has written to a session mailbox.
//!
//! In `journal_mode=DELETE`, SQLite commits by deleting the journal beside the database. Linux
//! reports that (inotify), also across a container's bind mount, as both sides share one kernel.
//!
//! It is only a hint. There is none from the shared folders of a VM such as Docker Desktop's, on
//! other systems, or when the kernel has no watches left. So everyone who waits here also looks
//! at the mailbox now and then.
use super::paths::Side;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[cfg(target_os = "linux")]
mod watch {
    use super::*;
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    use rustix::fd::{AsFd, OwnedFd};
    use rustix::fs::inotify::{self, CreateFlags, ReadFlags, WatchFlags};
    use std::cell::RefCell;
    use std::collections::{HashMap, HashSet};
    use std::future::pending;
    use std::mem::MaybeUninit;
    use std::time::Instant;
    use tokio::io::Interest;
    use tokio::io::unix::AsyncFd;

    /// Watches one side of any number of mailboxes, each under a name.
    pub struct Commits {
        journal: &'static str,
        inotify: Option<OwnedFd>,
        folders: RefCell<HashMap<i32, String>>,
    }

    impl Commits {
        pub fn new(side: Side) -> Self {
            let journal = match side {
                Side::Inbound => "inbound.db-journal",
                Side::Outbound => "outbound.db-journal",
            };
            let inotify = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK);
            if let Err(error) = &inotify {
                eprintln!("[mailbox] No instant notice of new messages, only regular checks: {error}");
            }
            Self { journal, inotify: inotify.ok(), folders: RefCell::default() }
        }

        /// Watch these mailbox folders, and no others.
        pub fn watch_only(&self, wanted: impl IntoIterator<Item = (String, PathBuf)>) {
            let Some(inotify) = &self.inotify else { return };
            let mut folders = self.folders.borrow_mut();
            let wanted: HashMap<String, PathBuf> = wanted.into_iter().collect();
            folders.retain(|watch, name| {
                let is_wanted = wanted.contains_key(name);
                if !is_wanted {
                    let _ = inotify::remove_watch(inotify, *watch);
                }
                is_wanted
            });
            let known: HashSet<String> = folders.values().cloned().collect();
            drop(folders);
            for (name, folder) in wanted.into_iter().filter(|(name, _)| !known.contains(name)) {
                self.watch(name, &folder);
            }
        }

        /// Watch this mailbox folder too. One that cannot be watched is left to the regular checks.
        pub fn watch(&self, name: String, folder: &Path) {
            let Some(inotify) = &self.inotify else { return };
            if let Ok(watch) = inotify::add_watch(inotify, folder, WatchFlags::DELETE | WatchFlags::ONLYDIR) {
                self.folders.borrow_mut().insert(watch, name);
            }
        }

        /// The mailboxes written to since the last call.
        fn take(&self, inotify: &OwnedFd) -> HashSet<String> {
            let mut folders = self.folders.borrow_mut();
            let mut buffer = [MaybeUninit::uninit(); 4096];
            let mut events = inotify::Reader::new(inotify, &mut buffer);
            let mut written = HashSet::new();
            while let Ok(event) = events.next() {
                if event.events().contains(ReadFlags::IGNORED) {
                    // The folder is gone. One made anew under that name is watched again.
                    folders.remove(&event.wd());
                } else if event.file_name().is_some_and(|name| name.to_bytes() == self.journal.as_bytes()) {
                    written.extend(folders.get(&event.wd()).cloned());
                }
            }
            written
        }

        /// Wait until something is written, and say to which mailboxes. Nothing is lost when this is
        /// dropped early, or while nobody waits. Never ready where there is no notice.
        pub async fn next(&self) -> HashSet<String> {
            let Some(inotify) = &self.inotify else { return pending().await };
            // SAFETY: a borrowed descriptor stays open, and the same, for as long as it is borrowed.
            let readable = unsafe { AsyncFd::register_with_interest(inotify.as_fd(), Interest::READABLE) };
            let Ok(readable) = readable else { return pending().await };
            loop {
                let written = self.take(inotify);
                if !written.is_empty() {
                    return written;
                }
                match readable.readable().await {
                    Ok(mut ready) => ready.clear_ready(),
                    Err(_) => return pending().await,
                }
            }
        }

        /// The same for a program without an async runtime, for no longer than `limit`.
        pub fn wait(&self, limit: Duration) {
            let Some(inotify) = &self.inotify else { return std::thread::sleep(limit) };
            let until = Instant::now() + limit;
            while self.take(inotify).is_empty() {
                let left = until.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return;
                }
                let left = Timespec::try_from(left).ok();
                let _ = poll(&mut [PollFd::new(inotify, PollFlags::IN)], left.as_ref());
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod watch {
    use super::*;
    use std::collections::HashSet;

    /// No notice on this system.
    pub struct Commits;

    impl Commits {
        pub fn new(_: Side) -> Self {
            Self
        }
        pub fn watch_only(&self, _: impl IntoIterator<Item = (String, PathBuf)>) {}
        pub fn watch(&self, _: String, _: &Path) {}
        pub async fn next(&self) -> HashSet<String> {
            std::future::pending().await
        }
        pub fn wait(&self, limit: Duration) {
            std::thread::sleep(limit);
        }
    }
}

pub use watch::Commits;

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::mailbox::session_db::{ensure_schema, open_read_only, open_rw};
    use std::time::Instant;
    use tokio::time::timeout;

    const SOON: Duration = Duration::from_secs(5);
    const MOMENT: Duration = Duration::from_millis(50);

    #[tokio::test]
    async fn a_commit_is_noticed_at_once() {
        let root = std::env::temp_dir().join(format!("nanoclaw-commits-{}", crate::id::random_uuid()));
        let folder = |name: &str| root.join(name);
        for name in ["a", "b"] {
            std::fs::create_dir_all(folder(name)).unwrap();
            ensure_schema(&folder(name).join("inbound.db"), Side::Inbound).unwrap();
            ensure_schema(&folder(name).join("outbound.db"), Side::Outbound).unwrap();
        }
        let write_in = |name: &str| {
            open_rw(&folder(name).join("inbound.db")).unwrap().execute("DELETE FROM destinations", []).unwrap();
            let db = open_rw(&folder(name).join("inbound.db")).unwrap();
            db.execute("INSERT INTO session_routing (id) VALUES (1) ON CONFLICT DO UPDATE SET thread_id = 't'", [])
                .unwrap();
        };
        let watched = |names: &[&str]| names.iter().map(|name| (name.to_string(), folder(name))).collect::<Vec<_>>();
        let commits = Commits::new(Side::Inbound);
        commits.watch_only(watched(&["a", "b"]));

        // Reads, and writes to the other file, are no news.
        open_read_only(&folder("a").join("inbound.db"))
            .unwrap()
            .query_row("SELECT COUNT(*) FROM messages_in", [], |_| Ok(()))
            .unwrap();
        let other = open_rw(&folder("a").join("outbound.db")).unwrap();
        other.execute("INSERT INTO session_state (key, value, updated_at) VALUES ('k', 'v', 't')", []).unwrap();
        assert!(timeout(MOMENT, commits.next()).await.is_err());

        // Written while nobody waits.
        write_in("b");
        assert_eq!(timeout(SOON, commits.next()).await.unwrap(), ["b".to_string()].into());
        assert!(timeout(MOMENT, commits.next()).await.is_err());

        // And while someone does.
        let (written, ()) = tokio::join!(timeout(SOON, commits.next()), async { write_in("a") });
        assert_eq!(written.unwrap(), ["a".to_string()].into());

        commits.watch_only(watched(&["b"]));
        write_in("a");
        assert!(timeout(MOMENT, commits.next()).await.is_err());

        // A folder made anew.
        std::fs::remove_dir_all(folder("b")).unwrap();
        assert!(timeout(MOMENT, commits.next()).await.is_err());
        std::fs::create_dir_all(folder("b")).unwrap();
        ensure_schema(&folder("b").join("inbound.db"), Side::Inbound).unwrap();
        commits.watch_only(watched(&["b"]));
        write_in("b");
        let began = Instant::now();
        commits.wait(SOON);
        assert!(began.elapsed() < SOON);
        commits.wait(MOMENT);
        assert!(began.elapsed() >= MOMENT);
        std::fs::remove_dir_all(root).unwrap();
    }
}
