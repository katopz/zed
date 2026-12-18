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

/// The model account a priced thread burns (issue 143). Each provider has
/// its own usage window, so each gets its own cap slot count; the order is
/// the free-agent routing preference (Codex, then Claude, then GLM).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Provider {
    Codex,
    Claude,
    Glm,
}

impl Provider {
    /// Routing preference order (issue 143).
    pub const ALL: [Provider; 3] = [Provider::Codex, Provider::Claude, Provider::Glm];

    pub fn as_str(self) -> &'static str {
        match self {
            Provider::Codex => "codex",
            Provider::Claude => "claude",
            Provider::Glm => "glm",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|provider| provider.as_str() == name)
    }
}

/// Which budget an armed thread burns (issues 138, 143). Top-level threads
/// are priced against their provider's lane: Zed-native threads (`Priced`,
/// kept under its legacy name so older snapshots read as GLM), Codex and
/// Claude. Subagents are never priced for any provider — their fan-out is
/// governed per parent by the stream cap — and other external agents
/// (custom ACP servers) bill accounts the census does not track.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PriceClass {
    #[default]
    Priced,
    Codex,
    Claude,
    External,
    Subagent,
}

impl PriceClass {
    /// A subagent is never priced, whatever its provider. `provider` is
    /// `None` for an agent the census does not price.
    pub fn of(is_subagent: bool, provider: Option<Provider>) -> Self {
        match (is_subagent, provider) {
            (true, _) => Self::Subagent,
            (false, None) => Self::External,
            (false, Some(Provider::Glm)) => Self::Priced,
            (false, Some(Provider::Codex)) => Self::Codex,
            (false, Some(Provider::Claude)) => Self::Claude,
        }
    }

    /// The lane this class occupies, `None` when it is never priced.
    pub fn provider(self) -> Option<Provider> {
        match self {
            Self::Priced => Some(Provider::Glm),
            Self::Codex => Some(Provider::Codex),
            Self::Claude => Some(Provider::Claude),
            Self::External | Self::Subagent => None,
        }
    }

    pub fn is_priced(self) -> bool {
        self.provider().is_some()
    }
}

/// Active priced threads per provider lane.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaneCounts {
    #[serde(default)]
    pub codex: usize,
    #[serde(default)]
    pub claude: usize,
    #[serde(default)]
    pub glm: usize,
}

impl LaneCounts {
    pub fn get(&self, provider: Provider) -> usize {
        match provider {
            Provider::Codex => self.codex,
            Provider::Claude => self.claude,
            Provider::Glm => self.glm,
        }
    }

