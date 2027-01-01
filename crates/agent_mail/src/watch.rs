//! The orchestrator watchdog (plan 048 W1): a zero-token tick on the
//! orchestrator rig that turns `rig status` into incidents, and only when an
//! incident is new (or still unresolved after its cooldown) hands a small
//! digest to the LLM orchestrator.
//!
//! Thread handoffs trigger it immediately: every Claude `Stop` saves that
//! session's last paragraph locally, and `SessionStart` sends one event to the
//! orchestrator carrying the previous thread's last paragraph in the same
//! folder, which is the handoff summary.

use crate::rig::{self, RigProbe};
use crate::{Address, Mailroom, validate_name};
use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::fs;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Inbox on the orchestrator rig that receives handoff events.
pub const WATCH_INBOX: &str = "_watch";
/// Inbox on the orchestrator rig that receives digests when no
/// `orchestrator_command` is configured.
pub const ORCHESTRATOR_INBOX: &str = "orchestrator";
const TRANSCRIPT_TAIL_BYTES: u64 = 128 * 1024;
const PARAGRAPH_MAX_CHARS: usize = 400;
const PARAGRAPH_MIN_CHARS: usize = 80;
/// A previous thread that ended longer ago than this is not a handoff.
const HANDOFF_WINDOW: chrono::Duration = chrono::Duration::minutes(60);
const LAST_RETENTION: Duration = Duration::from_secs(2 * 24 * 60 * 60);
const DIGEST_MAX_CHARS: usize = 6000;
const ESCALATE_AFTER_ROUNDS: u32 = 3;
/// Boss re-fires are bounded (issue 064, verdict-approved): an unchanged work
/// set re-wakes at most this many times, each after a cooldown that grows
/// with the round; the fire after the cap escalates one report to the owner
/// instead of spending another agent's turn, and the incident stays quiet
/// until the work set changes (`reset_key` resets `rounds`).
const BOSS_REWAKE_CAP: u32 = 3;
/// Drift must persist this many ticks: agents push all day, so a passing
/// difference between rigs is normal.
const DRIFT_TICKS: u32 = 6;
/// Issue 085: a queued Shared job's estimated wait ahead of it on its own rig
/// must exceed this before the idle-rig incident fires. The incident was
/// measured with an ~8h wait against an empty rig; half an hour of queue is
/// normal tiering, not an incident.
const IDLE_RIG_WAIT_SECS: u64 = 30 * 60;
/// Issue 086: every job rig's `~/git` clones are fast-forwarded this often
/// by a queued `rig sync` job, and sooner (at most this often) while a drift
/// incident stands.
const SYNC_INTERVAL_MS: i64 = 30 * 60 * 1000;
const DRIFT_SYNC_MIN_MS: i64 = 10 * 60 * 1000;
/// Issue 086 B: parked-branch upkeep runs once a day on one free job rig.
const BRANCH_CHECK_INTERVAL_MS: i64 = 24 * 60 * 60 * 1000;
const TICK_LOCK_STALE: Duration = Duration::from_secs(10 * 60);
const BACKLOG_ITEMS: usize = 8;
/// A thread auto_prompt touched this recently is auto_prompt's to continue
/// (plan 050): the orchestrator does not also nudge it.
const AUTO_PROMPT_OWNS_FOR: Duration = Duration::from_secs(6 * 60 * 60);
/// sprint!471: a commit younger than this at nudge time reads ACTIVE — the
/// status stamp lags the work (the Tsuki 2026-12-11 false nudge: the lane
/// landed `8a62ce497` at 16:09:36Z while the nudge rode a ~16:06Z snapshot).
/// The stalled rule refuses, never nudges, on a fresh commit.
const COMMIT_FRESH_SECS: i64 = 15 * 60;
const BACKLOG_ITEM_CHARS: usize = 160;
/// Actions kept in the state file for the boss section's recent-actions feed.
const ACTIONS_KEPT: usize = 50;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatchConfig {
    #[serde(default = "default_interval")]
    pub interval_minutes: u64,
    /// Same incident re-wakes the orchestrator at most this often.
    #[serde(default = "default_cooldown")]
    pub cooldown_minutes: u64,
    /// Runs once per digest with the digest on stdin (runtime A:
    /// `claude -p ...`). Without it, digests are mailed to `orchestrator@<this rig>`.
    #[serde(default)]
    pub orchestrator_command: Option<Vec<String>>,
    /// Extra environment for the orchestrator, e.g. Claude Code's
    /// `CLAUDE_CODE_DISABLE_CLAUDE_MDS=1`: the digest carries every
    /// instruction, so the owner's global CLAUDE.md is pure token cost there.
    #[serde(default)]
    pub orchestrator_env: BTreeMap<String, String>,
    /// Boss rules (plan 056): hourly queue ownership, false-stop forensics
    /// and stale-mail pickup. Deterministic 0-token incidents that act by
    /// directly waking a free agent, bypassing the orchestrator digest.
    #[serde(default = "default_true")]
    pub boss: bool,
    /// Repos the boss never wakes agents for (owner policy: skip seal-*
    /// issues not authored by the owner).
    #[serde(default = "default_boss_exclude_repos")]
    pub boss_exclude_repos: Vec<String>,
    /// Inboxes the boss never treats as stale: the orchestrator reply sink
    /// (boss wakes are also sent from here, so lane replies land in a
    /// no-reader inbox instead of refilling the boss inbox it drains),
    /// misaddressed placeholders, and known human inboxes on any rig. The
    /// `boss` inbox is deliberately not listed: mail addressed to the boss
    /// is the boss's to answer (plan 056 drain round).
    #[serde(default = "default_boss_exclude_inboxes")]
    pub boss_exclude_inboxes: Vec<String>,
}

/// A watchdog that has not ticked for this many intervals is down, not slow
/// (the same three-interval rule `rig status` judges the orchestrator by).
const STALE_TICK_INTERVALS: u64 = 3;

fn default_true() -> bool {
    true
}

fn default_boss_exclude_repos() -> Vec<String> {
    ["seal-game-editor", "sealm-toolkit"]
        .into_iter()
        .map(str::to_string)
        .collect()
}

fn default_boss_exclude_inboxes() -> Vec<String> {
    [
        "orchestrator",
        "self",
        "agent",
        "star",
        "golfktp",
        "amo-idle",
        "amo-zed",
        "katopz",
        "katop",
    ]
    .into_iter()
    .map(str::to_string)
    .collect()
}

fn default_interval() -> u64 {
    10
}

fn default_cooldown() -> u64 {
    30
}

impl Default for WatchConfig {
    fn default() -> Self {
        Self {
            interval_minutes: default_interval(),
            cooldown_minutes: default_cooldown(),
            orchestrator_command: None,
            orchestrator_env: BTreeMap::new(),
            boss: default_true(),
            boss_exclude_repos: default_boss_exclude_repos(),
            boss_exclude_inboxes: default_boss_exclude_inboxes(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct WatchState {
    last_tick_ms: i64,
    #[serde(default)]
    incidents: BTreeMap<String, IncidentState>,
    /// When the watchdog last queued `rig sync` on each rig (issue 086).
    #[serde(default)]
    last_sync_ms: BTreeMap<String, i64>,
    /// When the watchdog last queued `rig branch-check` (issue 086 B).
    #[serde(default)]
    last_branch_check_ms: i64,
    /// Full ticks ever run here. `last_tick_ms` alone cannot tell a watchdog
    /// that never ran from one that died, nor show a loop stuck re-ticking.
    #[serde(default)]
    ticks: u64,
    /// What the boss lane did on recent ticks, oldest first (issue 091). The
    /// log line `rig watch --once` prints carries the same counts, but nothing
    /// reads a launchd log back, so a wake nobody saw is a wake nobody can
    /// account for.
    #[serde(default)]
    actions: VecDeque<BossAction>,
    /// The open-work and stale-mail counts the boss judged at its last tick,
    /// so "the queue is empty" is checkable against what it actually saw.
    /// Empty until the boss lane's first tick on this rig.
    #[serde(default)]
    snapshot: Option<WorkSnapshot>,
    /// The rig the last tick's election picked for the boss lane (issue 151);
    /// `Some(this rig)` on the acting boss. Reported in the beat so a probe
    /// verifies the fleet converged on one boss. `None` before the first
    /// election ran here.
    #[serde(default)]
    leader: Option<String>,
}

/// The queue as the boss saw it at one tick (issue 091).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkSnapshot {
    /// Actionable items per repo, as [`crate::boss::actionable_issue_counts`]
    /// counts them.
    pub open_work: BTreeMap<String, usize>,
    /// Inboxes holding mail past the grace with no live addressee, and the
    /// messages waiting in them.
    pub stale_mail_inboxes: usize,
    pub stale_mail_messages: usize,
    /// Thread ends inside the false-stop window.
    pub thread_ends: usize,
    /// This box's continuation census (issues 124/127): `(active, cap)` from Zed's
    /// fresh snapshot; `None` when no Zed published one recently.
    #[serde(default)]
    pub continuation_census: Option<(usize, u32)>,
    /// Active threads per provider lane (issue 143: the cap is per lane).
    #[serde(default)]
    pub continuation_lanes: Option<crate::census::LaneCounts>,
}

impl WorkSnapshot {
    pub fn open_work_total(&self) -> usize {
        self.open_work.values().sum()
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct IncidentState {
    first_seen_ms: i64,
    ticks: u32,
    rounds: u32,
    last_woke_ms: i64,
    detail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reset_key: Option<String>,
    /// The incident's `min_ticks` as last detected. Persisted so the next
    /// gated action can be previewed from the state file alone; `0` on a file
    /// written before it was kept.
    #[serde(default)]
    min_ticks: u32,
}

/// One thing the boss lane did, for the recent-actions feed (issue 091).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BossAction {
    /// Unix millis.
    pub at_ms: i64,
    pub kind: ActionKind,
    /// What it acted on: the rig woken, moved to or synced, `owner` for an
    /// escalation, `orchestrator` for a digest.
    pub target: String,
    /// Fingerprints of the incidents it answered.
    pub incidents: Vec<String>,
}

impl BossAction {
    /// `woke bmo`, `moved to 4090`, `escalated to owner`: the feed row's title.
    pub fn title(&self) -> String {
        format!("{}{}", self.kind.label(), self.target)
    }

    /// The incident fingerprints, each shortened by [`short_fingerprint`].
    pub fn incident_names(&self) -> Vec<String> {
        self.incidents
            .iter()
            .map(|fingerprint| short_fingerprint(fingerprint))
            .collect()
    }
}

/// The kinds of thing the boss lane does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ActionKind {
    /// Queued a `rig sync` job (issue 086).
    Sync,
    /// Queued a `rig branch-check` job (issue 086 B).
    BranchCheck,
    /// Re-homed a queued job to an idle rig (issue 085).
    Move,
    /// Mailed the LLM orchestrator a digest.
    Digest,
    /// Woke a free agent with the housekeeping contract (plan 056).
    Wake,
    /// Escalated to the owner.
    Escalate,
}

impl ActionKind {
    /// The row title's verb, ending in the preposition its target needs.
    pub fn label(self) -> &'static str {
        match self {
            ActionKind::Sync => "queued rig sync on ",
            ActionKind::BranchCheck => "queued branch-check on ",
            ActionKind::Move => "moved job to ",
            ActionKind::Digest => "sent digest to ",
            ActionKind::Wake => "woke ",
            ActionKind::Escalate => "escalated to ",
        }
    }
}

/// An incident fingerprint with its long tail shortened: the last
/// colon-separated segment keeps its last 8 characters when longer than 24
/// (a job id, a session id), so `idle-rig:4090:01a23bce-3824-…-98d961202c53`
/// reads `idle-rig:4090:61202c53`. Everything else is returned as is.
/// Splits on segment boundaries only, so it never lands inside a character.
pub fn short_fingerprint(fingerprint: &str) -> String {
    match fingerprint.rsplit_once(':') {
        Some((head, tail)) if tail.chars().count() > 24 => {
            let kept: String = tail
                .chars()
                .rev()
                .take(8)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            format!("{head}:{kept}")
        }
        _ => fingerprint.to_string(),
    }
}

/// One thing the orchestrator should look at.
#[derive(Debug, Clone, PartialEq)]
pub struct Incident {
    /// Stable identity: the same problem keeps its fingerprint across ticks.
    pub fingerprint: String,
    pub detail: String,
    /// Ticks the condition must persist before it counts.
    pub min_ticks: u32,
    /// Boss lane only (plan 056): when the underlying work set changes
    /// (items resolve or land), a changed key starts a fresh wake cycle
    /// instead of waiting out the cooldown. `None` for ordinary incidents.
    pub reset_key: Option<String>,
}

/// A thread handoff, sent by the SessionStart hook to the orchestrator.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HandoffEvent {
    pub rig: String,
    pub cwd: String,
    pub session: String,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub previous: Option<SavedParagraph>,
}

/// The last paragraph a session wrote, saved by its Stop hook.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SavedParagraph {
    pub session: String,
    pub cwd: String,
    pub at: String,
    pub paragraph: String,
}

