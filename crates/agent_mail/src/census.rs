//! Continuation-thread census (issue 124): how many agent threads on this box
//! are armed to start another turn, against the configured cap.
//!
//! Zed owns the live census (only it sees thread state); it publishes a
//! snapshot here so the boss — a separate process — can gate its re-fires on
//! the same count, and every gate decision appends one line to a durable
//! journal for the morning post-mortem (`agent-mail rig log` purges completed
//! logs, so the gate history needs its own file).

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

/// Default for `AutoPromptConfig::max_active_continuation_threads`.
pub const DEFAULT_MAX_ACTIVE_CONTINUATION_THREADS: u32 = 3;
/// A snapshot older than this is a dead Zed's, not a census.
pub const SNAPSHOT_MAX_AGE_SECS: i64 = 5 * 60;
/// The journal is rotated to `<name>.1` past this size.
const JOURNAL_MAX_BYTES: u64 = 4 * 1024 * 1024;
const SNAPSHOT_FILE: &str = "continuation_census.json";
const JOURNAL_FILE: &str = "continuation_census.log";

/// What arms one thread to start another turn. Idle, unarmed threads are
/// inventory, not load, and never enter the census.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArmSignals {
    pub generating: bool,
    /// The thread's auto-prompt chain holds a pending continuation (deciding,
    /// a delayed dispatch, a usage-limit wake, a background wait).
    pub chain_pending: bool,
    /// A `deliver_at` wake is armed for the thread's inbox.
    pub pending_wake: bool,
    /// A rig job is awaited for the thread's inbox (issue 121).
    pub awaited_job: bool,
    /// A new-thread fork from this thread waits in the stream-cap queue.
    pub fork_queued: bool,
}

impl ArmSignals {
    pub fn is_armed(&self) -> bool {
        self.generating
            || self.chain_pending
            || self.pending_wake
            || self.awaited_job
            || self.fork_queued
    }