    pub fn slot(&mut self, provider: Provider) -> &mut usize {
        match provider {
            Provider::Codex => &mut self.codex,
            Provider::Claude => &mut self.claude,
            Provider::Glm => &mut self.glm,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArmedThread {
    pub session: String,
    #[serde(default)]
    pub title: String,
    pub signals: ArmSignals,
    #[serde(default)]
    pub class: PriceClass,
    /// The Zed window whose agent panel hosts the thread (issue 127: two
    /// windows used to publish rival partial censuses).
    #[serde(default)]
    pub window: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Census {
    /// Priced (top-level Codex, Claude and Zed-native) armed threads only.
    pub armed: Vec<ArmedThread>,
    /// Armed threads seen but never priced (issue 138), kept so a stand-down
    /// stays explainable from the snapshot and journal.
    #[serde(default)]
    pub excluded: Vec<ArmedThread>,
    /// Per provider lane (issue 143: 3 + 3 + 3, not 3 shared). `0` = unlimited.
    pub cap: u32,
    /// Unix seconds.
    pub at: i64,
    /// Derived from `armed`; serialized so agents reading the snapshot see
    /// the priced count without re-deriving it. Totals across lanes.
    #[serde(default)]
    pub active: usize,
    #[serde(default)]
    pub dormant: usize,
    /// Active priced threads per lane.
    #[serde(default)]
    pub lanes: LaneCounts,
    #[serde(default)]
    pub excluded_external: usize,
    #[serde(default)]
    pub excluded_subagent: usize,
}

impl Census {
    /// Partitions `seen` by [`PriceClass`]: this is the one seam every gate,
    /// the sweep and the published snapshot read, so none of them can price
    /// an unpriced external or subagent thread.
    pub fn new(seen: Vec<ArmedThread>, cap: u32, at: i64) -> Self {
        let (armed, excluded): (Vec<_>, Vec<_>) = seen
            .into_iter()
            .partition(|thread| thread.class.is_priced());
        let lanes = lane_counts(&armed);
        let active = Provider::ALL
            .into_iter()
            .map(|provider| lanes.get(provider))
            .sum::<usize>();
        let dormant = armed.len() - active;
        let excluded_external = excluded
            .iter()
            .filter(|thread| thread.class == PriceClass::External)
            .count();
        let excluded_subagent = excluded.len() - excluded_external;
        Self {
            armed,
            excluded,
            cap,
            at,
            active,
            dormant,
            lanes,
            excluded_external,
            excluded_subagent,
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

    /// Recomputed from `armed`, so a snapshot from before issue 143 (no
    /// `lanes` field) still reads its GLM threads into the GLM lane.
    pub fn lane_active(&self, provider: Provider) -> usize {
        lane_counts(&self.armed).get(provider)
    }

    pub fn lane_at_cap(&self, provider: Provider) -> bool {
        at_or_over_cap(self.lane_active(provider), self.cap)
    }

    /// No lane has room: the only state in which an untargeted re-fire has
    /// nowhere to go (issue 143).
    pub fn all_lanes_at_cap(&self) -> bool {
        Provider::ALL
            .into_iter()
            .all(|provider| self.lane_at_cap(provider))
    }

    /// The census counts other threads. Only a priced applicant needs a
    /// slot, and only in its own provider's lane.
    pub fn blocks_continuation(&self, applicant: PriceClass) -> bool {
        applicant
            .provider()
            .is_some_and(|provider| self.lane_at_cap(provider))
    }

    /// The census line a handoff carries in its provenance block.
    pub fn provenance_line(&self) -> String {
        let lanes = lane_counts(&self.armed);
        let line = format!(
            "{} [{}]",
            provenance_line(self.active_count(), self.dormant_count(), self.cap),
            Provider::ALL
                .into_iter()
                .map(|provider| format!("{} {}", provider.as_str(), lanes.get(provider)))
                .collect::<Vec<_>>()
                .join(" · ")
        );
        if self.excluded_external == 0 && self.excluded_subagent == 0 {
            return line;
        }
        format!(
            "{line} (+{} external · {} subagent not priced)",
            self.excluded_external, self.excluded_subagent
        )
    }

    /// [`breakdown`] over priced and excluded threads alike.
    pub fn breakdown(&self) -> String {
        breakdown(self.armed.iter().chain(&self.excluded))
    }
}

fn lane_counts(armed: &[ArmedThread]) -> LaneCounts {
    let mut lanes = LaneCounts::default();
    for thread in armed.iter().filter(|thread| thread.signals.is_active()) {
        if let Some(provider) = thread.class.provider() {
            *lanes.slot(provider) += 1;
        }
    }
    lanes
}

/// Whether admitting one more continuation would exceed `cap`. `active`
/// counts the OTHER active threads of one lane (the deciding thread
/// excluded), so with cap 3 two others plus this one still fit. `cap == 0`
/// is unlimited.
pub fn at_or_over_cap(active: usize, cap: u32) -> bool {
    cap > 0 && active >= cap as usize
}

pub fn provenance_line(active: usize, dormant: usize, cap: u32) -> String {
    let cap = match cap {
        0 => "unlimited".to_string(),
        cap => format!("{cap} per provider"),
    };
    format!("threads: {active} active (+{dormant} dormant) / cap {cap}")
}

/// Per-thread reasons for the journal, so a refusal is auditable from the
/// journal alone: `a44f4c1d[generating]@w3 84089d0c[wake+awaited-job]@w1`.
/// Unpriced threads carry their class and title (issue 138):
/// `5e1f22aa[generating]@w1!external"Verdict review"`.
pub fn breakdown<'a>(armed: impl IntoIterator<Item = &'a ArmedThread>) -> String {
    armed
        .into_iter()
        .map(|thread| {
            let short: String = thread.session.chars().take(8).collect();
            let class = match thread.class {
                PriceClass::Priced => String::new(),
                PriceClass::Codex => ":codex".to_string(),
                PriceClass::Claude => ":claude".to_string(),
                PriceClass::External => format!("!external{:?}", thread.title),
                PriceClass::Subagent => format!("!subagent{:?}", thread.title),
            };
            format!(
                "{short}[{}]@w{}{class}",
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
            class: PriceClass::Priced,
            window: 1,
        }
    }

    fn unpriced(session: &str, title: &str, class: PriceClass, signals: ArmSignals) -> ArmedThread {
        ArmedThread {
            title: title.into(),
            class,
            ..armed(session, signals)
        }
    }

    #[test]
    fn price_class_never_prices_a_subagent_or_an_external_agent() {
        assert_eq!(
            PriceClass::of(false, Some(Provider::Glm)),
            PriceClass::Priced
        );
        assert_eq!(
            PriceClass::of(false, Some(Provider::Codex)),
            PriceClass::Codex
        );
        assert_eq!(
            PriceClass::of(false, Some(Provider::Claude)),
            PriceClass::Claude
        );
        assert_eq!(PriceClass::of(false, None), PriceClass::External);
        for provider in [
            None,
            Some(Provider::Glm),
            Some(Provider::Codex),
            Some(Provider::Claude),
        ] {
            assert_eq!(PriceClass::of(true, provider), PriceClass::Subagent);
        }
    }

    #[test]
    fn continuation_admission_prices_the_applicant_separately() {
        for (active, cap, blocks_native) in
            [(2, 3, false), (3, 3, true), (4, 3, true), (4, 0, false)]
        {
            let others = (0..active)
                .map(|i| armed(&format!("native-{i}"), generating()))
                .collect();
            let census = Census::new(others, cap, 0);
            assert_eq!(
                census.blocks_continuation(PriceClass::Priced),
                blocks_native
            );
            assert!(!census.blocks_continuation(PriceClass::External));
            assert!(!census.blocks_continuation(PriceClass::Subagent));
        }
    }

    #[test]
    fn external_and_subagent_threads_never_occupy_a_cap_slot() {
        // Issue 138: a Claude reviewer streaming beside two GLM threads stood
        // the box down at "3 active / cap 3".
        let census = Census::new(
            vec![
                armed("glm-a", generating()),
                armed("glm-b", generating()),
                unpriced(
                    "review-c",
                    "Verdict review",
                    PriceClass::External,
                    generating(),
                ),
                unpriced("sub-d", "batch child", PriceClass::Subagent, generating()),
                unpriced("sub-e", "", PriceClass::Subagent, waiter()),
            ],
            3,
            0,
        );
        assert_eq!((census.active, census.dormant), (2, 0));
        assert!(!census.lane_at_cap(Provider::Glm));
        assert_eq!((census.excluded_external, census.excluded_subagent), (1, 2));
        assert_eq!(
            census.provenance_line(),
            "threads: 2 active (+0 dormant) / cap 3 per provider [codex 0 · claude 0 · glm 2] (+1 external · 2 subagent not priced)"
        );
        assert!(
            census
                .breakdown()
                .contains("review-c[generating]@w1!external\"Verdict review\"")
        );

        let external_only = Census::new(
            vec![unpriced("review", "", PriceClass::External, generating()); 5],
            3,
            0,
        );
        assert_eq!(external_only.active_count(), 0);
        assert!(!external_only.all_lanes_at_cap());
    }

    #[test]
    fn snapshots_without_price_classes_read_as_priced() {
        let legacy = r#"{"armed":[{"session":"a","signals":{"generating":true,"chain_pending":false,"pending_wake":false,"awaited_job":false,"fork_queued":false}}],"cap":3,"at":0,"active":1,"dormant":0}"#;
        let census: Census = serde_json::from_str(legacy).unwrap();
        assert_eq!(census.armed[0].class, PriceClass::Priced);
        assert_eq!(census.active_count(), 1);
        assert!(census.excluded.is_empty());
        assert_eq!(census.lane_active(Provider::Glm), 1);
    }

    fn lane(session: &str, class: PriceClass) -> ArmedThread {
        ArmedThread {
            class,
            ..armed(session, generating())
        }
    }

    #[test]
    fn each_provider_has_its_own_cap_of_three() {
        // Issue 143: 3 GLM threads used to wall Codex and Claude too.
        let mut threads: Vec<ArmedThread> = (0..3)
            .map(|index| lane(&format!("glm-{index}"), PriceClass::Priced))
            .collect();
        threads.extend((0..2).map(|index| lane(&format!("codex-{index}"), PriceClass::Codex)));
        let census = Census::new(threads.clone(), 3, 0);
        assert_eq!(
            census.lanes,
            LaneCounts {
                codex: 2,
                claude: 0,
                glm: 3
            }
        );
        assert_eq!(census.active, 5);
        assert!(census.blocks_continuation(PriceClass::Priced));
        assert!(!census.blocks_continuation(PriceClass::Codex));
        assert!(!census.blocks_continuation(PriceClass::Claude));
        assert!(!census.blocks_continuation(PriceClass::Subagent));
        assert!(!census.all_lanes_at_cap());

        threads.push(lane("codex-2", PriceClass::Codex));
        threads.extend((0..3).map(|index| lane(&format!("claude-{index}"), PriceClass::Claude)));
        let full = Census::new(threads, 3, 0);
        assert!(full.blocks_continuation(PriceClass::Codex));
        assert!(full.blocks_continuation(PriceClass::Claude));
        assert!(full.all_lanes_at_cap());
        assert_eq!(
            full.provenance_line(),
            "threads: 9 active (+0 dormant) / cap 3 per provider [codex 3 · claude 3 · glm 3]"
        );

        let unlimited = Census::new(
            (0..50)
                .map(|index| lane(&format!("g{index}"), PriceClass::Priced))
                .collect(),
            0,
            0,
        );
        assert!(!unlimited.all_lanes_at_cap());
    }

    #[test]
    fn subagents_of_every_provider_are_never_capped() {
        let census = Census::new(
            (0..20)
                .map(|index| lane(&format!("sub-{index}"), PriceClass::Subagent))
                .collect(),
            3,
            0,
        );
        assert_eq!(census.active_count(), 0);
        assert_eq!(census.excluded_subagent, 20);
        for class in [PriceClass::Priced, PriceClass::Codex, PriceClass::Claude] {
            assert!(!census.blocks_continuation(class));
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
        assert!(!census.lane_at_cap(Provider::Glm));
        assert_eq!(
            census.provenance_line(),
            "threads: 1 active (+10 dormant) / cap 3 per provider [codex 0 · claude 0 · glm 1]"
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
        assert!(census.lane_at_cap(Provider::Glm));
        assert!(!census.all_lanes_at_cap());
        assert_eq!(
            provenance_line(4, 0, 0),
            "threads: 4 active (+0 dormant) / cap unlimited"
        );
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
                unpriced("c", "reviewer", PriceClass::External, generating()),
            ],
            3,
            1_000,
        );
        write_snapshot(dir.path(), &census).unwrap();
        let read = read_fresh_snapshot(dir.path(), 1_000 + SNAPSHOT_MAX_AGE_SECS).unwrap();
        assert_eq!(read, census);
        assert_eq!(read.excluded_external, 1);
        assert!(!read.lane_at_cap(Provider::Glm));
        assert!(read_fresh_snapshot(dir.path(), 1_001 + SNAPSHOT_MAX_AGE_SECS).is_none());
    }

    #[test]
    fn journal_appends_one_line_per_decision() {
        let dir = tempfile::tempdir().unwrap();
        journal(
            dir.path(),
            "fork",
            "blocked",
            "threads: 3 active (+0 dormant) / cap 3",
            "sess-1",
            "over cap",
        )
        .unwrap();
        journal(
            dir.path(),
            "stop",
            "admitted",
            "threads: 1 active (+0 dormant) / cap 3",
            "sess-2",
            "",
        )
        .unwrap();
        let text = fs::read_to_string(journal_path(dir.path())).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(
            lines[0].contains(
                "\tfork\tblocked\tthreads: 3 active (+0 dormant) / cap 3\tsess-1\tover cap"
            )
        );
        assert!(lines[1].contains("\tstop\tadmitted\t"));
    }
}