/// The final assistant text of a Claude transcript (`.jsonl`), reduced to its
/// last paragraph (extended backwards when that is too short to say anything),
/// read from the file's tail only.
pub fn last_paragraph(transcript: &Path) -> Option<String> {
    let mut file = fs::File::open(transcript).ok()?;
    let length = file.metadata().ok()?.len();
    file.seek(SeekFrom::Start(
        length.saturating_sub(TRANSCRIPT_TAIL_BYTES),
    ))
    .ok()?;
    let mut tail = Vec::new();
    file.read_to_end(&mut tail).ok()?;
    let tail = String::from_utf8_lossy(&tail);
    let text = tail.lines().rev().find_map(|line| {
        let value: serde_json::Value = serde_json::from_str(line).ok()?;
        if value.get("type")?.as_str()? != "assistant" {
            return None;
        }
        let text = value
            .get("message")?
            .get("content")?
            .as_array()?
            .iter()
            .filter(|block| block.get("type").and_then(|kind| kind.as_str()) == Some("text"))
            .filter_map(|block| block.get("text")?.as_str())
            .collect::<Vec<_>>()
            .join("\n\n");
        (!text.trim().is_empty()).then_some(text)
    })?;
    Some(tail_paragraphs(&text))
}

fn tail_paragraphs(text: &str) -> String {
    let mut kept: Vec<&str> = Vec::new();
    let mut length = 0;
    for paragraph in text.rsplit("\n\n").map(str::trim).filter(|p| !p.is_empty()) {
        if length >= PARAGRAPH_MIN_CHARS {
            break;
        }
        length += paragraph.chars().count();
        kept.push(paragraph);
    }
    kept.reverse();
    let joined = kept.join("\n\n");
    let total = joined.chars().count();
    match total > PARAGRAPH_MAX_CHARS {
        true => {
            let skip = total - PARAGRAPH_MAX_CHARS;
            format!("…{}", joined.chars().skip(skip).collect::<String>())
        }
        false => joined,
    }
}

/// Claude stores a session transcript under its working directory with `/`
/// (and `.`) mapped to `-`.
pub fn transcript_path(claude_home: &Path, cwd: &str, session_id: &str) -> PathBuf {
    let project = cwd.replace(['/', '\\', '.', ':'], "-");
    claude_home
        .join("projects")
        .join(project)
        .join(format!("{session_id}.jsonl"))
}

impl Mailroom {
    fn watch_dir(&self) -> PathBuf {
        self.home().join("watch")
    }

    /// Stop hook: remember this session's last paragraph (local only).
    pub(crate) fn save_last_paragraph(&self, session: &str, cwd: &str, transcript: &Path) {
        let Some(paragraph) = last_paragraph(transcript) else {
            return;
        };
        let Ok(session) = validate_name(session).map(str::to_string) else {
            return;
        };
        let dir = self.watch_dir().join("last");
        if fs::create_dir_all(&dir).is_err() {
            return;
        }
        let saved = SavedParagraph {
            session: session.clone(),
            cwd: cwd.to_string(),
            at: chrono::Utc::now().to_rfc3339(),
            paragraph,
        };
        if let Ok(bytes) = serde_json::to_vec(&saved) {
            let staged = dir.join(format!(".{session}.tmp"));
            if fs::write(&staged, bytes).is_ok() {
                fs::rename(&staged, dir.join(format!("{session}.json"))).ok();
            }
        }
    }

    /// SessionStart hook: one event per new thread, carrying the previous
    /// thread's last paragraph from the same folder (the handoff summary).
    /// A compacted or resumed session continues itself, so it sends nothing:
    /// the newest other paragraph in its folder is a neighbour's work.
    pub(crate) fn send_handoff_event(&self, session: &str, cwd: &str, source: Option<String>) {
        if matches!(source.as_deref(), Some("compact" | "resume")) {
            return;
        }
        let Ok(rigs) = self.rigs() else {
            return;
        };
        let Some(orchestrator) = rigs.orchestrator.clone() else {
            return;
        };
        let previous = self.previous_paragraph(session, cwd);
        let event = HandoffEvent {
            rig: rigs.self_rig,
            cwd: cwd.to_string(),
            session: session.to_string(),
            source,
            previous,
        };
        let Ok(body) = serde_json::to_string(&event) else {
            return;
        };
        let Ok(to) = Address::parse(&format!("{WATCH_INBOX}@{orchestrator}")) else {
            return;
        };
        if let Ok(envelope) = self.compose(&to, "hook", body, None) {
            // Unreachable orchestrator: parked in the outbox, retried later.
            self.send(&envelope).ok();
        }
    }

    fn previous_paragraph(&self, session: &str, cwd: &str) -> Option<SavedParagraph> {
        let dir = self.watch_dir().join("last");
        let now = chrono::Utc::now();
        let mut newest: Option<SavedParagraph> = None;
        for entry in fs::read_dir(&dir).ok()?.flatten() {
            let path = entry.path();
            let expired = entry
                .metadata()
                .and_then(|metadata| metadata.modified())
                .ok()
                .and_then(|modified| modified.elapsed().ok())
                .is_some_and(|age| age > LAST_RETENTION);
            if expired {
                fs::remove_file(&path).ok();
                continue;
            }
            let Ok(saved) = serde_json::from_slice::<SavedParagraph>(&fs::read(&path).ok()?) else {
                continue;
            };
            let recent = chrono::DateTime::parse_from_rfc3339(&saved.at)
                .is_ok_and(|at| now.signed_duration_since(at) < HANDOFF_WINDOW);
            if saved.session == session || saved.cwd != cwd || !recent {
                continue;
            }
            if newest.as_ref().is_none_or(|newest| saved.at > newest.at) {
                newest = Some(saved);
            }
        }
        newest
    }

    pub fn watch_config(&self) -> WatchConfig {
        fs::read(self.home().join("watch.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    pub fn set_watch_interval(&self, minutes: u64) -> Result<PathBuf> {
        anyhow::ensure!(minutes >= 1, "interval must be at least 1 minute");
        let mut config = self.watch_config();
        config.interval_minutes = minutes;
        let path = self.home().join("watch.json");
        fs::create_dir_all(self.home())?;
        fs::write(&path, serde_json::to_string_pretty(&config)? + "\n")?;
        Ok(path)
    }

    /// Whether auto_prompt manages `session_id` (see [`mark_auto_prompt_owned`]).
    pub fn auto_prompt_owns(&self, session_id: &str) -> bool {
        validate_name(session_id).is_ok()
            && fs::metadata(self.home().join("auto_prompt").join(session_id))
                .and_then(|metadata| metadata.modified())
                .ok()
                .and_then(|modified| modified.elapsed().ok())
                .is_some_and(|age| age < AUTO_PROMPT_OWNS_FOR)
    }

    /// Sets the watchdog interval on the orchestrator rig, wherever it is.
    pub fn set_orchestrator_interval(&self, minutes: u64) -> Result<()> {
        let rigs = self.rigs()?;
        let orchestrator = rigs
            .orchestrator
            .clone()
            .context("no orchestrator rig in rigs.json")?;
        if orchestrator == rigs.self_rig {
            return self.set_watch_interval(minutes).map(|_| ());
        }
        let rig = rigs
            .rigs
            .get(&orchestrator)
            .with_context(|| format!("unknown orchestrator rig {orchestrator:?}"))?;
        let command = format!(
            "{} rig watch --interval {minutes}",
            rig.bin.as_deref().unwrap_or("agent-mail")
        );
        let mut failures = Vec::new();
        for route in &rig.ssh {
            match self.ssh(route, &command, "wrote ") {
                Ok(_) => return Ok(()),
                Err(error) => failures.push(format!("{route}: {error:#}")),
            }
        }
        anyhow::bail!("could not reach {orchestrator}: {}", failures.join("; "))
    }

    /// When the watchdog last ran a full tick here (shown by `rig status`).
    pub fn watch_last_tick(&self) -> Option<chrono::DateTime<chrono::Utc>> {
        let state: WatchState = self.read_watch_state()?;
        chrono::DateTime::from_timestamp_millis(state.last_tick_ms)
    }

    fn read_watch_state(&self) -> Option<WatchState> {
        serde_json::from_slice(&fs::read(self.watch_dir().join("state.json")).ok()?).ok()
    }

    /// What the boss lane is doing on this rig, for the rig panel's Boss
    /// section (issue 091): the watchdog's heartbeat, the incidents it tracks
    /// with the action each is gated on, what it did recently, and the queue
    /// it last judged. Read from `watch/state.json`; never ticks.
    pub fn boss_status(&self) -> BossStatus {
        let config = self.watch_config();
        let now = chrono::Utc::now();
        boss_status(&config, self.read_watch_state().as_ref(), now)
    }
}

/// Whether the watchdog loop on a rig is ticking (issue 091).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Heartbeat {
    /// No tick ever completed here: nothing vouches that the loop is installed.
    NeverRan,
    Alive {
        age_min: i64,
    },
    /// Past [`STALE_TICK_INTERVALS`] intervals without a tick: the loop
    /// stopped, and with it every re-fire the fleet counts on.
    Stale {
        age_min: i64,
    },
}

impl fmt::Display for Heartbeat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Heartbeat::NeverRan => write!(f, "no watchdog tick has ever run here"),
            Heartbeat::Alive { age_min } => write!(f, "last tick {age_min} min ago"),
            Heartbeat::Stale { age_min } => {
                write!(f, "STALE: last tick {age_min} min ago")
            }
        }
    }
}

/// Why a tracked incident is not acted on yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitReason {
    /// The condition must persist `needed` ticks; `ticks` have.
    BuildingEvidence { ticks: u32, needed: u32 },
    /// It fired its rounds and escalated: silent until it clears or its work
    /// set changes.
    Capped,
}

/// What the next tick would do for a tracked incident, previewed from the
/// state file: `in_min` is how long the cooldown still holds it (`0` = the
/// next tick), assuming it is detected again with an unchanged work set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NextAction {
    Wait { reason: WaitReason },
    Wake { in_min: i64 },
    Escalate { in_min: i64 },
}

/// One tracked incident as the state file records it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackedIncident {
    pub fingerprint: String,
    pub detail: String,
    /// Unix millis.
    pub first_seen_ms: i64,
    /// Local RFC 3339.
    pub first_seen: String,
    pub ticks: u32,
    pub rounds: u32,
    /// Items in the work set, for incidents keyed on one (`boss:queue:<repo>`).
    pub open_work_items: Option<usize>,
    pub next: NextAction,
}

/// The boss lane on one rig, read from its `watch/state.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BossStatus {
    /// The boss rules are on in this rig's `watch.json`.
    pub enabled: bool,
    pub interval_minutes: u64,
    pub heartbeat: Heartbeat,
    /// Local RFC 3339, empty until the first tick.
    pub last_tick: String,
    /// Full ticks ever run here.
    pub ticks: u64,
    /// Boss-lane incidents first, then the rest, each group oldest first.
    pub incidents: Vec<TrackedIncident>,
    /// Newest first, bounded.
    pub actions: Vec<BossAction>,
    /// The queue the boss judged at its last tick; `None` until the boss lane
    /// has run here once.
    pub snapshot: Option<WorkSnapshot>,
    /// The rig the last tick's election picked to run the boss lane (issue
    /// 151); `None` before the first election ran here.
    pub leader: Option<String>,
}

/// A unix-millisecond timestamp as a local RFC 3339 string (what the rig
/// panel slices its `19:12` from); empty when the timestamp is out of range.
pub fn local_clock(at_ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(at_ms)
        .map(|at| at.with_timezone(&chrono::Local).to_rfc3339())
        .unwrap_or_default()
}

/// [`Mailroom::boss_status`] without the file read, so the staleness and
/// gating rules are testable without a mailroom. `state` is `None` when no
/// state file is readable, which reads the same as a watchdog that never ran.
fn boss_status(
    config: &WatchConfig,
    state: Option<&WatchState>,
    now: chrono::DateTime<chrono::Utc>,
) -> BossStatus {
    let now_ms = now.timestamp_millis();
    let cooldown_ms = i64::try_from(config.cooldown_minutes)
        .unwrap_or(30)
        .saturating_mul(60_000);
    let state = state.filter(|state| state.last_tick_ms > 0);
    let heartbeat = match state {
        None => Heartbeat::NeverRan,
        Some(state) => {
            let age_min = (now_ms - state.last_tick_ms).div_euclid(60_000);
            let stale_after_min = config.interval_minutes.saturating_mul(STALE_TICK_INTERVALS);
            match age_min > i64::try_from(stale_after_min).unwrap_or(i64::MAX) {
                true => Heartbeat::Stale { age_min },
                false => Heartbeat::Alive { age_min },
            }
        }
    };
    let mut incidents: Vec<TrackedIncident> = Vec::new();
    let mut actions: Vec<BossAction> = Vec::new();
    let (mut last_tick, mut ticks, mut snapshot, mut leader) = (String::new(), 0, None, None);
    if let Some(state) = state {
        last_tick = local_clock(state.last_tick_ms);
        ticks = state.ticks;
        snapshot = state.snapshot.clone();
        leader = state.leader.clone();
        actions = state.actions.iter().rev().cloned().collect();
        for (fingerprint, entry) in &state.incidents {
            incidents.push(TrackedIncident {
                fingerprint: fingerprint.clone(),
                detail: entry.detail.clone(),
                first_seen_ms: entry.first_seen_ms,
                first_seen: local_clock(entry.first_seen_ms),
                ticks: entry.ticks,
                rounds: entry.rounds,
                open_work_items: open_work_count(fingerprint, entry),
                next: preview_round(fingerprint, entry, now_ms, cooldown_ms),
            });
        }
    }
    // Boss-lane incidents first, then the rest; oldest first inside each — the
    // order the state file's map never gives (it sorts by fingerprint).
    incidents.sort_by_key(|incident| {
        (
            !incident.fingerprint.starts_with("boss:"),
            incident.first_seen_ms,
        )
    });
    BossStatus {
        enabled: config.boss,
        interval_minutes: config.interval_minutes,
        heartbeat,
        last_tick,
        ticks,
        incidents,
        actions,
        snapshot,
        leader,
    }
}