    pub fn reasons(&self) -> Vec<&'static str> {
        [
            (self.generating, "generating"),
            (self.chain_pending, "chain-pending"),
            (self.pending_wake, "wake"),
            (self.awaited_job, "awaited-job"),
            (self.fork_queued, "fork-queued"),
        ]
        .into_iter()
        .filter_map(|(on, reason)| on.then_some(reason))
        .collect()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArmedThread {
    pub session: String,
    #[serde(default)]
    pub title: String,
    pub signals: ArmSignals,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Census {
    pub armed: Vec<ArmedThread>,
    /// `0` = unlimited.
    pub cap: u32,
    /// Unix seconds.
    pub at: i64,
}

impl Census {
    pub fn armed_count(&self) -> usize {
        self.armed.len()
    }

    pub fn at_or_over_cap(&self) -> bool {
        at_or_over_cap(self.armed_count(), self.cap)
    }

    /// The census line a handoff carries in its provenance block.
    pub fn provenance_line(&self) -> String {
        provenance_line(self.armed_count(), self.cap)
    }
}

/// Whether admitting one more continuation would exceed `cap`. `armed`
/// counts the OTHER armed threads (the deciding thread excluded), so with
/// cap 3 two others plus this one still fit. `cap == 0` is unlimited.
pub fn at_or_over_cap(armed: usize, cap: u32) -> bool {
    cap > 0 && armed >= cap as usize
}

pub fn provenance_line(armed: usize, cap: u32) -> String {
    if cap == 0 {
        format!("threads: {armed} armed / cap unlimited")
    } else {
        format!("threads: {armed} armed / cap {cap}")
    }
}

pub fn snapshot_path(home: &Path) -> PathBuf {
    home.join(SNAPSHOT_FILE)
}

pub fn journal_path(home: &Path) -> PathBuf {
    home.join(JOURNAL_FILE)
}

/// Atomic write: a reader never sees a torn snapshot.
pub fn write_snapshot(home: &Path, census: &Census) -> Result<()> {
    fs::create_dir_all(home)?;
    let path = snapshot_path(home);
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, serde_json::to_vec_pretty(census)?)?;
    fs::rename(&tmp, &path)?;
    Ok(())
}

/// The latest snapshot, or `None` when missing, unreadable or older than
/// [`SNAPSHOT_MAX_AGE_SECS`] (its Zed is gone; its count means nothing).
pub fn read_fresh_snapshot(home: &Path, now: i64) -> Option<Census> {
    let bytes = fs::read(snapshot_path(home)).ok()?;
    let census: Census = serde_json::from_slice(&bytes).ok()?;
    (now - census.at <= SNAPSHOT_MAX_AGE_SECS).then_some(census)
}

/// One gate decision, one line: `time  gate  verdict  census  thread  note`.
pub fn journal(
    home: &Path,
    gate: &str,
    verdict: &str,
    armed: usize,
    cap: u32,
    thread: &str,
    note: &str,
) -> Result<()> {
    let line = format!(
        "{}\t{gate}\t{verdict}\t{}\t{thread}\t{note}\n",
        chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        provenance_line(armed, cap),
    );
    append_journal(home, &line)
}

fn append_journal(home: &Path, line: &str) -> Result<()> {
    fs::create_dir_all(home)?;
    let path = journal_path(home);
    if fs::metadata(&path).is_ok_and(|meta| meta.len() > JOURNAL_MAX_BYTES) {
        fs::rename(&path, path.with_extension("log.1"))?;
    }
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?;
    file.write_all(line.as_bytes())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn armed(session: &str, signals: ArmSignals) -> ArmedThread {
        ArmedThread {
            session: session.into(),
            title: String::new(),
            signals,
        }
    }

    #[test]
    fn idle_unarmed_threads_are_not_armed() {
        assert!(!ArmSignals::default().is_armed());
        assert!(ArmSignals::default().reasons().is_empty());
        let wake = ArmSignals {
            pending_wake: true,
            ..Default::default()
        };
        assert!(wake.is_armed());
        assert_eq!(wake.reasons(), vec!["wake"]);
    }

    #[test]
    fn cap_fires_at_three_and_zero_is_unlimited() {
        assert!(!at_or_over_cap(2, 3));
        assert!(at_or_over_cap(3, 3));
        assert!(at_or_over_cap(4, 3));
        assert!(!at_or_over_cap(10_000, 0));
        assert_eq!(provenance_line(4, 3), "threads: 4 armed / cap 3");
        assert_eq!(provenance_line(4, 0), "threads: 4 armed / cap unlimited");
    }

    #[test]
    fn snapshot_roundtrips_and_expires() {
        let dir = tempfile::tempdir().unwrap();
        let census = Census {
            armed: vec![
                armed(
                    "a",
                    ArmSignals {
                        generating: true,
                        ..Default::default()
                    },
                ),
                armed(
                    "b",
                    ArmSignals {
                        fork_queued: true,
                        ..Default::default()
                    },
                ),
            ],
            cap: 3,
            at: 1_000,
        };
        write_snapshot(dir.path(), &census).unwrap();
        let read = read_fresh_snapshot(dir.path(), 1_000 + SNAPSHOT_MAX_AGE_SECS).unwrap();
        assert_eq!(read, census);
        assert!(!read.at_or_over_cap());
        assert!(read_fresh_snapshot(dir.path(), 1_001 + SNAPSHOT_MAX_AGE_SECS).is_none());
    }

    #[test]
    fn journal_appends_one_line_per_decision() {
        let dir = tempfile::tempdir().unwrap();
        journal(dir.path(), "fork", "blocked", 3, 3, "sess-1", "over cap").unwrap();
        journal(dir.path(), "wake", "admitted", 1, 3, "sess-2", "").unwrap();
        let text = fs::read_to_string(journal_path(dir.path())).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("\tfork\tblocked\tthreads: 3 armed / cap 3\tsess-1\tover cap"));
        assert!(lines[1].contains("\twake\tadmitted\t"));
    }
}
