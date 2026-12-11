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
        self.is_active() || self.is_dormant()
    }

    /// Burning budget now or about to: a turn streams, the chain is deciding
    /// or holds a dispatch, or a fork waits for a stream. Only these occupy
    /// a cap slot (issue 127).
    pub fn is_active(&self) -> bool {
        self.generating || self.chain_pending || self.fork_queued
    }

    /// Asleep with a work trigger armed (a future wake, an awaited rig job):
    /// no stream, no tokens until the trigger fires, so it is reported but
    /// never priced against the cap (issue 127 — ten such waiters walled a
    /// box at "11 armed / cap 3" with zero threads spinning).
    pub fn is_dormant(&self) -> bool {
        !self.is_active() && (self.pending_wake || self.awaited_job)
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
    /// The Zed window whose agent panel hosts the thread (issue 127: two
    /// windows used to publish rival partial censuses).
    #[serde(default)]
    pub window: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Census {
    pub armed: Vec<ArmedThread>,
    /// `0` = unlimited.
    pub cap: u32,
    /// Unix seconds.
    pub at: i64,
    /// Derived from `armed`; serialized so agents reading the snapshot see
    /// the priced count without re-deriving it.
    #[serde(default)]
    pub active: usize,
    #[serde(default)]
    pub dormant: usize,
}

impl Census {
    pub fn new(armed: Vec<ArmedThread>, cap: u32, at: i64) -> Self {
        let active = armed.iter().filter(|thread| thread.signals.is_active()).count();
        let dormant = armed.len() - active;
        Self {
            armed,
            cap,
            at,
            active,
            dormant,
        }
    }

    pub fn armed_count(&self) -> usize {
        self.armed.len()
    }

    pub fn active_count(&self) -> usize {
        self.armed
            .iter()
            .filter(|thread| thread.signals.is_active())
            .count()
    }

    pub fn dormant_count(&self) -> usize {
        self.armed_count() - self.active_count()
    }

    pub fn at_or_over_cap(&self) -> bool {
        at_or_over_cap(self.active_count(), self.cap)
    }

    /// The census line a handoff carries in its provenance block.
    pub fn provenance_line(&self) -> String {
        provenance_line(self.active_count(), self.dormant_count(), self.cap)
    }
}

/// Whether admitting one more continuation would exceed `cap`. `active`
/// counts the OTHER active threads (the deciding thread excluded), so with
/// cap 3 two others plus this one still fit. `cap == 0` is unlimited.
pub fn at_or_over_cap(active: usize, cap: u32) -> bool {
    cap > 0 && active >= cap as usize
}

pub fn provenance_line(active: usize, dormant: usize, cap: u32) -> String {
    let cap = match cap {
        0 => "unlimited".to_string(),
        cap => cap.to_string(),
    };
    format!("threads: {active} active (+{dormant} dormant) / cap {cap}")
}

/// Per-thread reasons for the journal, so a refusal is auditable from the
/// journal alone: `a44f4c1d[generating]@w3 84089d0c[wake+awaited-job]@w1`.
pub fn breakdown(armed: &[ArmedThread]) -> String {
    armed
        .iter()
        .map(|thread| {
            let short: String = thread.session.chars().take(8).collect();
            format!(
                "{short}[{}]@w{}",
                thread.signals.reasons().join("+"),
                thread.window
            )
        })
        .collect::<Vec<_>>()
        .join(" ")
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
    census_line: &str,
    thread: &str,
    note: &str,
) -> Result<()> {
    let line = format!(
        "{}\t{gate}\t{verdict}\t{census_line}\t{thread}\t{note}\n",
        chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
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
            window: 1,
        }
    }

    fn waiter() -> ArmSignals {
        ArmSignals {
            pending_wake: true,
            awaited_job: true,
            ..Default::default()
        }
    }

    fn generating() -> ArmSignals {
        ArmSignals {
            generating: true,
            ..Default::default()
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
        assert!(wake.is_dormant());
        assert!(!wake.is_active());
        assert_eq!(wake.reasons(), vec!["wake"]);
    }

    #[test]
    fn a_generating_waiter_is_active_not_dormant() {
        let busy = ArmSignals {
            generating: true,
            pending_wake: true,
            ..Default::default()
        };
        assert!(busy.is_active());
        assert!(!busy.is_dormant());
    }

    #[test]
    fn dormant_waiters_never_reach_the_cap() {
        // Issue 127 reproduction 2: 1 generating + 10 wake/job waiters read
        // "11 armed / cap 3" and stood a woken thread down.
        let mut threads = vec![armed("self", generating())];
        for index in 0..10 {
            threads.push(armed(&format!("waiter-{index}"), waiter()));
        }
        let census = Census::new(threads, 3, 0);
        assert_eq!(census.armed_count(), 11);
        assert_eq!(census.active_count(), 1);
        assert_eq!((census.active, census.dormant), (1, 10));
        assert!(!census.at_or_over_cap());
        assert_eq!(
            census.provenance_line(),
            "threads: 1 active (+10 dormant) / cap 3"
        );
    }

    #[test]
    fn cap_fires_at_three_active_and_zero_is_unlimited() {
        assert!(!at_or_over_cap(2, 3));
        assert!(at_or_over_cap(3, 3));
        assert!(at_or_over_cap(4, 3));
        assert!(!at_or_over_cap(10_000, 0));
        let census = Census::new(
            (0..3)
                .map(|index| armed(&format!("g{index}"), generating()))
                .collect(),
            3,
            0,
        );
        assert!(census.at_or_over_cap());
        assert_eq!(provenance_line(4, 0, 0), "threads: 4 active (+0 dormant) / cap unlimited");
    }

    #[test]
    fn breakdown_names_each_thread_its_reasons_and_window() {
        let threads = vec![
            armed("a44f4c1d-1111", generating()),
            armed("84089d0c-2222", waiter()),
        ];
        assert_eq!(
            breakdown(&threads),
            "a44f4c1d[generating]@w1 84089d0c[wake+awaited-job]@w1"
        );
    }

    #[test]
    fn snapshot_roundtrips_and_expires() {
        let dir = tempfile::tempdir().unwrap();
        let census = Census::new(
            vec![
                armed("a", generating()),
                armed(
                    "b",
                    ArmSignals {
                        fork_queued: true,
                        ..Default::default()
                    },
                ),
            ],
            3,
            1_000,
        );
        write_snapshot(dir.path(), &census).unwrap();
        let read = read_fresh_snapshot(dir.path(), 1_000 + SNAPSHOT_MAX_AGE_SECS).unwrap();
        assert_eq!(read, census);
        assert!(!read.at_or_over_cap());
        assert!(read_fresh_snapshot(dir.path(), 1_001 + SNAPSHOT_MAX_AGE_SECS).is_none());
    }

    #[test]
    fn journal_appends_one_line_per_decision() {
        let dir = tempfile::tempdir().unwrap();
        journal(dir.path(), "fork", "blocked", "threads: 3 active (+0 dormant) / cap 3", "sess-1", "over cap").unwrap();
        journal(dir.path(), "stop", "admitted", "threads: 1 active (+0 dormant) / cap 3", "sess-2", "").unwrap();
        let text = fs::read_to_string(journal_path(dir.path())).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("\tfork\tblocked\tthreads: 3 active (+0 dormant) / cap 3\tsess-1\tover cap"));
        assert!(lines[1].contains("\tstop\tadmitted\t"));
    }
}