/// The item count at the front of a work-set key (`21:a.md,b.md`), for the
/// one incident family that carries one.
fn open_work_count(fingerprint: &str, entry: &IncidentState) -> Option<usize> {
    if !fingerprint.starts_with("boss:queue:") {
        return None;
    }
    entry.reset_key.as_deref().and_then(work_set_count)
}

/// The boss lane's beat as one rig reports it to the others (issue 091), for
/// `rig status` and the rig panel on a rig that does not run the lane: enough
/// to vouch that the watchdog there is ticking, without shipping its incident
/// table over the wire on every probe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BossBeat {
    /// The boss rules are on in that rig's `watch.json`.
    pub enabled: bool,
    pub interval_minutes: u64,
    /// Judged on the reporting rig, against its own clock.
    pub heartbeat: Heartbeat,
    /// Full ticks ever run there.
    pub ticks: u64,
    /// The queue the boss judged at its last tick; `None` until the boss lane
    /// has run there once.
    pub snapshot: Option<WorkSnapshot>,
    /// Who that rig's last tick elected for the boss lane (issue 151): the
    /// self-claim of the acting boss, the leader's name on a follower,
    /// absent on an agent-mail too old to elect. Candidacy ignores it — the
    /// election needs only `enabled` and a live heartbeat, so old and new
    /// binaries elect identically; it is how the fleet *verifies* one boss.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leader: Option<String>,
}

impl BossBeat {
    pub fn from_status(status: &BossStatus) -> Self {
        Self {
            enabled: status.enabled,
            interval_minutes: status.interval_minutes,
            heartbeat: status.heartbeat,
            ticks: status.ticks,
            snapshot: status.snapshot.clone(),
            leader: status.leader.clone(),
        }
    }
}

/// Who runs the boss lane (issue 151): the highest-ranked rig whose watchdog
/// is demonstrably alive, elected from the beats the probes bring home. A
/// pure function of shared facts, so every rig converges on the same leader
/// with no vote and no extra round-trips. Rank: the designated orchestrator
/// first, then `runner` rigs, then the other job rigs, then rigs that take
/// no jobs by name (they travel; the owner's laptop leads only when nothing
/// else is alive). `None` when no rig is eligible — every boss is switched
/// off or dead, and the lane is intentionally down.
fn elect_leader<'a>(
    beats: impl IntoIterator<Item = (&'a str, Option<&'a BossBeat>)>,
    rigs: &crate::Rigs,
) -> Option<String> {
    let orchestrator = rigs.orchestrator.as_deref();
    beats
        .into_iter()
        .filter_map(|(name, beat)| {
            let beat = beat?;
            (beat.enabled && matches!(beat.heartbeat, Heartbeat::Alive { .. })).then(|| {
                (
                    Some(name) != orchestrator,
                    rigs.rigs.get(name).and_then(|rig| rig.role.as_deref()) != Some("runner"),
                    rigs.rigs.get(name).is_some_and(|rig| !rig.accepts_jobs),
                    name.to_string(),
                )
            })
        })
        .min()
        .map(|(_, _, _, name)| name)
}

/// Called by Zed's auto_prompt whenever it handles a stopped thread that has
/// auto_prompt on: for the next few hours that thread's continuation is
/// auto_prompt's, and the orchestrator watchdog leaves it alone (no double
/// nudges, no double token spend). A no-op where agent-mail is not set up.
pub fn mark_auto_prompt_owned(session_id: &str) {
    let Ok(mailroom) = Mailroom::from_env() else {
        return;
    };
    if mailroom.rigs().is_err() || validate_name(session_id).is_err() {
        return;
    }
    let dir = mailroom.home().join("auto_prompt");
    if fs::create_dir_all(&dir).is_ok() {
        fs::write(dir.join(session_id), chrono::Utc::now().to_rfc3339()).ok();
    }
}

/// Hands `session_id` back to the orchestrator watchdog (i118): auto_prompt
/// decided to take no action on its stop, so the thread is not being
/// continued and the watchdog's false-stop lane may nudge it. A no-op where
/// agent-mail is not set up or the thread was never marked.
pub fn release_auto_prompt_owned(session_id: &str) -> std::io::Result<()> {
    let Ok(mailroom) = Mailroom::from_env() else {
        return Ok(());
    };
    if validate_name(session_id).is_err() {
        return Ok(());
    }
    match fs::remove_file(mailroom.home().join("auto_prompt").join(session_id)) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// What a tick did, for the log line.
#[derive(Debug, Default)]
pub struct TickReport {
    pub ran: bool,
    /// The rig this tick's election picked for the boss lane (issue 151);
    /// `None` when no rig is eligible. `Some(this rig)` ran the lane,
    /// `Some(other)` stood this tick down.
    pub leader: Option<String>,
    pub events: usize,
    pub incidents: usize,
    pub woke: usize,
    pub escalated: usize,
    /// Queued jobs the watchdog itself re-homed to an idle rig (issue 085).
    /// Only `--movable` jobs move; a refused move leaves the incident to the
    /// ordinary wake/escalate ladder.
    pub moved: usize,
    /// Rigs a `rig sync` job was queued on this tick (issue 086).
    pub synced: usize,
}

/// One watchdog tick. Exits immediately unless the interval elapsed, a
/// handoff event arrived, or `force` is set; costs no tokens unless an
/// incident is new or due again.
pub fn tick(mailroom: &Mailroom, force: bool) -> Result<TickReport> {
    let config = mailroom.watch_config();
    let dir = mailroom.watch_dir();
    fs::create_dir_all(&dir)?;
    let state_path = dir.join("state.json");
    let mut state: WatchState = fs::read(&state_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    let now = chrono::Utc::now().timestamp_millis();
    let interval_ms = i64::try_from(config.interval_minutes)
        .unwrap_or(10)
        .saturating_mul(60_000);
    let watch_names = [WATCH_INBOX.to_string()];
    let due = force || now - state.last_tick_ms >= interval_ms;
    if !due && !mailroom.has_mail(&watch_names) {
        return Ok(TickReport::default());
    }
    let _lock = match TickLock::acquire(&dir.join("tick.lock")) {
        Ok(lock) => lock,
        Err(held) => {
            // Said out loud (issue 111): a silent skip reads as "nothing to
            // do" to whoever probes the lane by hand.
            eprintln!("[watch] tick skipped: {held}");
            return Ok(TickReport::default());
        }
    };
    // Before the election: the other flushers live inside agent sessions, so on
    // a rig without one this tick is the only thing that delivers parked mail.
    // `rig probe` must not do it, as one dead route outlasts its SSH timeout.
    mailroom.flush_outbox();
    let events: Vec<HandoffEvent> = mailroom
        .claim(&watch_names)?
        .into_iter()
        .filter_map(|envelope| serde_json::from_str(&envelope.body).ok())
        .collect();
    let rigs = mailroom.rigs()?;
    let results = rig::status(mailroom, &[])?;

    // One boss at a time (issue 151): every tick elects from the beats the
    // probes just brought home, and only the elected rig acts — the others
    // keep their heartbeat fresh and stand down, so the fleet converges on
    // one boss whether every box is up or only one is. This rig is alive by
    // construction (it is executing a tick), so its own candidacy rides on
    // the boss switch alone and never on the cached probe's heartbeat: a
    // fresh install has no tick history yet and must still be able to start.
    let self_beat = config.boss.then(|| BossBeat {
        enabled: true,
        interval_minutes: config.interval_minutes,
        heartbeat: Heartbeat::Alive { age_min: 0 },
        ticks: 0,
        snapshot: None,
        leader: None,
    });
    let leader = elect_leader(
        std::iter::once((rigs.self_rig.as_str(), self_beat.as_ref())).chain(
            results.iter().filter_map(|(name, outcome, _)| {
                let probe = outcome.as_ref().ok()?;
                (name != &rigs.self_rig).then(|| (name.as_str(), probe.boss.as_ref()))
            }),
        ),
        &rigs,
    );
    state.leader = leader.clone();
    if leader.as_deref() != Some(rigs.self_rig.as_str()) {
        // Stood down: the elected leader acts; this tick only keeps the
        // heartbeat fresh so the others keep this rig in their election.
        state.last_tick_ms = now;
        state.ticks = state.ticks.saturating_add(1);
        write_state(&state_path, &state)?;
        eprintln!(
            "[watch] stood down: the boss lane runs on {}",
            leader
                .as_deref()
                .unwrap_or("no eligible rig (every boss is off or dead)")
        );
        return Ok(TickReport {
            ran: true,
            leader,
            ..TickReport::default()
        });
    }
    let mut incidents = detect(&results, &rigs, &events, interval_ms);
    // Issue 086: drift is mostly stale clones, which a sync fixes with no
    // tokens; the incident only reaches an agent if it outlives DRIFT_TICKS,
    // i.e. the sync left residue (dirty/unpushed/live checkouts).
    let drift = incidents
        .iter()
        .any(|incident| incident.fingerprint == "drift");
    let mut actions: Vec<BossAction> = Vec::new();
    let mut synced = 0;
    for rig_name in sync_due_rigs(&results, &rigs, &state.last_sync_ms, now, drift) {
        let spec = sync_job_spec(&rigs, &rig_name);
        match mailroom.enqueue_on_rig(&rig_name, &spec) {
            Ok(()) => {
                state.last_sync_ms.insert(rig_name.clone(), now);
                synced += 1;
                actions.push(BossAction {
                    at_ms: now,
                    kind: ActionKind::Sync,
                    target: rig_name,
                    incidents: Vec::new(),
                });
            }
            Err(error) => eprintln!("[watch] queueing rig sync on {rig_name} failed: {error:#}"),
        }
    }
    if now - state.last_branch_check_ms >= BRANCH_CHECK_INTERVAL_MS
        && let Some(rig_name) = branch_check_rig(&results, &rigs)
    {
        let mut spec = sync_job_spec(&rigs, &rig_name);
        spec.title = crate::branch_upkeep::BRANCH_CHECK_JOB_TITLE.into();
        spec.argv.truncate(2);
        spec.argv.push("branch-check".into());
        spec.est_secs = Some(60 * 60);
        spec.timeout_secs = Some(4 * 60 * 60);
        spec.needs.cores = 4.0;
        spec.needs.mem_gb = 8.0;
        match mailroom.enqueue_on_rig(&rig_name, &spec) {
            Ok(()) => {
                state.last_branch_check_ms = now;
                actions.push(BossAction {
                    at_ms: now,
                    kind: ActionKind::BranchCheck,
                    target: rig_name,
                    incidents: Vec::new(),
                });
            }
            Err(error) => {
                eprintln!("[watch] queueing rig branch-check on {rig_name} failed: {error:#}")
            }
        }
    }

    // The boss lane (plan 056): deterministic queue-ownership, false-stop and
    // stale-mail rules over the same snapshot. Its incidents skip the LLM
    // orchestrator and wake a free agent directly.
    if config.boss {
        let exclude: BTreeSet<String> = config.boss_exclude_repos.iter().cloned().collect();
        let exclude_inboxes: BTreeSet<String> =
            config.boss_exclude_inboxes.iter().cloned().collect();
        let open_work = crate::boss::scan_open_work(&repo_roots(), chrono::Utc::now(), &exclude);
        let ends = crate::boss::recent_thread_ends(
            mailroom,
            chrono::Utc::now(),
            crate::boss::THREAD_END_WINDOW,
        );
        let live = mailroom.live_agents();
        let live_names: BTreeSet<String> = results
            .iter()
            .filter_map(|(_, outcome, _)| outcome.as_ref().ok())
            .flat_map(|probe| probe.agents.iter().map(|agent| agent.name.clone()))
            .chain(live.iter().map(|agent| agent.name.clone()))
            .collect();
        let wake_sessions = crate::session_record::SessionLiveness::from_env(mailroom)
            .map_err(|error| eprintln!("[watch] session liveness unavailable: {error:#}"))
            .ok();
        let mail = crate::boss::stale_mail(
            mailroom,
            chrono::Utc::now(),
            crate::boss::MAIL_GRACE,
            &live_names,
            &exclude_inboxes,
            wake_sessions.as_ref(),
        );
        let online: Vec<(&str, &RigProbe)> = results
            .iter()
            .filter_map(|(name, outcome, _)| {
                outcome.as_ref().ok().map(|probe| (name.as_str(), probe))
            })
            .collect();
        incidents.extend(crate::boss::detect(
            &online,
            &rigs,
            &open_work,
            &ends,
            &mail,
            chrono::Utc::now(),
            !live.is_empty(),
        ));
        let mut open_work_counts: BTreeMap<String, usize> = BTreeMap::new();
        for work in &open_work {
            *open_work_counts.entry(work.repo.clone()).or_default() += 1;
        }
        let census =
            crate::census::read_fresh_snapshot(mailroom.home(), chrono::Utc::now().timestamp());
        state.snapshot = Some(WorkSnapshot {
            open_work: open_work_counts,
            stale_mail_inboxes: mail.len(),
            stale_mail_messages: mail.iter().map(|stale| stale.pending).sum(),
            thread_ends: ends.len(),
            continuation_census: census.as_ref().map(|census| {
                // Issue 144: one display number; mixed lanes show the shared key.
                let cap = census
                    .caps
                    .and_then(|caps| caps.uniform())
                    .unwrap_or(census.cap);
                (census.active_count(), cap)
            }),
            continuation_lanes: census.as_ref().map(|census| {
                let mut lanes = crate::census::LaneCounts::default();
                for provider in crate::census::Provider::ALL {
                    *lanes.slot(provider) = census.lane_active(provider);
                }
                lanes
            }),
        });
    }

    let cooldown_ms = i64::try_from(config.cooldown_minutes)
        .unwrap_or(30)
        .saturating_mul(60_000);
    let mut report = TickReport {
        ran: true,
        leader,
        events: events.len(),
        incidents: incidents.len(),
        synced,
        ..TickReport::default()
    };
    let mut to_wake = Vec::new();
    let mut to_escalate = Vec::new();
    let current: Vec<&str> = incidents
        .iter()
        .map(|incident| incident.fingerprint.as_str())
        .collect();
    state
        .incidents
        .retain(|fingerprint, _| current.contains(&fingerprint.as_str()));
    for incident in &incidents {
        let entry = state
            .incidents
            .entry(incident.fingerprint.clone())
            .or_insert_with(|| IncidentState {
                first_seen_ms: now,
                ..IncidentState::default()
            });
        match gate_round(entry, incident, now, cooldown_ms) {
            RoundGate::Wait => {}
            RoundGate::Wake => {
                // Issue 085 auto-move: a movable queued job the idle-rig rule
                // fires for is re-homed by the watchdog itself — zero tokens,
                // no wake. The same gates apply (min_ticks + cooldown), and a
                // refused move falls through to the ordinary wake ladder (the
                // escalation ladder covers a persistent refusal). Pinned jobs
                // never move; their incident wakes the orchestrator to mail.
                if let Some(moved) =
                    try_auto_move(&incident.fingerprint, &results, |rig, id, action| {
                        mailroom.job_on_rig(rig, id, action)
                    })
                {
                    match moved {
                        Ok(report_line) => {
                            report.moved += 1;
                            eprintln!("[watch] {report_line}");
                            actions.push(BossAction {
                                at_ms: now,
                                kind: ActionKind::Move,
                                target: quiet_of(&incident.fingerprint).to_string(),
                                incidents: vec![incident.fingerprint.clone()],
                            });
                            // Resolved by our own act: the next probe drops the
                            // job from the busy queue and the incident clears.
                            continue;
                        }
                        Err(error) => {
                            eprintln!(
                                "[watch] auto-move for {} refused — falling back to mail: {error:#}",
                                incident.fingerprint
                            );
                        }
                    }
                }
                to_wake.push(incident.clone());
            }
            RoundGate::Escalate => to_escalate.push(incident.clone()),
        }
    }
    // The tick is on record before anything is delivered: a crash mid-delivery
    // must not replay the round, and the panel reads this heartbeat.
    state.last_tick_ms = now;
    state.ticks = state.ticks.saturating_add(1);
    write_state(&state_path, &state)?;

    let (boss_wake, llm_wake): (Vec<Incident>, Vec<Incident>) = to_wake
        .into_iter()
        .partition(|incident| incident.fingerprint.starts_with("boss:"));
    let boss_wake = defer_refires_over_cap(mailroom, boss_wake);
    if !boss_wake.is_empty() {
        let woken = deliver_boss(mailroom, &rigs, &results, &boss_wake);
        report.woke = woken.len();
        actions.extend(woken.into_iter().map(|target| {
            BossAction {
                at_ms: now,
                kind: ActionKind::Wake,
                target,
                incidents: boss_wake
                    .iter()
                    .map(|incident| incident.fingerprint.clone())
                    .collect(),
            }
        }));
    }
    if !llm_wake.is_empty() {
        let mut digest = digest(&llm_wake, &results, &rigs.self_rig);
        // Work to hand out, only when someone is idle: zero cost otherwise.
        if llm_wake
            .iter()
            .any(|incident| incident.fingerprint.starts_with("stalled:"))
        {
            let items = backlog(&repo_roots(), chrono::Utc::now());
            if !items.is_empty() {
                digest.push_str(
                    "\n## Backlog (unclaimed `- [ ]` items, newest plans first; suggest one to an idle \
                     agent in the same repo, it claims it with the `**Claimed:**` lease)\n",
                );
                for item in items {
                    digest.push_str(&format!("- {item}\n"));
                }
            }
        }
        fs::write(dir.join("last_digest.md"), &digest).ok();
        deliver_digest(mailroom, &config, &rigs.self_rig, digest)?;
        report.woke += llm_wake.len();
        actions.push(BossAction {
            at_ms: now,
            kind: ActionKind::Digest,
            target: "orchestrator".into(),
            incidents: llm_wake
                .iter()
                .map(|incident| incident.fingerprint.clone())
                .collect(),
        });
    }
    if !to_escalate.is_empty() {
        let body = format!(
            "Orchestrator escalation: {} incident(s) still unresolved after {ESCALATE_AFTER_ROUNDS} rounds.\n{}",
            to_escalate.len(),
            to_escalate
                .iter()
                .map(|incident| format!("- {}", incident.detail))
                .collect::<Vec<_>>()
                .join("\n")
        );
        if let Ok(to) = Address::parse(&format!("{}@m3", rig::OWNER_INBOX))
            && let Ok(envelope) = mailroom.compose(&to, "orchestrator", body, None)
            && mailroom.send(&envelope).is_ok()
        {
            actions.push(BossAction {
                at_ms: now,
                kind: ActionKind::Escalate,
                target: rig::OWNER_INBOX.into(),
                incidents: to_escalate
                    .iter()
                    .map(|incident| incident.fingerprint.clone())
                    .collect(),
            });
        }
        report.escalated = to_escalate.len();
    }
    // What the tick did outlives it (issue 091). A failure here is logged,
    // not returned: the actions already happened, and the tick's caller must
    // not read a failed bookkeeping write as a failed round.
    if state.record_actions(actions)
        && let Err(error) = write_state(&state_path, &state)
    {
        eprintln!("[watch] recording the tick's actions failed: {error:#}");
    }
    Ok(report)
}

impl WatchState {
    /// Appends what one tick did, oldest first, keeping only the newest
    /// [`ACTIONS_KEPT`]. Returns whether anything was recorded.
    fn record_actions(&mut self, actions: Vec<BossAction>) -> bool {
        if actions.is_empty() {
            return false;
        }
        self.actions.extend(actions);
        while self.actions.len() > ACTIONS_KEPT {
            self.actions.pop_front();
        }
        true
    }
}

/// Replaces the state file in one step, so a reader (the rig panel, `rig
/// status`) never sees a half-written file and mistakes it for no watchdog.
fn write_state(path: &Path, state: &WatchState) -> Result<()> {
    let staged = path.with_extension("tmp");
    fs::write(&staged, serde_json::to_vec_pretty(state)?)?;
    fs::rename(&staged, path)?;
    Ok(())
}

/// Rigs due a `rig sync` job (issue 086): online, Unix (the 4090 keeps its
/// `gitsync` scheduled task), taking jobs, past the interval (or the shorter
/// drift interval), with no sync already queued or running, and no gate or
/// Exclusive job running — those read sibling clones, which must not move
/// under them. Pure, so the gating stays testable without a fleet.
fn sync_due_rigs(
    results: &[(String, Result<RigProbe>, Duration)],
    rigs: &crate::Rigs,
    last_sync_ms: &BTreeMap<String, i64>,
    now: i64,
    drift: bool,
) -> Vec<String> {
    let interval = match drift {
        true => DRIFT_SYNC_MIN_MS,
        false => SYNC_INTERVAL_MS,
    };
    results
        .iter()
        .filter_map(|(name, outcome, _)| outcome.as_ref().ok().map(|probe| (name, probe)))
        .filter(|(_, probe)| probe.os != "windows")
        .filter(|(name, _)| {
            rigs.rigs
                .get(name.as_str())
                .is_some_and(|rig| rig.accepts_jobs)
        })
        .filter(|(name, _)| {
            last_sync_ms
                .get(name.as_str())
                .is_none_or(|last| now - last >= interval)
        })
        .filter(|(_, probe)| {
            let title =
                |job: &crate::jobs::JobLine| job.title.clone().unwrap_or_else(|| job.text.clone());
            let already_queued = probe
                .running
                .iter()
                .chain(&probe.queued)
                .any(|job| title(job) == crate::sync::SYNC_JOB_TITLE);
            let holds_clones = probe.running.iter().any(|job| {
                job.lane.as_deref() == Some("Exclusive")
                    || title(job).to_lowercase().contains("gate")
            });
            !already_queued && !holds_clones
        })
        .map(|(name, _)| name.clone())
        .collect()
}

/// Where today's branch upkeep runs: a free Unix job rig (the same gates as
/// the sync, ignoring its interval), the `runner` role first — bmo is the
/// natural home, its clones kept fresh by the sync — else the first by name.
fn branch_check_rig(
    results: &[(String, Result<RigProbe>, Duration)],
    rigs: &crate::Rigs,
) -> Option<String> {
    let busy_with_upkeep = results.iter().any(|(_, outcome, _)| {
        outcome.as_ref().is_ok_and(|probe| {
            probe.running.iter().chain(&probe.queued).any(|job| {
                job.title.as_deref() == Some(crate::branch_upkeep::BRANCH_CHECK_JOB_TITLE)
            })
        })
    });
    if busy_with_upkeep {
        return None;
    }
    let free = sync_due_rigs(results, rigs, &BTreeMap::new(), 0, false);
    let runner = free.iter().find(|name| {
        rigs.rigs
            .get(name.as_str())
            .and_then(|rig| rig.role.as_deref())
            == Some("runner")
    });
    runner.or(free.first()).cloned()
}

fn sync_job_spec(rigs: &crate::Rigs, rig_name: &str) -> crate::jobs::JobSpec {
    let bin = rigs
        .rigs
        .get(rig_name)
        .and_then(|rig| rig.bin.clone())
        .unwrap_or_else(|| "agent-mail".into());
    crate::jobs::JobSpec {
        id: uuid::Uuid::now_v7().to_string(),
        lane: crate::jobs::Lane::Shared,
        title: crate::sync::SYNC_JOB_TITLE.into(),
        argv: vec![bin, "rig".into(), "sync".into()],
        payload_declared: Vec::new(),
        base_est_secs: None,
        isolated: Some(false),
        load_invariant: false,
        gpu_serial: false,
        no_cap: false,
        cwd: None,
        needs: crate::jobs::Needs {
            cores: 1.0,
            mem_gb: 1.0,
            ..crate::jobs::Needs::default()
        },
        key: None,
        notify: None,
        notify_mode: crate::MailMode::Queued,
        timeout_secs: Some(15 * 60),
        worktree: None,
        mirror: None,
        verify: None,
        result_path: None,
        est_secs: Some(120),
        urgent: false,
        movable: false,
        moved_from: None,
        tenant: None,
        env: Default::default(),
        submitted_at: chrono::Utc::now().to_rfc3339(),
    }
}

struct TickLock(PathBuf);

/// One tick's decision for one incident: wait, wake a resolver, or escalate
/// to the owner. Extracted pure from [`tick`] so the cooldown semantics —
/// including the boss exceptions — stay unit-testable without a fleet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RoundGate {
    Wait,
    Wake,
    Escalate,
}

fn gate_round(
    entry: &mut IncidentState,
    incident: &Incident,
    now: i64,
    cooldown_ms: i64,
) -> RoundGate {
    entry.ticks += 1;
    entry.detail = incident.detail.clone();
    entry.min_ticks = incident.min_ticks;
    // The cooldown is anchored to the last real wake, NOT to `rounds`: a
    // boss work-set key changes the moment the woken agent writes its own
    // `**Claimed:**` lease, and resetting `rounds` alone would re-wake on
    // the next tick. `rounds` stays the escalation counter only.
    let since_wake = now - entry.last_woke_ms;
    let woke_before = entry.last_woke_ms != 0;
    // The queue grew (new items landed) — allowed to re-fire sooner than the
    // full cooldown, but never while a fresh wake is still young.
    let queue_grew = incident
        .reset_key
        .as_deref()
        .and_then(work_set_count)
        .zip(entry.reset_key.as_deref().and_then(work_set_count))
        .is_some_and(|(new, old)| new > old);
    if entry.reset_key != incident.reset_key {
        entry.reset_key = incident.reset_key.clone();
        entry.rounds = 0;
    }
    let gate = decide_round(
        incident.fingerprint.starts_with("boss:"),
        entry.ticks,
        entry.rounds,
        incident.min_ticks,
        since_wake,
        woke_before,
        queue_grew,
        cooldown_ms,
    );
    if gate != RoundGate::Wait {
        entry.rounds += 1;
        entry.last_woke_ms = now;
    }
    gate
}

/// The item count at the front of a work-set key (`21:a.md,b.md`).
fn work_set_count(key: &str) -> Option<usize> {
    key.split(':').next().and_then(|count| count.parse().ok())
}

/// One tick's verdict for one incident. Pure over the counts the tick's
/// bookkeeping leaves, so [`gate_round`] (which fires it) and
/// [`preview_round`] (which only predicts it) can never disagree.
/// `ticks`/`rounds` are the entry's counts as of this tick; `rounds` is the
/// number of rounds already fired, i.e. before this one.
fn decide_round(
    boss: bool,
    ticks: u32,
    rounds: u32,
    min_ticks: u32,
    since_wake: i64,
    woke_before: bool,
    queue_grew: bool,
    cooldown_ms: i64,
) -> RoundGate {
    if ticks < min_ticks {
        return RoundGate::Wait;
    }
    // Escalated once: stay silent until the incident clears, so a stuck
    // problem never keeps waking agents (and spending their tokens). Boss
    // incidents (plan 056) never escalate — the gating law sends
    // non-credential decisions to Claude via the woken agent, not to the
    // owner — and wait out a run-length cooldown, because one bounded
    // housekeeping run outlasts the ordinary 30-min cooldown.
    if !boss && rounds > ESCALATE_AFTER_ROUNDS {
        return RoundGate::Wait;
    }
    if boss && rounds > BOSS_REWAKE_CAP {
        return RoundGate::Wait;
    }
    // Details drift every tick (idle minutes, heads), so only a new
    // fingerprint wakes immediately; a known one waits out its cooldown.
    // The boss cooldown grows with the round (issue 064): an unconverted
    // queue is re-waked at 1×, then 2×, then 3× the base cooldown before
    // the cap report.
    let incident_cooldown = match boss {
        true => BOSS_COOLDOWN_MS * rounds.max(1) as i64,
        false => cooldown_ms,
    };
    let in_cooldown = woke_before && since_wake < incident_cooldown;
    let regrown = queue_grew && since_wake >= BOSS_REGROW_COOLDOWN_MS;
    if in_cooldown && !regrown {
        return RoundGate::Wait;
    }
    let fired = rounds + 1;
    match fired > ESCALATE_AFTER_ROUNDS && !boss {
        true => RoundGate::Escalate,
        // The boss cap report (issue 064): past BOSS_REWAKE_CAP wakes the
        // next fire escalates to the owner instead of waking an agent.
        false if boss && fired > BOSS_REWAKE_CAP => RoundGate::Escalate,
        false => RoundGate::Wake,
    }
}

/// What the next tick would do to a tracked incident, read off the state
/// file without touching it: the same [`decide_round`] the tick runs, fed the
/// entry's persisted counts one tick later, an unchanged work set (no reset,
/// no regrowth) and the incident's last `min_ticks`. An incident that clears
/// before then is simply not detected, and nothing here fires.
fn preview_round(
    fingerprint: &str,
    entry: &IncidentState,
    now_ms: i64,
    cooldown_ms: i64,
) -> NextAction {
    let boss = fingerprint.starts_with("boss:");
    let ticks = entry.ticks.saturating_add(1);
    if ticks < entry.min_ticks {
        return NextAction::Wait {
            reason: WaitReason::BuildingEvidence {
                ticks: entry.ticks,
                needed: entry.min_ticks,
            },
        };
    }
    let capped = match boss {
        true => entry.rounds > BOSS_REWAKE_CAP,
        false => entry.rounds > ESCALATE_AFTER_ROUNDS,
    };
    if capped {
        return NextAction::Wait {
            reason: WaitReason::Capped,
        };
    }
    // The gate as the next tick would run it, `since_wake` ms after the last
    // wake: no reset and no regrowth, so an unchanged work set.
    let verdict = |since_wake: i64| {
        decide_round(
            boss,
            ticks,
            entry.rounds,
            entry.min_ticks,
            since_wake,
            entry.last_woke_ms != 0,
            false,
            cooldown_ms,
        )
    };
    let as_action = |gate: RoundGate, in_min: i64| match gate {
        RoundGate::Escalate => NextAction::Escalate { in_min },
        _ => NextAction::Wake { in_min },
    };
    let since_now = now_ms - entry.last_woke_ms;
    match verdict(since_now) {
        RoundGate::Wait => {}
        fires_now => return as_action(fires_now, 0),
    }
    // Held by its cooldown only (evidence and cap were ruled out above): it
    // fires once the cooldown has passed.
    let cooldown_ms = match boss {
        true => BOSS_COOLDOWN_MS * entry.rounds.max(1) as i64,
        false => cooldown_ms,
    };
    let remaining_ms = (entry.last_woke_ms + cooldown_ms - now_ms).max(0);
    let in_min = remaining_ms / 60_000 + i64::from(remaining_ms % 60_000 > 0);
    as_action(verdict(cooldown_ms), in_min)
}

/// Why [`TickLock::acquire`] refused: a live holder, by pid when it wrote one.
#[derive(Debug, PartialEq, Eq)]
struct TickLockHeld {
    pid: Option<u32>,
    age: Duration,
}

impl fmt::Display for TickLockHeld {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.pid {
            Some(pid) => write!(
                formatter,
                "lock held by pid {pid}, age {}s",
                self.age.as_secs()
            ),
            None => write!(
                formatter,
                "lock held (no pid recorded), age {}s",
                self.age.as_secs()
            ),
        }
    }
}

impl TickLock {
    /// Takes the tick lock, recording this process's pid in it. A lock is
    /// reclaimed when older than [`TICK_LOCK_STALE`] OR when its recorded
    /// holder is dead (issue 111: a hard-killed tick never runs `Drop`, and
    /// its corpse used to bounce every tick for 10 minutes).
    fn acquire(path: &Path) -> std::result::Result<Self, TickLockHeld> {
        Self::acquire_with(path, crate::process_alive)
    }

    fn acquire_with(
        path: &Path,
        alive: impl Fn(u32) -> bool,
    ) -> std::result::Result<Self, TickLockHeld> {
        let read_holder = || {
            let age = fs::metadata(path)
                .and_then(|metadata| metadata.modified())
                .ok()
                .and_then(|modified| modified.elapsed().ok())?;
            let pid = fs::read_to_string(path)
                .ok()
                .and_then(|text| text.trim().parse::<u32>().ok());
            Some(TickLockHeld { pid, age })
        };
        if let Some(holder) = read_holder() {
            let dead = holder.pid.is_some_and(|pid| !alive(pid));
            if holder.age > TICK_LOCK_STALE || dead {
                fs::remove_file(path).ok();
            }
        }
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
        {
            Ok(mut file) => {
                use std::io::Write as _;
                write!(file, "{}", std::process::id()).ok();
                Ok(Self(path.to_path_buf()))
            }
            Err(_) => Err(read_holder().unwrap_or(TickLockHeld {
                pid: None,
                age: Duration::ZERO,
            })),
        }
    }
}

impl Drop for TickLock {
    fn drop(&mut self) {
        fs::remove_file(&self.0).ok();
    }
}

/// The deterministic rules. Pure over the fleet snapshot so it is testable.
pub fn detect(
    results: &[(String, Result<RigProbe>, Duration)],
    rigs: &crate::Rigs,
    events: &[HandoffEvent],
    interval_ms: i64,
) -> Vec<Incident> {
    let mut incidents = Vec::new();
    let accepts_jobs = |name: &str| rigs.rigs.get(name).is_none_or(|rig| rig.accepts_jobs);
    let online: Vec<(&String, &RigProbe)> = results
        .iter()
        .filter_map(|(name, outcome, _)| outcome.as_ref().ok().map(|probe| (name, probe)))
        .collect();

    for (name, outcome, _) in results {
        // m3 travels and sleeps; its absence is normal.
        if outcome.is_err() && accepts_jobs(name) {
            incidents.push(Incident {
                fingerprint: format!("offline:{name}"),
                detail: format!("rig {name} is offline"),
                min_ticks: 2,
                reset_key: None,
            });
        }
    }
    // A watchdog's own death (issue 091), seen from a rig that still ticks: a
    // dead loop cannot report itself. The designated orchestrator must tick;
    // `boss` is on by default in every rig's config, so any other rig counts
    // only once it has ticked before, and never one that travels and sleeps.
    for (name, probe) in &online {
        let designated = rigs.orchestrator.as_deref() == Some(name.as_str());
        let Some(beat) = &probe.boss else { continue };
        let dead = match beat.heartbeat {
            Heartbeat::Alive { .. } => false,
            Heartbeat::NeverRan => designated,
            Heartbeat::Stale { .. } => designated || accepts_jobs(name),
        };
        if !dead || !beat.enabled || **name == rigs.self_rig {
            continue;
        }
        incidents.push(Incident {
            fingerprint: format!("boss:heartbeat:{name}"),
            detail: format!(
                "the boss watchdog on {name} is not ticking ({beat}): its re-fires, \
                 escalations and moves have stopped — check `launchctl list | grep \
                 dev.agent-mail.watch` on that rig and re-bootstrap its plist (`rig watch \
                 --install` rewrites it and prints the load command)",
                beat = beat.heartbeat
            ),
            min_ticks: 2,
            reset_key: None,
        });
    }
    for (name, probe) in &online {
        if let Some(reason) = &probe.blind {
            incidents.push(Incident {
                fingerprint: format!("blind:{name}"),
                detail: format!("rig {name} cannot classify processes: {reason}"),
                min_ticks: 1,
                reset_key: None,
            });
        }
        if !accepts_jobs(name) {
            let queue_worthy = queue_worthy_contenders(probe);
            if !queue_worthy.is_empty() {
                let commands = summarize_contenders(queue_worthy);
                incidents.push(Incident {
                    fingerprint: format!("no-jobs-rig-busy:{name}"),
                    detail: format!("{name} takes no jobs but runs heavy work: {commands}"),
                    min_ticks: 1,
                    reset_key: None,
                });
            }
        }
        for (target, count) in &probe.outbox {
            incidents.push(Incident {
                fingerprint: format!("outbox:{name}->{target}"),
                detail: format!("{count} message(s) on {name} waiting for unreachable {target}"),
                min_ticks: 3,
                reset_key: None,
            });
        }
        // A job rig may well run without agents; what must not pass silently
        // is mail there that only an agent could take.
        if accepts_jobs(name) && probe.unclaimable_mail > 0 {
            let staffed: Vec<&str> = online
                .iter()
                .filter(|(_, probe)| !probe.agents.is_empty())
                .map(|(name, _)| name.as_str())
                .collect();
            incidents.push(Incident {
                fingerprint: format!("agentless:{name}"),
                detail: format!(
                    "rig {name} has no live agent and {count} `*@{name}` message(s) nobody there \
                     will read. Do not mail {name}, that parks too: ask one agent on {staffed} to \
                     run `agent-mail recv --as agentless-triage` on {name} and re-send what still \
                     matters to a live agent",
                    count = probe.unclaimable_mail,
                    staffed = match staffed.is_empty() {
                        true => "another rig".to_string(),
                        false => staffed.join(" or "),
                    },
                ),
                min_ticks: 3,
                reset_key: None,
            });
        }
        for agent in &probe.agents {
            let Some(idle) = agent.idle_minutes else {
                continue;
            };
            let asks_owner = agent.last_paragraph.as_deref().is_some_and(waits_on_owner);
            // sprint!471 (the freshness floor): a commit in the agent's cwd
            // younger than the idle window reads ACTIVE whatever the status
            // stamp says — refuse the nudge, never act on a stale read.
            let commit_fresh = agent
                .last_commit_age_secs
                .is_some_and(|age| age < COMMIT_FRESH_SECS);
            let stalled = agent.status == "idle"
                && idle * 60_000.0 >= interval_ms as f64
                && !asks_owner
                && !commit_fresh
                && !agent.wake_scheduled
                && !agent.auto_prompt;
            if stalled {
                // Issue 161: a dead session's last-said asserts a state the
                // plan may have moved past (the plan-662 loop: four nags from
                // one stale verdict). When the paragraph names a plan or
                // issue file, its current Status rides along, so the
                // orchestrator sees closure without a repo walk.
                let status = agent
                    .last_paragraph
                    .as_deref()
                    .and_then(|paragraph| plan_status_note(paragraph, &repo_roots()));
                incidents.push(Incident {
                    fingerprint: format!("stalled:{name}:{}", agent.name),
                    detail: format!(
                        "agent {}@{name} idle {idle:.0} min in {}, nothing scheduled; last said: {}{}",
                        agent.name,
                        agent.cwd,
                        agent.last_paragraph.as_deref().unwrap_or("(nothing)"),
                        status.as_deref().unwrap_or(""),
                    ),
                    min_ticks: 1,
                reset_key: None,
                });
            }
        }
    }

    // The same heavy command on two rigs is duplicated work.
    let mut commands: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (name, probe) in &online {
        for contender in queue_worthy_contenders(probe) {
            if contender.name == "rustc" {
                continue;
            }
            if let Some(command) = contender.command.as_deref().map(normalize_command) {
                let rigs_running = commands.entry(command).or_default();
                if !rigs_running.contains(name) {
                    rigs_running.push((*name).clone());
                }
            }
        }
    }
    for (command, running) in commands {
        if running.len() > 1 {
            incidents.push(Incident {
                fingerprint: format!("duplicate:{command}"),
                detail: format!("same command on {}: `{command}`", running.join(" and ")),
                min_ticks: 1,
                reset_key: None,
            });
        }
    }

    // Issue 085 (plan 048's Idle rule, finally built): a QUIET, EMPTY rig
    // while another rig queues a fitting Shared job whose wait ahead exceeds
    // the threshold. Per (quiet, job) fingerprint — the cooldown is per
    // pair+job. Movable jobs all fire (each may be re-homed); pinned jobs
    // fire once per (quiet, busy) pair — the earliest one — because their
    // only remedy is a human, and ten mails saying the same thing is noise.
    // m3 is excluded by `accepts_jobs` (its rigs.json entry takes no jobs).
    for (quiet_name, quiet_probe) in &online {
        let Some(quiet_rig) = rigs.rigs.get(*quiet_name) else {
            continue;
        };
        if !quiet_rig.accepts_jobs || !is_idle_but_housekeeping(quiet_probe) {
            continue;
        }
        for (busy_name, busy_probe) in &online {
            if *busy_name == *quiet_name {
                continue;
            }
            let mut fitting: Vec<&crate::jobs::JobLine> = busy_probe
                .queued
                .iter()
                .filter(|line| line.lane.as_deref() == Some("Shared"))
                .filter(|line| {
                    // Fit = what a move would re-check: caps ⊆ quiet rig,
                    // cores fit what the idle box can offer right now.
                    let Some(cores) = line.needs_cores else {
                        return false; // an old probe: no fit can be asserted
                    };
                    let free = quiet_probe.cores as f64 - quiet_probe.load1.unwrap_or(0.0);
                    // No declared caps says nothing about the platform: such a
                    // job only fits a rig of the busy rig's OS (issue 109 — a
                    // windows/cuda 4090 "fit" macos shell jobs).
                    let caps_fit = match line.needs_caps.is_empty() {
                        true => quiet_probe.os == busy_probe.os,
                        false => line
                            .needs_caps
                            .iter()
                            .all(|cap| quiet_rig.caps.iter().any(|own| own == cap)),
                    };
                    caps_fit && free >= cores
                })
                .collect();
            fitting.sort_by_key(|line| line.position.unwrap_or(usize::MAX));
            let wait_ahead = |line: &crate::jobs::JobLine| -> u64 {
                // What is ahead of it on the busy rig: the running jobs'
                // estimates (their remaining time is unknown — the full
                // estimate is the upper bound) plus the queued ones before
                // it. Un-estimated jobs count as the 1-hour placeholder the
                // tiered-queue decree gives them.
                let est = |secs: Option<u64>| secs.unwrap_or(3600);
                let running: u64 = busy_probe.running.iter().map(|r| est(r.est_secs)).sum();
                let ahead: u64 = busy_probe
                    .queued
                    .iter()
                    .filter(|other| {
                        other.position.unwrap_or(usize::MAX) < line.position.unwrap_or(usize::MAX)
                    })
                    .map(|other| est(other.est_secs))
                    .sum();
                running + ahead
            };
            let mut pinned_said = false;
            for line in fitting {
                if wait_ahead(line) <= IDLE_RIG_WAIT_SECS {
                    continue;
                }
                if !line.movable {
                    if pinned_said {
                        continue;
                    }
                    pinned_said = true;
                }
                incidents.push(Incident {
                    fingerprint: format!("idle-rig:{quiet_name}:{}", line.id),
                    detail: format!(
                        "idle rig {quiet_name} (quiet, empty) while {busy_name} queues {} \"{}\"{} \
                         (est {}, ~{} ahead); notify {}: fix: `agent-mail rig move {busy_name} {} \
                         {quiet_name}` ({})",
                        line.id,
                        line.title.as_deref().unwrap_or("?"),
                        crate::tenant::column(line.tenant.as_deref()),
                        line.est_secs
                            .map_or_else(|| "?".into(), |s| format!("{}s", s)),
                        crate::jobs::format_secs(wait_ahead(line)),
                        line.notify.as_deref().unwrap_or("(no address)"),
                        line.id,
                        match line.movable {
                            true => "movable — the watchdog will re-home it",
                            false => "pinned — a human moves it or resubmits",
                        }
                    ),
                    min_ticks: 2,
                    reset_key: None,
                });
            }
        }
    }

    // Drift: one repo + branch at different commits on different rigs. One
    // aggregate incident: agents push all day, so per-repo incidents would
    // flood the orchestrator with noise it cannot fix by mail.
    let mut heads: BTreeMap<(String, String), BTreeMap<String, String>> = BTreeMap::new();
    for (name, probe) in &online {
        for repo in &probe.repos {
            heads
                .entry((repo.name.clone(), repo.branch.clone()))
                .or_default()
                .insert((*name).clone(), repo.head.clone());
        }
    }
    let drifted: Vec<String> = heads
        .into_iter()
        .filter(|(_, by_rig)| {
            let mut distinct: Vec<&String> = by_rig.values().collect();
            distinct.sort();
            distinct.dedup();
            distinct.len() > 1
        })
        .map(|((repo, branch), by_rig)| {
            format!(
                "{repo}@{branch} ({})",
                by_rig
                    .iter()
                    .map(|(rig, head)| format!("{rig} {}", short(head)))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })
        .collect();
    if !drifted.is_empty() {
        incidents.push(Incident {
            fingerprint: "drift".into(),
            detail: format!(
                "{} repo checkout(s) differ across rigs (pull/push needed): {}",
                drifted.len(),
                drifted.join("; ")
            ),
            min_ticks: DRIFT_TICKS,
            reset_key: None,
        });
    }

    for event in events {
        let summary = event
            .previous
            .as_ref()
            .map(|previous| {
                format!(
                    "; previous thread ({}) ended with: {}",
                    previous.session, previous.paragraph
                )
            })
            .unwrap_or_default();
        incidents.push(Incident {
            fingerprint: format!(
                "handoff:{}:{}:{}",
                event.rig,
                event.session,
                mailroom_now_ms()
            ),
            detail: format!(
                "new thread {} on {} in {}{summary}",
                event.session, event.rig, event.cwd
            ),
            min_ticks: 1,
            reset_key: None,
        });
    }
    incidents
}

/// Whether a rig is idle for the issue-085 rule: nothing queued, nothing
/// running but the watchdog's own `rig sync` housekeeping, and no reason to be
/// not-quiet other than that housekeeping job. Issue 148: a sync that kept
/// timing out on bmo (dead tailscaled) held a 1-core slot ~15 of every ~18
/// minutes, which blinded this rule while bmo sat at load 1/30.
fn is_idle_but_housekeeping(probe: &crate::rig::RigProbe) -> bool {
    let housekeeping =
        |job: &crate::jobs::JobLine| job.title.as_deref() == Some(crate::sync::SYNC_JOB_TITLE);
    if !probe.queued.is_empty() {
        return false;
    }
    if probe.running.is_empty() {
        return probe.quiet;
    }
    if !probe.running.iter().all(housekeeping) {
        return false;
    }
    // Quiet but for the housekeeping seat itself: the only not-quiet reason is
    // the managed-job count it adds (a contender, battery or blind still blocks).
    let managed = format!("{} managed job(s) running", probe.running.len());
    probe.not_quiet_because == [managed]
}

/// The `(quiet_rig, job_id)` halves of an `idle-rig:<quiet>:<job>`
/// fingerprint (issue 085). `None` for every other incident shape.
fn idle_rig_parts(fingerprint: &str) -> Option<(String, String)> {
    fingerprint
        .strip_prefix("idle-rig:")
        .and_then(|rest| rest.split_once(':'))
        .map(|(quiet, job)| (quiet.to_string(), job.to_string()))
}

/// The quiet rig named by an `idle-rig:` fingerprint (its second half is the
/// job id — the move target).
fn quiet_of(fingerprint: &str) -> &str {
    fingerprint
        .strip_prefix("idle-rig:")
        .and_then(|rest| rest.split_once(':'))
        .map_or("", |(quiet, _)| quiet)
}

/// The rig whose LOCAL queue holds `job_id`, when the job there is
/// `--movable` (issue 085). `move-local` must run on that rig: the
/// fingerprint names only the quiet target, so the owner is read off the
/// probes (issue 109 — the quiet rig was passed instead and every auto-move
/// answered "no such job"). Pinned jobs return `None`; they get the mail.
fn movable_job_owner<'a>(
    results: &'a [(String, Result<RigProbe>, Duration)],
    job_id: &str,
) -> Option<&'a str> {
    results.iter().find_map(|(name, outcome, _)| {
        let probe = outcome.as_ref().ok()?;
        let line = probe.queued.iter().find(|line| line.id == job_id)?;
        line.movable.then_some(name.as_str())
    })
}

/// Issue 085 auto-move for one firing incident: `None` when it is not an
/// idle-rig incident over a movable queued job; otherwise the outcome of
/// `run_on_rig(owner, job, move→quiet)`, issued on the rig that OWNS the job.
fn try_auto_move(
    fingerprint: &str,
    results: &[(String, Result<RigProbe>, Duration)],
    run_on_rig: impl FnOnce(&str, &str, crate::jobs::JobAction) -> Result<String>,
) -> Option<Result<String>> {
    let (quiet, job_id) = idle_rig_parts(fingerprint)?;
    let owner = movable_job_owner(results, &job_id)?;
    Some(run_on_rig(
        owner,
        &job_id,
        agent_mail_jobs_move(&quiet, false),
    ))
}

/// The `rig move` action for an auto-move: target = the incident's quiet rig,
/// never forced (exclusive jobs are reported, never auto-moved).
fn agent_mail_jobs_move(quiet: &str, force: bool) -> crate::jobs::JobAction {
    crate::jobs::JobAction::Move {
        target: quiet.into(),
        force,
    }
}

/// Parked on the owner: a question, the parked/awaiting wording session
/// summaries use, or a stand-down declaration — the agent holds no work and
/// idles until the owner assigns more, so nudging it only spends its tokens.
/// Its own last paragraph is the marker, so new work spoken later un-parks
/// it automatically (no skip-list to go stale).
pub fn waits_on_owner(paragraph: &str) -> bool {
    let text = paragraph.trim_end();
    if text.ends_with('?') {
        return true;
    }
    let lower = text.to_lowercase();
    [
        "awaiting",
        "waiting on you",
        "waiting on the owner",
        "waits on the owner",
        "owner-gated",
        "owner gated",
        "owner decision",
        "your call",
        "your decision",
        "parked",
        "needs you",
        // auto_prompt's halt keyword: the agent ended its chain on purpose.
        "<stop>",
        // Stand-down declarations: the agent declared itself out of work
        // (incident 2026-12-03: four identical nudges re-fired at a
        // stood-down agent by successive orchestrator incarnations).
        "stood down",
        "standing down",
        "stand down",
        "stand-down",
        "idle-by-design",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

fn mailroom_now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn short(head: &str) -> &str {
    head.get(..10).unwrap_or(head)
}

/// The contenders a watch incident may nag about: everything except the
/// `editor-hot` class. An exempt-vocabulary process hot enough to cross the
/// editor threshold (the owner's interactive editor on their own rig) is
/// legitimate work no lane can pick up; only the benchmark quiet gate still
/// counts it.
fn queue_worthy_contenders(probe: &RigProbe) -> Vec<&rig::Contender> {
    probe
        .contenders
        .iter()
        .filter(|contender| contender.arm != "editor-hot")
        .collect()
}

fn summarize_contenders(contenders: Vec<&rig::Contender>) -> String {
    let mut names: Vec<String> = contenders
        .iter()
        .filter(|contender| contender.name != "rustc")
        .map(|contender| {
            contender
                .command
                .clone()
                .unwrap_or_else(|| contender.name.clone())
        })
        .collect();
    names.dedup();
    match names.is_empty() {
        true => format!("{} compiler worker(s)", contenders.len()),
        false => names.join("; "),
    }
}

/// The fleet's repo roots (`~/git`, `E:/git` on Windows) — where the queue
/// convention puts every tracked repo.
pub fn repo_roots() -> Vec<PathBuf> {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
    home.map(|home| PathBuf::from(home).join("git"))
        .into_iter()
        .chain([PathBuf::from("E:/git")])
        .filter(|root| root.is_dir())
        .collect()
}

/// When a quoted last-said names a plan or issue file, its current Status
/// rides along on the digest row (issue 161): a dead session asserts the
/// state as it left it, and the orchestrator nagged a CLOSED plan's holder
/// four times because nothing on the row said otherwise. Recognized shapes:
/// a path fragment under `.plans/` or `.issues/` (resolved under every repo
/// root), or `plan[- ]NN` (matched against `<NN>_*` / `NNN_*` basenames).
/// A handful of candidate files at the 10-minute tick cadence is free; the
/// annotation is appended to the row verbatim when a Status line is found.
#[allow(clippy::disallowed_methods)]
fn plan_status_note(paragraph: &str, roots: &[PathBuf]) -> Option<String> {
    let lower = paragraph.to_lowercase();
    let mut candidates: Vec<String> = Vec::new();
    // Any whitespace-delimited token ending in `.md`: `.plans/061_bench.md`,
    // `issues/161_watchdog...`, or a bare `663_nag.md` beside its repo name.
    // Candidates match by basename-substring, so the `.plans/` prefix rides
    // along harmlessly.
    for token in paragraph
        .split(|char: char| char.is_whitespace() || char == ')' || char == '"' || char == '\'')
    {
        let token = token.trim_matches(|char: char| {
            !char.is_alphanumeric() && char != '/' && char != '_' && char != '-' && char != '.'
        });
        if token.ends_with(".md") && token.contains(|char: char| char.is_ascii_digit()) {
            candidates.push(token.to_lowercase());
        }
    }
    // Numbered mentions: `plan 662`, `plan-662`, `issue 161`.
    let mut numbers: Vec<String> = Vec::new();
    let mut index = 0;
    while let Some(hit) = lower[index..]
        .find("plan ")
        .or_else(|| lower[index..].find("plan-"))
        .or_else(|| lower[index..].find("issue "))
        .or_else(|| lower[index..].find("issue-"))
    {
        let start = index + hit;
        let rest = &lower[start..];
        let digits: String = rest
            .chars()
            .skip_while(|char| !char.is_ascii_digit())
            .take_while(|char| char.is_ascii_digit())
            .collect();
        if digits.len() >= 2 && !numbers.contains(&digits) {
            numbers.push(digits);
        }
        index = start + 5;
    }
    let note_of = |path: &Path| {
        fs::read_to_string(path).ok().and_then(|text| {
            text.lines().take(12).find_map(|line| {
                // `**Status:** CLOSED` and `Status: OPEN` read the same after
                // the markdown bold markers go.
                let mut cleaned = line.trim().replace('*', "");
                if !cleaned.to_lowercase().starts_with("status") {
                    return None;
                }
                // `String::truncate` panics on a non-char-boundary: floor the
                // byte cap to the nearest boundary (Status lines carry CJK/emoji).
                if cleaned.len() > 140 {
                    let mut end = 140;
                    while !cleaned.is_char_boundary(end) {
                        end -= 1;
                    }
                    cleaned.truncate(end);
                }
                Some(cleaned.trim().to_string())
            })
        })
    };
    let mut notes: Vec<String> = Vec::new();
    for root in roots {
        for repo in fs::read_dir(root).into_iter().flatten() {
            let Ok(repo) = repo else { continue };
            let repo_name = repo
                .path()
                .file_name()
                .and_then(|n| n.to_str())
                .map(str::to_string);
            for dir in [".plans", ".issues"] {
                let Ok(entries) = fs::read_dir(repo.path().join(dir)) else {
                    continue;
                };
                for entry in entries.flatten() {
                    let path = entry.path();
                    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                        continue;
                    };
                    let name_lower = name.to_lowercase();
                    let path_hit = candidates
                        .iter()
                        .any(|candidate| name_lower.contains(candidate.as_str()));
                    let number_hit = numbers.iter().any(|number| {
                        name_lower.starts_with(number.as_str())
                            || name_lower.starts_with(format!("0{number}").as_str())
                    });
                    if (path_hit || number_hit) && name.ends_with(".md") {
                        if let Some(status) = note_of(&path) {
                            // Plan numbers are per-repo: `plan 662` is
                            // ambiguous across roots, so every match speaks
                            // and names its repo (issue 161: the wrong
                            // repo's CLOSED/EXECUTED is worse than none).
                            let note = match &repo_name {
                                Some(repo_name) => {
                                    format!("\n  [{repo_name} {name} now: {status}]")
                                }
                                None => format!("\n  [{name} now: {status}]"),
                            };
                            if !notes.contains(&note) {
                                notes.push(note);
                            }
                        }
                    }
                }
            }
        }
    }
    match notes.is_empty() {
        true => None,
        false => Some(notes.join("")),
    }
}

/// Unclaimed open work: the first `- [ ]` of each `.plans`/`.issues` file in
/// the tracked repos whose status is not done and that carries no live
/// `**Claimed:**` lease, newest file first.
pub fn backlog(roots: &[PathBuf], now: chrono::DateTime<chrono::Utc>) -> Vec<String> {
    let exclude = BTreeSet::new();
    crate::boss::scan_open_work(roots, now, &exclude)
        .into_iter()
        .take(BACKLOG_ITEMS)
        .map(|work| {
            truncate(
                &format!("{}/{}/{}: {}", work.repo, work.folder, work.file, work.item),
                BACKLOG_ITEM_CHARS,
            )
        })
        .collect()
}

/// Renewal labels can contain commas and clock times. Locate the dated
/// body independently of the label, then order by epoch, never file order.
fn claim_expiry(line: &str) -> Option<(u64, chrono::DateTime<chrono::FixedOffset>)> {
    static RENEWAL: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"^Claim renewal\b.*?[^\s,()`*:]+\s*,\s*([0-9]{9,10})\s*,\s*(?i:expires)\s+(\S+)",
        )
        .expect("claim renewal regex")
    });
    let line = line.trim_start().trim_start_matches('*');
    let (epoch, token) = if let Some(rest) = line.strip_prefix("Claimed:") {
        let mut fields = rest.splitn(3, ',');
        fields.next()?;
        let epoch = fields.next()?.trim();
        let expiry = fields.next()?.trim_start().strip_prefix("expires ")?;
        (epoch, expiry.split_whitespace().next()?)
    } else if line.starts_with("Claim renewal") {
        let row = RENEWAL.captures(line)?;
        (row.get(1)?.as_str(), row.get(2)?.as_str())
    } else {
        return None;
    };
    let expires = crate::branch_upkeep::parse_expires(token.trim_end_matches([',', '.']))?;
    Some((epoch.parse().ok()?, expires))
}

/// The first open task of a plan/issue that is still open and unclaimed.
pub fn open_item(text: &str, now: chrono::DateTime<chrono::Utc>) -> Option<String> {
    let status = text
        .lines()
        .take(8)
        // Issue 123: the fleet writes `**Status:** ...`; markdown markers
        // before the key hid every bolded status, so DONE/CLOSED/LANDED
        // files counted as open boss work.
        // Issue 136: the take(4) window still missed most plans — the
        // `# Plan NNN` title, a blank line, then `**Date:**`/`**Research:**`/
        // `**Source paper:**` fill the first 4–6 lines, so the status line on
        // line 7–9 read as absent and every BLOCKED/TRIGGER-GATED plan
        // counted as claimable (28 of riir-train's 122 counted files; one
        // literally carried `Status: BLOCKED` on line 7). take(8) covers the
        // fleet's standard header stack; scan cost is the same line walk.
        .find(|line| {
            line.trim_start_matches(|c: char| c.is_whitespace() || matches!(c, '*' | '_' | '>'))
                .to_ascii_lowercase()
                .starts_with("status")
        })
        .unwrap_or("")
        .to_ascii_uppercase();
    // Content tokens only (empty runs from markdown markers dropped), so a
    // bolded "**Status:** DONE" is read the same as a plain one.
    let tokens: Vec<&str> = status
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|token| !token.is_empty())
        .collect();
    let finished = [
        "DONE",
        "CLOSED",
        "COMPLETE",
        "SUPERSEDED",
        "OBSOLETE",
        "WONTFIX",
    ];
    // Issue 123: an explicit OPEN lead wins over a finished word later in
    // the line ("Status: OPEN — T1 CLOSED, T2 next" is open work).
    let opens = tokens.get(1) == Some(&"OPEN");
    if !opens && tokens.iter().take(4).any(|token| finished.contains(token)) {
        return None;
    }
    // Issue 128: a BLOCKED/GATED/DORMANT lead is a hard external wait — a
    // 4090 window, an owner GO, a wired consumer — no lane can pull it by
    // working the repo, so it is not boss work either (84 riir-train files
    // alone re-fired housekeeping for it). OPEN still wins over these later
    // in the line, same as the finished words above.
    const HARD_WAIT: [&str; 3] = ["BLOCKED", "GATED", "DORMANT"];
    if !opens && tokens.iter().take(4).any(|token| HARD_WAIT.contains(token)) {
        return None;
    }
    // LANDED is position-gated (issue 064): the fleet convention writes it as
    // the token right after `Status` ("Status: LANDED (...)"), so a prose
    // mention in an open file ("Status: OPEN — R1 landed: ...") can never
    // finish it.
    if tokens.get(1) == Some(&"LANDED") {
        return None;
    }
    // Issue 123: a record whose status OPENS with a parked class is waiting
    // on a trigger no lane can pull (a consumer, a sibling's landing, a
    // re-raise condition) — re-firing it burned a turn per boss tick for a
    // re-adjudication that wrote "DEFER stands" again. Position-gated like
    // LANDED, so "Status: OPEN — deferred design lane" stays actionable.
    // (i730's "TRIGGER-GATED" tokenizes as TRIGGER + GATED — the compound
    // form carries no lead token of its own, the HARD_WAIT leg above reads it.)
    const PARKED: [&str; 3] = ["PARKED", "INTEL", "DEFERRED"];
    if tokens.get(1).is_some_and(|token| PARKED.contains(token)) {
        return None;
    }
    // Preserve the hour of renewal grace. For a conflicting epoch tie
    // the later expiry protects both holders until the conflict is resolved.
    if text
        .lines()
        .filter_map(claim_expiry)
        .max()
        .is_some_and(|(_, expires)| expires > now - chrono::Duration::hours(1))
    {
        return None;
    }
    if let Some(task) = text
        .lines()
        .map(str::trim_start)
        .find_map(|line| line.strip_prefix("- [ ]"))
        .map(|task| task.trim().to_string())
        .filter(|task| !task.is_empty())
    {
        return Some(task);
    }
    // Issue 064: a file whose status is open but whose tasks carry no
    // `- [ ]` checkbox is NOT finished — the old fall-through read it as
    // done and the boss never fired for it. Surface the status line itself
    // as the item so the queue sees it (prose-only issues are work too).
    // Issue 136: same take(8) window as the status read above.
    text.lines()
        .take(8)
        .map(|line| line.trim())
        .find(|line| {
            let lower = line.to_ascii_lowercase();
            lower.starts_with("status")
                && !lower.contains("done")
                && !lower.contains("closed")
                && !lower.contains("landed")
                && !lower.contains("resolved")
                && !lower.contains("parked")
        })
        .map(|line| line.trim_end_matches(['-', '—', ':', ' ']).to_string())
        .filter(|line| !line.is_empty())
}

fn truncate(text: &str, max_chars: usize) -> String {
    match text.char_indices().nth(max_chars) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_string(),
    }
}

/// Makes the same command on two machines compare equal: home directories
/// and the toolchain path prefix are dropped.
pub fn normalize_command(command: &str) -> String {
    let mut words: Vec<String> = command.split_whitespace().map(str::to_string).collect();
    if let Some(first) = words.first_mut() {
        let binary = first.rsplit(['/', '\\']).next().unwrap_or(first);
        *first = binary.trim_end_matches(".exe").to_string();
    }
    words
        .into_iter()
        .map(|word| strip_home(&word))
        .collect::<Vec<_>>()
        .join(" ")
}

fn strip_home(word: &str) -> String {
    for prefix in ["/Users/", "/home/", "C:\\Users\\", "C:/Users/"] {
        if let Some(rest) = word.strip_prefix(prefix) {
            let after_user = rest.split_once(['/', '\\']).map_or("", |(_, rest)| rest);
            return format!("~/{}", after_user.replace('\\', "/"));
        }
    }
    word.to_string()
}

/// The only text the LLM orchestrator sees: the incidents plus a one-line
/// state of each rig involved.
pub fn digest(
    incidents: &[Incident],
    results: &[(String, Result<RigProbe>, Duration)],
    self_rig: &str,
) -> String {
    let mut text = format!(
        "You are the rig orchestrator on {self_rig}. Resolve these incidents by mailing the agents \
         involved: one Bash call per mail, exactly `agent-mail send <agent>@<rig> --from \
         orchestrator \"<one-line message>\"`, no `&&` chains or heredocs - the `--from` matters: \
         you are a one-shot session whose inbox dies with this run, so replies must land in the \
         durable orchestrator sink, and you must never wait for a reply; one mail per incident. \
         Advisory only: they decide; never kill processes or edit repos; never start or move jobs \
         onto m3 (agents already running there may still be nudged about their own work); skip \
         agents waiting on the owner. Before mailing anyone about a plan or issue, check that \
         file's Status line - DONE/CLOSED/EXECUTED/LANDED means finished, do not mail the \
         holder. Then end your turn.\n\n## Incidents\n"
    );
    for incident in incidents {
        text.push_str(&format!("- {}\n", incident.detail));
    }
    text.push_str("\n## Rigs\n");
    for (name, outcome, _) in results {
        let line = match outcome {
            Ok(probe) => {
                let queue_worthy = queue_worthy_contenders(probe);
                format!(
                    "{name}: {} · {} agent(s) · {}",
                    crate::rig::rig_facts(probe, true),
                    probe.agents.len(),
                    match queue_worthy.is_empty() {
                        true => "no heavy work".to_string(),
                        false => summarize_contenders(queue_worthy),
                    }
                )
            }
            Err(_) => format!("{name}: offline"),
        };
        text.push_str(&format!("- {line}\n"));
    }
    match text.char_indices().nth(DIGEST_MAX_CHARS) {
        Some((end, _)) => format!("{}\n…(truncated)", &text[..end]),
        None => text,
    }
}

// agent-mail is a runtime-free std binary; the smol-preferring lint targets async gpui code.
#[allow(clippy::disallowed_methods)]
fn deliver_digest(
    mailroom: &Mailroom,
    config: &WatchConfig,
    self_rig: &str,
    digest: String,
) -> Result<()> {
    match config.orchestrator_command.as_deref() {
        Some([program, args @ ..]) => {
            use std::io::Write as _;
            let log = fs::File::create(mailroom.watch_dir().join("orchestrator.log"))?;
            let mut child = crate::command(program)
                .args(args)
                .current_dir(mailroom.watch_dir())
                // The orchestrator is itself a Claude session: this tells its
                // agent-mail hooks to stand down, so it never triggers the
                // watchdog that started it.
                .env(ORCHESTRATOR_ENV, "1")
                .envs(&config.orchestrator_env)
                .stdin(std::process::Stdio::piped())
                .stdout(log.try_clone()?)
                .stderr(log)
                .spawn()
                .with_context(|| format!("starting orchestrator {program}"))?;
            if let Some(mut stdin) = child.stdin.take() {
                stdin.write_all(digest.as_bytes())?;
            }
            // Not awaited: the orchestrator runs its turn while launchd moves on.
            Ok(())
        }
        _ => {
            let to = Address::parse(&format!("{ORCHESTRATOR_INBOX}@{self_rig}"))?;
            let envelope = mailroom.compose(&to, "watchdog", digest, None)?;
            mailroom.send(&envelope).map(|_| ())
        }
    }
}

/// A thread-end marker is hard evidence, but one bounded housekeeping run
/// outlasts the ordinary cooldown: the boss re-fires at most hourly, and a
/// regrown queue (new items landed) at most every 20 minutes.
const BOSS_COOLDOWN_MS: i64 = 60 * 60 * 1000;
const BOSS_REGROW_COOLDOWN_MS: i64 = 20 * 60 * 1000;

/// Issue 124: a `*@rig` re-fire starts a new agent turn, so it is skipped
/// while this box's Zed reports its continuation census at the cap — in
/// every provider lane (issue 143: `*@rig` routes to whichever lane has
/// room, so one full lane no longer walls the others). Skipped,
/// not cancelled: the incident stays tracked and fires again on a later round
/// once the census drops. Starved-queue notices go to their submitters and
/// stay ungated. No fresh snapshot (no Zed running here) admits everything.
fn defer_refires_over_cap(mailroom: &Mailroom, wakes: Vec<Incident>) -> Vec<Incident> {
    let Some(census) =
        crate::census::read_fresh_snapshot(mailroom.home(), chrono::Utc::now().timestamp())
    else {
        return wakes;
    };
    if !census.all_lanes_at_cap() {
        return wakes;
    }
    let (starved, refires): (Vec<Incident>, Vec<Incident>) = wakes
        .into_iter()
        .partition(|incident| incident.fingerprint.starts_with("boss:starved:"));
    for incident in &refires {
        eprintln!(
            "[watch] {}: deferred — continuation census at cap ({})",
            incident.fingerprint,
            census.provenance_line()
        );
        if let Err(error) = crate::census::journal(
            mailroom.home(),
            "boss-refire",
            "deferred",
            &census.provenance_line(),
            &incident.fingerprint,
            &census.breakdown(),
        ) {
            eprintln!("[watch] census journal write failed: {error:#}");
        }
    }
    starved
}

/// Boss incidents skip the LLM orchestrator: their fix is deterministic —
/// wake the first free agent on a quiet, staffed rig with the bounded housekeeping
/// contract (plan 056). Stale-mail incidents always target this rig (the mail
/// is local); queue and false-stop incidents take the quietest usable rig.
/// Grouped per target: one combined mail per rig per tick, so the resolved
/// free agent runs a single bounded pass. Returns the rigs actually woken
/// (the state file's action feed records them; a rig with no deliverable mail
/// is left out, so the feed never claims a wake that did not go out).
fn deliver_boss(
    mailroom: &Mailroom,
    rigs: &crate::Rigs,
    results: &[(String, Result<RigProbe>, Duration)],
    incidents: &[Incident],
) -> Vec<String> {
    let quiet_target = crate::boss::wake_target(
        results.iter().filter_map(|(name, outcome, _)| {
            outcome.as_ref().ok().map(|probe| (name.as_str(), probe))
        }),
        rigs,
    );
    // One mail per target rig per tick: `*@rig` resolves to one free agent,
    // so several boss incidents must land in a single bounded run, not one
    // wake per repo.
    let mut per_target: BTreeMap<String, Vec<&Incident>> = BTreeMap::new();
    let mut woken = Vec::new();
    for incident in incidents {
        if let Some(rig) = incident.fingerprint.strip_prefix("boss:starved:") {
            woken.extend(deliver_starved(mailroom, results, rig, incident));
            continue;
        }
        let target = if incident.fingerprint.starts_with("boss:unread-mail") {
            Some(rigs.self_rig.clone())
        } else {
            quiet_target.clone()
        };
        if let Some(target) = target {
            per_target.entry(target).or_default().push(incident);
        }
    }
    for (target, incidents) in per_target {
        let details = incidents
            .iter()
            .map(|incident| format!("- {}", incident.detail))
            .collect::<Vec<_>>()
            .join("\n");
        let body =
            crate::boss::housekeeping_prompt(&details, &target, crate::boss::BOSS_BUDGET_UNITS);
        // Sent from the excluded `orchestrator` sink, not `boss`: the wake
        // renders with a reply instruction, and a lane answering its waker
        // would refill the very inbox the boss drains. Replies die in the
        // no-reader orchestrator inbox; the contract's summary is the report.
        let sent = Address::parse(&format!("*@{target}"))
            .and_then(|to| mailroom.compose(&to, "orchestrator", body, None))
            .and_then(|envelope| mailroom.send(&envelope))
            .is_ok();
        if sent {
            woken.push(target);
        }
    }
    woken
}

/// Issue 109: a starved queue is mailed to the submitters of its starved
/// jobs (each `notify` address once), never to `*@<rig>` — an agent on the
/// starved rig can neither move foreign contenders nor decide for the
/// submitter. Returns the addresses actually mailed.
fn deliver_starved(
    mailroom: &Mailroom,
    results: &[(String, Result<RigProbe>, Duration)],
    rig: &str,
    incident: &Incident,
) -> Vec<String> {
    let Some(probe) = results
        .iter()
        .find(|(name, _, _)| name == rig)
        .and_then(|(_, outcome, _)| outcome.as_ref().ok())
    else {
        return Vec::new();
    };
    let addresses: BTreeSet<&str> = crate::boss::starved_jobs(probe)
        .into_iter()
        .filter_map(|job| job.notify.as_deref())
        .collect();
    if addresses.is_empty() {
        eprintln!(
            "[watch] {}: no starved job carries a notify address",
            incident.fingerprint
        );
    }
    let body = format!(
        "Boss notice (starved queue, {}): {}",
        incident.fingerprint, incident.detail
    );
    addresses
        .into_iter()
        .filter(|address| {
            let sent = Address::parse(address)
                .and_then(|to| mailroom.compose(&to, "orchestrator", body.clone(), None))
                .and_then(|envelope| mailroom.send(&envelope));
            match sent {
                Ok(_) => true,
                Err(error) => {
                    eprintln!("[watch] starved notice to {address} failed: {error:#}");
                    false
                }
            }
        })
        .map(str::to_string)
        .collect()
}

/// macOS: install the launchd job that runs the tick every 60 s and whenever
/// a handoff event lands. Absolute paths throughout: launchd runs with a bare
/// environment (a `cargo: command not found` swap failure taught this).
/// `AbandonProcessGroup`: the tick exits right after starting the
/// orchestrator, and launchd would otherwise kill it with the job.
/// `Background` beside the default `Aqua`: a headless rig rebooted with nobody
/// logged in has no `gui/` domain, and an Aqua-only agent cannot load there.
pub fn install_launchd(mailroom: &Mailroom) -> Result<PathBuf> {
    if let Err(error) = crate::jobs::require_standalone() {
        anyhow::bail!(
            "{error}; the launchd plist must run the standalone agent-mail, not the embedding host"
        );
    }
    let binary = std::env::current_exe()?;
    let home = std::env::var("HOME").context("HOME unset")?;
    let inbox = mailroom.home().join("inbox").join(WATCH_INBOX).join("new");
    fs::create_dir_all(&inbox)?;
    fs::create_dir_all(mailroom.watch_dir())?;
    let log = mailroom.watch_dir().join("launchd.log");
    let plist = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{LAUNCHD_LABEL}</string>
  <key>ProgramArguments</key>
  <array><string>{}</string><string>rig</string><string>watch</string><string>--once</string></array>
  <key>StartInterval</key><integer>60</integer>
  <key>WatchPaths</key><array><string>{}</string></array>
  <key>ThrottleInterval</key><integer>10</integer>
  <key>AbandonProcessGroup</key><true/>
  <key>LimitLoadToSessionType</key>
  <array><string>Aqua</string><string>Background</string></array>
  <key>EnvironmentVariables</key>
  <dict>
    <key>HOME</key><string>{home}</string>
    <key>PATH</key><string>{home}/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin</string>
  </dict>
  <key>StandardOutPath</key><string>{}</string>
  <key>StandardErrorPath</key><string>{}</string>
</dict>
</plist>
"#,
        binary.display(),
        inbox.display(),
        log.display(),
        log.display()
    );
    let path = PathBuf::from(&home)
        .join("Library/LaunchAgents")
        .join(format!("{LAUNCHD_LABEL}.plist"));
    fs::create_dir_all(path.parent().context("plist dir")?)?;
    fs::write(&path, plist)?;
    Ok(path)
}

/// Loads this rig's stopped watchdog when nobody is logged in at the screen.
/// launchd loads LaunchAgents at GUI login only, so a headless rig that
/// reboots stays dark until something bootstraps the plist; a peer's probe is
/// the one agent-mail process still sure to run here. A rig with a GUI session
/// is left alone: there an unloaded watchdog was unloaded by hand.
pub fn revive_headless_watchdog() {
    if !cfg!(target_os = "macos") || crate::jobs::require_standalone().is_err() {
        return;
    }
    let Some(plist) = std::env::var_os("HOME")
        .map(|home| {
            PathBuf::from(home)
                .join("Library/LaunchAgents")
                .join(format!("{LAUNCHD_LABEL}.plist"))
        })
        .filter(|plist| plist.exists())
    else {
        return;
    };
    let launchctl = |args: &[&str]| crate::executor_driver::launchctl(args).unwrap_or(false);
    let Ok(domain) = crate::executor_driver::session_domain() else {
        return;
    };
    if domain.starts_with("gui/") || launchctl(&["print", &format!("{domain}/{LAUNCHD_LABEL}")]) {
        return;
    }
    match launchctl(&["bootstrap", &domain, &plist.to_string_lossy()]) {
        true => eprintln!("[watch] headless rig: watchdog was not loaded, bootstrapped it"),
        false => eprintln!(
            "[watch] headless rig: watchdog is not loaded and `launchctl bootstrap` refused {}",
            plist.display()
        ),
    }
}

pub const LAUNCHD_LABEL: &str = "dev.agent-mail.watch";
/// Set in the orchestrator's environment; agent-mail hooks ignore sessions carrying it.
pub const ORCHESTRATOR_ENV: &str = "AGENT_MAIL_ORCHESTRATOR";

#[cfg(test)]
mod tests;
