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
    pub(crate) fn send_handoff_event(&self, session: &str, cwd: &str, source: Option<String>) {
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
    let (mut last_tick, mut ticks, mut snapshot) = (String::new(), 0, None);
    if let Some(state) = state {
        last_tick = local_clock(state.last_tick_ms);
        ticks = state.ticks;
        snapshot = state.snapshot.clone();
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
}

impl BossBeat {
    pub fn from_status(status: &BossStatus) -> Self {
        Self {
            enabled: status.enabled,
            interval_minutes: status.interval_minutes,
            heartbeat: status.heartbeat,
            ticks: status.ticks,
            snapshot: status.snapshot.clone(),
        }
    }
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

/// What a tick did, for the log line.
#[derive(Debug, Default)]
pub struct TickReport {
    pub ran: bool,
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
        Some(lock) => lock,
        None => return Ok(TickReport::default()),
    };
    let events: Vec<HandoffEvent> = mailroom
        .claim(&watch_names)?
        .into_iter()
        .filter_map(|envelope| serde_json::from_str(&envelope.body).ok())
        .collect();
    let rigs = mailroom.rigs()?;
    let results = rig::status(mailroom, &[])?;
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
        state.snapshot = Some(WorkSnapshot {
            open_work: open_work_counts,
            stale_mail_inboxes: mail.len(),
            stale_mail_messages: mail.iter().map(|stale| stale.pending).sum(),
            thread_ends: ends.len(),
        });
    }

    let cooldown_ms = i64::try_from(config.cooldown_minutes)
        .unwrap_or(30)
        .saturating_mul(60_000);
    let mut report = TickReport {
        ran: true,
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
                if let Some((busy, job_id)) = idle_rig_parts(&incident.fingerprint)
                    && movable_queued(&results, &job_id)
                {
                    let action = agent_mail_jobs_move(quiet_of(&incident.fingerprint), false);
                    match mailroom.job_on_rig(&busy, &job_id, action) {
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
                                "[watch] auto-move of {job_id} refused — falling back to mail: {error:#}"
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

impl TickLock {
    fn acquire(path: &Path) -> Option<Self> {
        let stale = fs::metadata(path)
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age > TICK_LOCK_STALE);
        if stale {
            fs::remove_file(path).ok();
        }
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .ok()
            .map(|_| Self(path.to_path_buf()))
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
    // The boss's own death (issue 091): the designated orchestrator's
    // watchdog stopped ticking, seen from a rig that still ticks — a dead
    // loop cannot report itself. Only the designated rig counts: `boss` is on
    // by default in every rig's config, so a rig that never ran the watchdog
    // is not evidence of a death.
    if let Some(orchestrator) = rigs.orchestrator.as_deref()
        && orchestrator != rigs.self_rig
        && let Some(probe) = online
            .iter()
            .find(|(name, _)| name.as_str() == orchestrator)
            .map(|(_, probe)| *probe)
        && let Some(beat) = &probe.boss
        && beat.enabled
        && !matches!(beat.heartbeat, crate::watch::Heartbeat::Alive { .. })
    {
        incidents.push(Incident {
            fingerprint: format!("boss:heartbeat:{orchestrator}"),
            detail: format!(
                "the boss watchdog on {orchestrator} is not ticking ({beat}): its re-fires, \
                 escalations and moves have stopped — check `launchctl list | grep \
                 dev.agent-mail.watch` on that rig and re-bootstrap its plist (`rig watch \
                 --install` rewrites it)",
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
        if !accepts_jobs(name) && !probe.contenders.is_empty() {
            let commands = summarize_contenders(probe);
            incidents.push(Incident {
                fingerprint: format!("no-jobs-rig-busy:{name}"),
                detail: format!("{name} takes no jobs but runs heavy work: {commands}"),
                min_ticks: 1,
                reset_key: None,
            });
        }
        for (target, count) in &probe.outbox {
            incidents.push(Incident {
                fingerprint: format!("outbox:{name}->{target}"),
                detail: format!("{count} message(s) on {name} waiting for unreachable {target}"),
                min_ticks: 3,
                reset_key: None,
            });
        }
        for agent in &probe.agents {
            let Some(idle) = agent.idle_minutes else {
                continue;
            };
            let asks_owner = agent.last_paragraph.as_deref().is_some_and(waits_on_owner);
            let stalled = agent.status == "idle"
                && idle * 60_000.0 >= interval_ms as f64
                && !asks_owner
                && !agent.wake_scheduled
                && !agent.auto_prompt;
            if stalled {
                incidents.push(Incident {
                    fingerprint: format!("stalled:{name}:{}", agent.name),
                    detail: format!(
                        "agent {}@{name} idle {idle:.0} min in {}, nothing scheduled; last said: {}",
                        agent.name,
                        agent.cwd,
                        agent.last_paragraph.as_deref().unwrap_or("(nothing)")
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
        for contender in &probe.contenders {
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
        if !quiet_rig.accepts_jobs
            || !quiet_probe.running.is_empty()
            || !quiet_probe.queued.is_empty()
            || !quiet_probe.quiet
        {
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
                    let caps_fit = line
                        .needs_caps
                        .iter()
                        .all(|cap| quiet_rig.caps.iter().any(|own| own == cap));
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

/// Whether `job_id` sits QUEUED somewhere movable (`--movable`, issue 085):
/// only those the watchdog re-homes itself; pinned jobs get the mail.
fn movable_queued(results: &[(String, Result<RigProbe>, Duration)], job_id: &str) -> bool {
    results.iter().any(|(_, outcome, _)| {
        outcome
            .as_ref()
            .ok()
            .and_then(|probe| {
                probe
                    .queued
                    .iter()
                    .find(|line| line.id == job_id)
                    .map(|line| line.movable)
            })
            .unwrap_or(false)
    })
}

/// The `rig move` action for an auto-move: target = the incident's quiet rig,
/// never forced (exclusive jobs are reported, never auto-moved).
fn agent_mail_jobs_move(quiet: &str, force: bool) -> crate::jobs::JobAction {
    crate::jobs::JobAction::Move {
        target: quiet.into(),
        force,
    }
}

/// Parked on the owner: a question, or the parked/awaiting wording session
/// summaries use. Nudging these agents only spends their tokens.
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

fn summarize_contenders(probe: &RigProbe) -> String {
    let mut names: Vec<String> = probe
        .contenders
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
        true => format!("{} compiler worker(s)", probe.contenders.len()),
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

/// The first open task of a plan/issue that is still open and unclaimed.
pub fn open_item(text: &str, now: chrono::DateTime<chrono::Utc>) -> Option<String> {
    let status = text
        .lines()
        .take(4)
        .find(|line| line.trim_start().to_ascii_lowercase().starts_with("status"))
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
    if tokens.iter().take(4).any(|token| finished.contains(token)) {
        return None;
    }
    // LANDED is position-gated (issue 064): the fleet convention writes it as
    // the token right after `Status` ("Status: LANDED (...)"), so a prose
    // mention in an open file ("Status: OPEN — R1 landed: ...") can never
    // finish it.
    if tokens.get(1) == Some(&"LANDED") {
        return None;
    }
    let lease_closed = text.contains("**Lease closed:**");
    let live_claim = !lease_closed
        && text.lines().any(|line| {
            line.trim_start().starts_with("**Claimed:**")
                && line
                    .split("expires ")
                    .nth(1)
                    .and_then(|rest| rest.split_whitespace().next())
                    .and_then(|at| {
                        chrono::DateTime::parse_from_rfc3339(at.trim_end_matches([',', '.'])).ok()
                    })
                    // The claim grace (issue 064, verdict-approved): a lease
                    // stays live for 60 min past its expiry — matching the old
                    // occupancy freshness window — so a mid-flight renewal push
                    // or a push-first lost race never reads as
                    // claimed-but-stopped.
                    .is_some_and(|expires| expires > now - chrono::Duration::hours(1))
        });
    if live_claim {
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
    text.lines()
        .take(4)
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
         involved: one Bash call per mail, exactly `agent-mail send <agent>@<rig> \"<one-line \
         message>\"`, no `&&` chains or heredocs. Advisory only: they decide; never kill \
         processes or edit repos; never start or move jobs onto m3 (agents already running \
         there may still be nudged about their own work); skip agents waiting on the owner. \
         Then end your turn.\n\n## Incidents\n"
    );
    for incident in incidents {
        text.push_str(&format!("- {}\n", incident.detail));
    }
    text.push_str("\n## Rigs\n");
    for (name, outcome, _) in results {
        let line = match outcome {
            Ok(probe) => format!(
                "{name}: {} · {} agent(s) · {}",
                crate::rig::rig_facts(probe, true),
                probe.agents.len(),
                match probe.contenders.is_empty() {
                    true => "no heavy work".to_string(),
                    false => summarize_contenders(probe),
                }
            ),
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

/// Boss incidents skip the LLM orchestrator: their fix is deterministic —
/// wake the first free agent on a quiet rig with the bounded housekeeping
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
    let quiet_target = results
        .iter()
        .filter_map(|(name, outcome, _)| {
            outcome
                .as_ref()
                .ok()
                .map(|probe| (name, probe))
                .filter(|(name, probe)| {
                    probe.quiet && rigs.rigs.get(*name).is_none_or(|rig| rig.accepts_jobs)
                })
        })
        .map(|(name, _)| name.clone())
        .min();
    // One mail per target rig per tick: `*@rig` resolves to one free agent,
    // so several boss incidents must land in a single bounded run, not one
    // wake per repo.
    let mut per_target: BTreeMap<String, Vec<&Incident>> = BTreeMap::new();
    for incident in incidents {
        let target = if incident.fingerprint.starts_with("boss:unread-mail") {
            Some(rigs.self_rig.clone())
        } else {
            quiet_target.clone()
        };
        if let Some(target) = target {
            per_target.entry(target).or_default().push(incident);
        }
    }
    let mut woken = Vec::new();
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

/// macOS: install the launchd job that runs the tick every 60 s and whenever
/// a handoff event lands. Absolute paths throughout: launchd runs with a bare
/// environment (a `cargo: command not found` swap failure taught this).
/// `AbandonProcessGroup`: the tick exits right after starting the
/// orchestrator, and launchd would otherwise kill it with the job.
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

pub const LAUNCHD_LABEL: &str = "dev.agent-mail.watch";
/// Set in the orchestrator's environment; agent-mail hooks ignore sessions carrying it.
pub const ORCHESTRATOR_ENV: &str = "AGENT_MAIL_ORCHESTRATOR";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rig::{Agent, Contender, RepoHead};

    fn probe(rig: &str) -> RigProbe {
        RigProbe {
            rig: rig.into(),
            os: "macos".into(),
            at: String::new(),
            cores: 8,
            load1: None,
            mem_total_gb: None,
            mem_free_gb: None,
            disk_free_gb: None,
            power: None,
            cpu_speed_limit: None,
            gpus: Vec::new(),
            agents: Vec::new(),
            contenders: Vec::new(),
            blind: None,
            quiet: true,
            not_quiet_because: Vec::new(),
            outbox: Vec::new(),
            repos: Vec::new(),
            watch_last_tick: None,
            owner_mail: 0,
            running: Vec::new(),
            queued: Vec::new(),
            tenants: Vec::new(),
            via: None,
            boss: None,
        }
    }

    fn rigs() -> crate::Rigs {
        serde_json::from_str(
            r#"{"self":"amo","orchestrator":"amo","rigs":{"amo":{"ssh":[]},"bmo":{"ssh":[]},"m3":{"ssh":[],"accepts_jobs":false}}}"#,
        )
        .unwrap()
    }

    fn heavy(command: &str) -> Contender {
        Contender {
            pid: 1,
            name: "cargo".into(),
            cpu_pct: 90.0,
            rss_gb: 1.0,
            arm: "name".into(),
            command: Some(command.into()),
            cwd: None,
            vm_infra: false,
            parent: None,
            source: None,
            lstart_epoch: None,
        }
    }

    #[test]
    fn sync_is_due_only_on_free_unix_job_rigs_past_the_interval() {
        let with_running = |rig: &str, title: &str, lane: &str| {
            let mut busy = probe(rig);
            let mut line = queued_line("r", 1);
            line.title = Some(title.into());
            line.lane = Some(lane.into());
            busy.running.push(line);
            busy
        };
        let mut windows = probe("4090");
        windows.os = "windows".into();
        let rigs: crate::Rigs = serde_json::from_str(
            r#"{"self":"amo","orchestrator":"amo","rigs":{"amo":{"ssh":[]},"bmo":{"ssh":[]},
                "m3":{"ssh":[],"accepts_jobs":false},"4090":{"ssh":[]},"gated":{"ssh":[]},
                "bench":{"ssh":[]},"syncing":{"ssh":[]}}}"#,
        )
        .unwrap();
        let results: Vec<(String, Result<RigProbe>, Duration)> = vec![
            ("amo".into(), Ok(probe("amo")), Duration::ZERO),
            ("bmo".into(), Ok(probe("bmo")), Duration::ZERO),
            ("m3".into(), Ok(probe("m3")), Duration::ZERO),
            ("4090".into(), Ok(windows), Duration::ZERO),
            (
                "gated".into(),
                Ok(with_running("gated", "i1278 gate+LAND", "Shared")),
                Duration::ZERO,
            ),
            (
                "bench".into(),
                Ok(with_running("bench", "cell", "Exclusive")),
                Duration::ZERO,
            ),
            (
                "syncing".into(),
                Ok(with_running(
                    "syncing",
                    crate::sync::SYNC_JOB_TITLE,
                    "Shared",
                )),
                Duration::ZERO,
            ),
            (
                "down".into(),
                Err(anyhow::anyhow!("offline")),
                Duration::ZERO,
            ),
        ];
        let now = 100 * 60 * 1000;
        let mut last = BTreeMap::new();
        assert_eq!(
            sync_due_rigs(&results, &rigs, &last, now, false),
            vec!["amo".to_string(), "bmo".to_string()]
        );

        last.insert("amo".to_string(), now - 15 * 60 * 1000);
        last.insert("bmo".to_string(), now - 5 * 60 * 1000);
        assert!(sync_due_rigs(&results, &rigs, &last, now, false).is_empty());
        assert_eq!(
            sync_due_rigs(&results, &rigs, &last, now, true),
            vec!["amo".to_string()],
            "a drift incident shortens the interval, but never below the drift floor"
        );

        let mut runner_rigs = rigs.clone();
        if let Some(bmo) = runner_rigs.rigs.get_mut("bmo") {
            bmo.role = Some("runner".into());
        }
        assert_eq!(
            branch_check_rig(&results, &runner_rigs).as_deref(),
            Some("bmo")
        );
        assert_eq!(branch_check_rig(&results, &rigs).as_deref(), Some("amo"));

        let spec = sync_job_spec(&rigs, "bmo");
        assert_eq!(spec.argv, ["agent-mail", "rig", "sync"]);
        assert_eq!(spec.lane, crate::jobs::Lane::Shared);
        assert!(!spec.movable, "a sync job is about its own rig's clones");
    }

    #[test]
    fn last_paragraph_reads_the_final_assistant_text() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let lines = [
            r#"{"type":"user","message":{"content":"hi"}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Old answer."}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash"}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Intro paragraph that is long enough to stand on its own as context for the reader here.\n\n## Summary\nDone: shipped 9df6737acf; next is P1."}]}}"#,
            r#"{"type":"user","message":{"content":[{"type":"tool_result"}]}}"#,
        ];
        fs::write(&path, lines.join("\n")).unwrap();
        let paragraph = last_paragraph(&path).unwrap();
        assert!(paragraph.ends_with("next is P1."), "{paragraph}");
        // The last paragraph alone is under the minimum, so one more is kept.
        assert!(paragraph.starts_with("Intro paragraph"), "{paragraph}");
    }

    #[test]
    fn paragraphs_are_capped_on_a_char_boundary() {
        let long = "—".repeat(PARAGRAPH_MAX_CHARS + 50);
        let capped = tail_paragraphs(&long);
        assert_eq!(capped.chars().count(), PARAGRAPH_MAX_CHARS + 1);
    }

    #[test]
    fn transcript_path_maps_cwd_like_claude() {
        assert_eq!(
            transcript_path(Path::new("/h/.claude"), "/Users/kat/git/zed", "abc"),
            PathBuf::from("/h/.claude/projects/-Users-kat-git-zed/abc.jsonl")
        );
    }

    #[test]
    fn normalizes_commands_across_homes() {
        assert_eq!(
            normalize_command(
                "/Users/katopz/.rustup/toolchains/x/bin/cargo test -p a /Users/katopz/git/r"
            ),
            normalize_command(
                "C:\\Users\\katop\\.rustup\\toolchains\\x\\bin\\cargo.exe test -p a C:\\Users\\katop\\git\\r"
            )
        );
    }

    #[test]
    fn deliver_boss_groups_incidents_into_one_mail_per_target() {
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        room.init("amo").unwrap();
        room.write_live_entry("zed-aaaa", "idle", "thread");
        let rigs =
            serde_json::from_str::<crate::Rigs>(r#"{"self":"amo","rigs":{"amo":{"ssh":[]}}}"#)
                .unwrap();
        let amo = serde_json::from_str::<RigProbe>(
            r#"{"rig":"amo","os":"macos","at":"","cores":8,"quiet":true}"#,
        )
        .unwrap();
        let results = vec![("amo".to_string(), Ok(amo), Duration::ZERO)];
        let incidents = vec![
            Incident {
                fingerprint: "boss:queue:katgpt-rs".into(),
                detail: "queue detail".into(),
                min_ticks: 6,
                reset_key: None,
            },
            Incident {
                fingerprint: "boss:unread-mail".into(),
                detail: "mail detail".into(),
                min_ticks: 3,
                reset_key: None,
            },
        ];

        let delivered = deliver_boss(&room, &rigs, &results, &incidents);
        assert_eq!(
            delivered,
            vec!["amo".to_string()],
            "one combined mail to one target, not one per incident"
        );
        let mail = room.peek(&["zed-aaaa".to_string()]);
        assert_eq!(mail.len(), 1);
        assert!(mail[0].body.contains("queue detail"));
        assert!(mail[0].body.contains("mail detail"));
        assert_eq!(mail[0].from, "orchestrator@amo");
    }

    #[test]
    fn a_lane_reply_to_a_boss_wake_never_re_fires_the_drain() {
        // The loop the round-3 exclusion once prevented: the drain wake
        // renders with a reply instruction, the woken lane answers its
        // waker, and the answer must not age into the next drain incident.
        // The wake is sent from the excluded orchestrator sink, so the
        // reply lands where `stale_mail` never looks, and a drained boss
        // inbox stays drained.
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        room.init("amo").unwrap();
        room.write_live_entry("zed-lane", "idle", "thread");

        // The backlog: a work order addressed to the boss, past grace.
        let order = room
            .compose(
                &Address::parse("boss@amo").unwrap(),
                "zed-tide@m3",
                "sprint!028 landed, review requested".into(),
                None,
            )
            .unwrap();
        room.send(&order).unwrap();
        let exclude: BTreeSet<String> = WatchConfig::default()
            .boss_exclude_inboxes
            .into_iter()
            .collect();
        let live = BTreeSet::from(["zed-lane".to_string()]);
        let scan_at = chrono::Utc::now() + chrono::Duration::hours(2);
        let stale = crate::boss::stale_mail(
            &room,
            scan_at,
            crate::boss::MAIL_GRACE,
            &live,
            &exclude,
            None,
        );
        assert!(
            stale.iter().any(|mail| mail.inbox == "boss"),
            "the work order ages into a drain incident"
        );

        // The drain wake fires and resolves to the live lane's inbox.
        let rigs =
            serde_json::from_str::<crate::Rigs>(r#"{"self":"amo","rigs":{"amo":{"ssh":[]}}}"#)
                .unwrap();
        let amo = serde_json::from_str::<RigProbe>(
            r#"{"rig":"amo","os":"macos","at":"","cores":8,"quiet":true}"#,
        )
        .unwrap();
        let incidents = vec![Incident {
            fingerprint: "boss:unread-mail".into(),
            detail: "boss holds pending mail".into(),
            min_ticks: 3,
            reset_key: None,
        }];
        assert_eq!(
            deliver_boss(
                &room,
                &rigs,
                &[("amo".to_string(), Ok(amo), Duration::ZERO)],
                &incidents
            ),
            vec!["amo".to_string()]
        );
        let wake = room.peek(&["zed-lane".to_string()]);
        assert_eq!(wake.len(), 1);
        assert_eq!(wake[0].from, "orchestrator@amo");

        // The drain consumes the backlog (what `recv --as boss` does), and
        // the lane answers its waker.
        room.claim(&["boss".to_string()]).unwrap();
        let reply = room
            .compose(
                &Address::parse("orchestrator@amo").unwrap(),
                "zed-lane",
                "run 18: drained, nothing actionable".into(),
                Some(wake[0].id.clone()),
            )
            .unwrap();
        room.send(&reply).unwrap();

        // Converged: the consumed boss inbox and the sink-bound reply must
        // not produce another unread-mail incident.
        let stale = crate::boss::stale_mail(
            &room,
            scan_at,
            crate::boss::MAIL_GRACE,
            &live,
            &exclude,
            None,
        );
        assert!(
            stale.iter().all(|mail| mail.inbox != "boss"),
            "consumed mail must not re-fire the drain"
        );
        assert!(
            stale.iter().all(|mail| mail.inbox != "orchestrator"),
            "a reply to a boss wake dies in the excluded sink, never re-firing the drain"
        );
    }

    #[test]
    fn a_claim_changing_the_work_set_does_not_skip_the_cooldown() {
        // The woken agent's own first `**Claimed:**` lease changes the
        // queue's reset_key within seconds of the wake: the cooldown must
        // still hold, or the boss re-wakes every tick (double-drive).
        let now = 1_000_000;
        let hour = 60 * 60 * 1000;
        let mut entry = IncidentState::default();
        let queue = |count: usize| Incident {
            fingerprint: "boss:queue:katgpt-rs".into(),
            detail: format!("{count} actionable item(s)"),
            min_ticks: 6,
            reset_key: Some(format!("{count}:a.md")),
        };

        // Six ticks cross min_ticks, then the wake fires and arms cooldown.
        for _ in 0..5 {
            assert_eq!(
                gate_round(&mut entry, &queue(2), now, hour),
                RoundGate::Wait
            );
        }
        assert_eq!(
            gate_round(&mut entry, &queue(2), now, hour),
            RoundGate::Wake
        );

        // The agent claims item a.md right after: set shrinks to 1 —
        // within the cooldown, so no re-wake despite the changed key.
        entry.reset_key = Some("1:a.md".into());
        entry.rounds = 0;
        assert_eq!(
            gate_round(&mut entry, &queue(1), now + 60_000, hour),
            RoundGate::Wait,
            "a claim inside the cooldown must not re-wake"
        );

        // Shrunk further mid-cooldown: still held.
        entry.reset_key = Some("1:b.md".into());
        assert_eq!(
            gate_round(&mut entry, &queue(1), now + 120_000, hour),
            RoundGate::Wait
        );

        // The queue GROWS by a new issue after 20+ min: early re-fire.
        entry.reset_key = Some("1:a.md".into());
        assert_eq!(
            gate_round(&mut entry, &queue(2), now + 21 * 60_000, hour),
            RoundGate::Wake,
            "a regrown queue re-fires after the regrow window"
        );

        // Boss re-fires are bounded (issue 064): an unchanged work set wakes
        // at most BOSS_REWAKE_CAP times (each after a growing cooldown), then
        // escalates one report to the owner, then stays quiet until the set
        // changes.
        let mut entry = IncidentState::default();
        entry.ticks = 6;
        entry.last_woke_ms = now - BOSS_COOLDOWN_MS;
        assert_eq!(
            gate_round(&mut entry, &queue(2), now, hour),
            RoundGate::Wake,
            "first re-wake after the base cooldown"
        );
        entry.last_woke_ms = now - BOSS_COOLDOWN_MS * 2;
        assert_eq!(
            gate_round(&mut entry, &queue(2), now, hour),
            RoundGate::Wake,
            "second re-wake after the 2× cooldown"
        );
        entry.last_woke_ms = now - BOSS_COOLDOWN_MS * 3;
        assert_eq!(
            gate_round(&mut entry, &queue(2), now, hour),
            RoundGate::Wake,
            "third re-wake after the 3× cooldown"
        );
        entry.last_woke_ms = now - BOSS_COOLDOWN_MS * 4;
        assert_eq!(
            gate_round(&mut entry, &queue(2), now, hour),
            RoundGate::Escalate,
            "past the cap the owner gets a report, not another agent wake"
        );
        entry.last_woke_ms = now - BOSS_COOLDOWN_MS * 5;
        assert_eq!(
            gate_round(&mut entry, &queue(2), now, hour),
            RoundGate::Wait,
            "after the cap report the incident stays quiet"
        );
        // A changed work set restarts the cycle.
        assert_eq!(
            gate_round(&mut entry, &queue(3), now, hour),
            RoundGate::Wake,
            "the work set changing resets the cap"
        );

        // Ordinary incidents still escalate after their rounds: three wakes,
        // then the fourth round escalates, then silence.
        let ordinary = Incident {
            fingerprint: "stalled:amo:zed-x".into(),
            detail: "stalled".into(),
            min_ticks: 1,
            reset_key: None,
        };
        let mut entry = IncidentState::default();
        for _ in 0..ESCALATE_AFTER_ROUNDS {
            assert_eq!(gate_round(&mut entry, &ordinary, now, 0), RoundGate::Wake);
        }
        assert_eq!(
            gate_round(&mut entry, &ordinary, now, 0),
            RoundGate::Escalate
        );
        entry.last_woke_ms = now - 10 * hour;
        assert_eq!(gate_round(&mut entry, &ordinary, now, 0), RoundGate::Wait);
    }

    #[test]
    fn detects_duplicates_drift_stalls_and_no_job_rigs() {
        let mut amo = probe("amo");
        amo.contenders
            .push(heavy("/Users/katopz/bin/cargo test -p seal-view"));
        amo.repos.push(RepoHead {
            name: "katgpt-rs".into(),
            branch: "develop".into(),
            head: "aaaa".into(),
        });
        amo.agents.push(Agent {
            name: "katgpt-rs-30".into(),
            status: "idle".into(),
            cwd: "/Users/katopz/git/katgpt-rs".into(),
            idle_minutes: Some(25.0),
            last_paragraph: Some("Done; nothing left.".into()),
            wake_scheduled: false,
            auto_prompt: false,
        });
        amo.agents.push(Agent {
            name: "chained".into(),
            status: "idle".into(),
            cwd: String::new(),
            idle_minutes: Some(25.0),
            last_paragraph: Some("Done; nothing left.".into()),
            wake_scheduled: false,
            auto_prompt: true,
        });
        amo.agents.push(Agent {
            name: "asks".into(),
            status: "idle".into(),
            cwd: String::new(),
            idle_minutes: Some(25.0),
            last_paragraph: Some("Should I proceed?".into()),
            wake_scheduled: false,
            auto_prompt: false,
        });
        let mut bmo = probe("bmo");
        bmo.contenders
            .push(heavy("/Users/katopz/bin/cargo test -p seal-view"));
        bmo.repos.push(RepoHead {
            name: "katgpt-rs".into(),
            branch: "develop".into(),
            head: "bbbb".into(),
        });
        let mut m3 = probe("m3");
        m3.contenders.push(heavy("/tmp/flashmemory_decode_gate"));
        let results = vec![
            ("amo".to_string(), Ok(amo), Duration::ZERO),
            ("bmo".to_string(), Ok(bmo), Duration::ZERO),
            ("m3".to_string(), Ok(m3), Duration::ZERO),
        ];
        let incidents = detect(&results, &rigs(), &[], 10 * 60_000);
        let fingerprints: Vec<&str> = incidents
            .iter()
            .map(|incident| incident.fingerprint.as_str())
            .collect();
        assert!(
            fingerprints.contains(&"duplicate:cargo test -p seal-view"),
            "{fingerprints:?}"
        );
        assert!(fingerprints.contains(&"drift"));
        assert!(fingerprints.contains(&"stalled:amo:katgpt-rs-30"));
        assert!(
            !fingerprints.iter().any(|f| f.contains("asks")),
            "agents asking the owner are left alone"
        );
        assert!(fingerprints.contains(&"no-jobs-rig-busy:m3"));
        let drift = incidents
            .iter()
            .find(|incident| incident.fingerprint.starts_with("drift"))
            .unwrap();
        assert_eq!(drift.min_ticks, DRIFT_TICKS);
    }

    #[test]
    fn owner_waiting_wording_is_not_a_stall() {
        assert!(waits_on_owner("Should I proceed?"));
        assert!(waits_on_owner(
            "- `.plans/046`: done, one deferred item waiting on you."
        ));
        assert!(waits_on_owner("Plan 037: GUI test awaiting you."));
        assert!(!waits_on_owner("Done: shipped c911487602; next is P1."));
        assert!(waits_on_owner("<stop>"));
    }

    #[test]
    fn offline_m3_is_normal_but_offline_runner_is_not() {
        let results = vec![
            (
                "m3".to_string(),
                Err(anyhow::anyhow!("offline")),
                Duration::ZERO,
            ),
            (
                "bmo".to_string(),
                Err(anyhow::anyhow!("offline")),
                Duration::ZERO,
            ),
        ];
        let incidents = detect(&results, &rigs(), &[], 600_000);
        assert_eq!(incidents.len(), 1);
        assert_eq!(incidents[0].fingerprint, "offline:bmo");
    }

    #[test]
    fn handoff_carries_the_previous_threads_last_paragraph() {
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        room.init("m3").unwrap();
        let transcript = dir.path().join("old.jsonl");
        fs::write(
            &transcript,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Summary: P0 shipped in 9df6737acf, next P1 queue; plan 047 in flight."}]}}"#,
        )
        .unwrap();
        room.save_last_paragraph("old-session", "/w/zed", &transcript);
        let previous = room.previous_paragraph("new-session", "/w/zed").unwrap();
        assert_eq!(previous.session, "old-session");
        assert!(previous.paragraph.contains("9df6737acf"));
        assert!(room.previous_paragraph("new-session", "/w/other").is_none());
        assert!(room.previous_paragraph("old-session", "/w/zed").is_none());
    }

    #[test]
    fn backlog_skips_done_and_claimed_items() {
        let now = chrono::Utc::now();
        let future = (now + chrono::Duration::hours(5)).to_rfc3339();
        let past = (now - chrono::Duration::hours(5)).to_rfc3339();
        assert_eq!(
            open_item(
                "# P\nStatus: IN PROGRESS\n- [x] a\n- [-] b\n- [ ] c next\n",
                now
            )
            .as_deref(),
            Some("c next")
        );
        assert_eq!(
            open_item("# P\nStatus: DONE — 9df\n- [ ] stale\n", now),
            None
        );
        assert_eq!(
            open_item(
                &format!("# P\nStatus: open\n**Claimed:** s, 1, expires {future}\n- [ ] x\n"),
                now
            ),
            None,
            "a live lease hides the item"
        );
        assert_eq!(
            open_item(
                &format!("# P\nStatus: open\n**Claimed:** s, 1, expires {past}\n- [ ] x\n"),
                now
            )
            .as_deref(),
            Some("x"),
            "an expired lease does not"
        );
        // Issue 064: LANDED finishes only as the first status token; a prose
        // mention in an open status never does.
        assert_eq!(
            open_item("# P\nStatus: LANDED — 9df\n- [ ] stale\n", now),
            None,
            "LANDED as the status token finishes the file"
        );
        assert_eq!(
            open_item("# P\nStatus: **LANDED** — this commit\n- [ ] stale\n", now),
            None,
            "markdown markers around the token do not hide it"
        );
        assert_eq!(
            open_item("# P\nStatus: OPEN — R1 landed: x\n- [ ] todo\n", now).as_deref(),
            Some("todo"),
            "prose `landed` in an open status does not finish it"
        );
        // Issue 064: an open status with NO `- [ ]` checkbox anywhere is not
        // finished — the status line itself surfaces as the item.
        assert_eq!(
            open_item(
                "# P\nStatus: OPEN — design direction, no work queued\n",
                now
            )
            .as_deref(),
            Some("Status: OPEN — design direction, no work queued"),
            "a checkbox-less OPEN file is surfaced, never finished"
        );
        assert_eq!(
            open_item(
                "# P\nStatus: OPEN\nsome prose\n- [x] only closed boxes\n",
                now
            )
            .as_deref(),
            Some("Status: OPEN"),
            "closed boxes do not finish an OPEN file"
        );
        assert_eq!(
            open_item("# P\n\nsome prose without any status\n- [x] a\n", now),
            None,
            "no status line at all stays unlisted"
        );
        // PARKED with a checkbox: the checkbox is the surface (the status is
        // not returned when a task exists). PARKED without one is surfaced —
        // consistent with OPEN: prose-only files are work too, and the boss
        // contract's triage reads the status and skips the gated ones.
        assert_eq!(
            open_item("# P\nStatus: PARKED — owner-gated\n- [ ] x\n", now).as_deref(),
            Some("x"),
            "a checkbox still wins over the status line"
        );

        // The claim grace: a lease expired inside the last hour still hides
        // the item (renewal-push / push-first race window).
        let just_expired = (now - chrono::Duration::minutes(30)).to_rfc3339();
        assert_eq!(
            open_item(
                &format!("# P\nStatus: open\n**Claimed:** s, 1, expires {just_expired}\n- [ ] x\n"),
                now
            ),
            None,
            "a just-expired lease is inside the claim grace"
        );

        let dir = tempfile::tempdir().unwrap();
        let plans = dir.path().join("riir-ai/.plans");
        fs::create_dir_all(&plans).unwrap();
        fs::write(
            plans.join("001_a.md"),
            "# A\nStatus: open\n- [ ] do the thing\n",
        )
        .unwrap();
        fs::create_dir_all(dir.path().join("other/.plans")).unwrap();
        fs::write(
            dir.path().join("other/.plans/001.md"),
            "Status: open\n- [ ] untracked repo\n",
        )
        .unwrap();
        let items = backlog(&[dir.path().to_path_buf()], now);
        assert_eq!(
            items,
            vec!["riir-ai/.plans/001_a.md: do the thing".to_string()]
        );
    }

    #[test]
    fn tick_is_free_until_the_interval_elapses() {
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        room.init("amo").unwrap();
        room.set_watch_interval(10).unwrap();
        let state = WatchState {
            last_tick_ms: chrono::Utc::now().timestamp_millis(),
            ..WatchState::default()
        };
        fs::create_dir_all(dir.path().join("watch")).unwrap();
        fs::write(
            dir.path().join("watch/state.json"),
            serde_json::to_vec(&state).unwrap(),
        )
        .unwrap();
        let report = tick(&room, false).unwrap();
        assert!(
            !report.ran,
            "no event and interval not elapsed: no probe, no tokens"
        );
    }

    // ── Issue 091: the boss section's data ───────────────────────────

    const MINUTE_MS: i64 = 60_000;

    fn action(kind: ActionKind, target: &str) -> BossAction {
        BossAction {
            at_ms: 0,
            kind,
            target: target.into(),
            incidents: Vec::new(),
        }
    }

    fn entry(ticks: u32, rounds: u32, last_woke_ms: i64) -> IncidentState {
        IncidentState {
            ticks,
            rounds,
            last_woke_ms,
            min_ticks: 1,
            ..IncidentState::default()
        }
    }

    #[test]
    fn a_state_file_from_before_the_boss_section_still_decodes() {
        // Byte-for-byte the shape `rig watch` wrote before issue 091: no tick
        // counter, no action feed, no snapshot, no per-incident min_ticks.
        let old = r#"{
  "last_tick_ms": 1796118783130,
  "incidents": {
    "boss:queue:riir-ai": {
      "first_seen_ms": 1796118783130,
      "ticks": 371,
      "rounds": 4,
      "last_woke_ms": 1796141712652,
      "detail": "riir-ai holds 12 actionable item(s)",
      "reset_key": "12:614_dflash2_spec_lane_m5_ultra.md,1263_league_retarget_bonsai25_repin_rebout.md"
    },
    "drift": {
      "first_seen_ms": 1793685479712,
      "ticks": 4871,
      "rounds": 4,
      "last_woke_ms": 1793694031875,
      "detail": "12 repo checkout(s) differ across rigs"
    }
  },
  "last_sync_ms": {"amo": 1796278649128},
  "last_branch_check_ms": 1796217668724
}"#;
        let state: WatchState = serde_json::from_str(old).unwrap();
        assert_eq!(state.ticks, 0, "no counter was kept: starts at zero");
        assert!(state.actions.is_empty());
        assert!(state.snapshot.is_none());
        assert_eq!(state.incidents["boss:queue:riir-ai"].min_ticks, 0);
        assert_eq!(state.incidents["drift"].min_ticks, 0);
        assert_eq!(state.incidents["boss:queue:riir-ai"].rounds, 4);

        // A pre-091 file still reads as a live watchdog: its heartbeat is the
        // tick timestamp, never the counter it never had.
        let now = chrono::DateTime::from_timestamp_millis(1796118783130 + 5 * MINUTE_MS).unwrap();
        let status = boss_status(&WatchConfig::default(), Some(&state), now);
        assert_eq!(status.heartbeat, Heartbeat::Alive { age_min: 5 });
        assert_eq!(status.ticks, 0);
        assert!(status.actions.is_empty());
        assert!(status.snapshot.is_none());
        assert_eq!(status.incidents.len(), 2);
        assert_eq!(status.incidents[0].fingerprint, "boss:queue:riir-ai");
        assert_eq!(status.incidents[0].open_work_items, Some(12));
        assert_eq!(
            status.incidents[1].open_work_items, None,
            "drift has no work set"
        );
    }

    #[test]
    fn heartbeat_is_stale_past_three_intervals_and_never_ran_without_a_tick() {
        let config = WatchConfig::default();
        let at = |age_min: i64| {
            let now = chrono::DateTime::from_timestamp_millis(1_800_000_000_000).unwrap();
            let state = WatchState {
                last_tick_ms: now.timestamp_millis() - age_min * MINUTE_MS,
                ticks: 7,
                ..WatchState::default()
            };
            boss_status(&config, Some(&state), now).heartbeat
        };
        assert_eq!(at(0), Heartbeat::Alive { age_min: 0 });
        assert_eq!(at(30), Heartbeat::Alive { age_min: 30 });
        assert_eq!(
            at(31),
            Heartbeat::Stale { age_min: 31 },
            "the same edge `rig status` calls STALE"
        );
        assert_eq!(at(26 * 60), Heartbeat::Stale { age_min: 1560 });

        let now = chrono::DateTime::from_timestamp_millis(1_800_000_000_000).unwrap();
        assert_eq!(
            boss_status(&config, None, now).heartbeat,
            Heartbeat::NeverRan,
            "no readable state file"
        );
        assert_eq!(
            boss_status(&config, Some(&WatchState::default()), now).heartbeat,
            Heartbeat::NeverRan,
            "a state file that never recorded a tick"
        );

        // The threshold follows the configured interval.
        let hourly = WatchConfig {
            interval_minutes: 60,
            ..WatchConfig::default()
        };
        let now = chrono::DateTime::from_timestamp_millis(1_800_000_000_000).unwrap();
        let state = WatchState {
            last_tick_ms: now.timestamp_millis() - 150 * MINUTE_MS,
            ..WatchState::default()
        };
        assert_eq!(
            boss_status(&hourly, Some(&state), now).heartbeat,
            Heartbeat::Alive { age_min: 150 }
        );
    }

    #[test]
    fn boss_status_reports_the_lane_switch_and_its_queue() {
        let now = chrono::DateTime::from_timestamp_millis(1_800_000_000_000).unwrap();
        let queue = IncidentState {
            first_seen_ms: now.timestamp_millis() - 20 * MINUTE_MS,
            ticks: 2,
            min_ticks: 6,
            reset_key: Some("3:a.md,b.md,c.md".into()),
            detail: "riir-ai holds 3 actionable item(s)".into(),
            ..IncidentState::default()
        };
        let mut state = WatchState {
            last_tick_ms: now.timestamp_millis() - 4 * MINUTE_MS,
            ticks: 512,
            snapshot: Some(WorkSnapshot {
                open_work: BTreeMap::from([
                    ("riir-ai".to_string(), 3),
                    ("riir-train".to_string(), 177),
                ]),
                stale_mail_inboxes: 2,
                stale_mail_messages: 9,
                thread_ends: 1,
            }),
            ..WatchState::default()
        };
        state
            .incidents
            .insert("drift".into(), entry(4871, 4, now.timestamp_millis()));
        state.incidents.insert("boss:queue:riir-ai".into(), queue);
        state.record_actions(vec![
            action(ActionKind::Sync, "bmo"),
            action(ActionKind::Wake, "4090"),
        ]);

        let status = boss_status(&WatchConfig::default(), Some(&state), now);
        assert!(
            status.enabled,
            "on by default: the owner's watch.json has no boss key"
        );
        assert_eq!(status.ticks, 512);
        assert_eq!(
            status.snapshot.as_ref().map(WorkSnapshot::open_work_total),
            Some(180)
        );
        let kinds: Vec<ActionKind> = status.actions.iter().map(|action| action.kind).collect();
        assert_eq!(
            kinds,
            vec![ActionKind::Wake, ActionKind::Sync],
            "newest first"
        );

        // Boss-lane incidents lead, each group oldest first (the state map
        // orders by fingerprint, which puts `drift` under `boss:`).
        let fingerprints: Vec<&str> = status
            .incidents
            .iter()
            .map(|incident| incident.fingerprint.as_str())
            .collect();
        assert_eq!(fingerprints, vec!["boss:queue:riir-ai", "drift"]);
        let tracked = &status.incidents[0];
        assert_eq!(tracked.ticks, 2);
        assert_eq!(tracked.rounds, 0);
        assert_eq!(tracked.open_work_items, Some(3));
        assert_eq!(
            tracked.next,
            NextAction::Wait {
                reason: WaitReason::BuildingEvidence {
                    ticks: 2,
                    needed: 6
                }
            }
        );

        let off = boss_status(
            &WatchConfig {
                boss: false,
                ..WatchConfig::default()
            },
            Some(&state),
            now,
        );
        assert!(!off.enabled);

        let beat = BossBeat::from_status(&status);
        assert_eq!(beat.ticks, 512);
        assert_eq!(
            beat.snapshot.as_ref().map(WorkSnapshot::open_work_total),
            Some(180)
        );
        let json = serde_json::to_value(&beat).unwrap();
        assert_eq!(json["heartbeat"]["alive"]["age_min"], 4);
        assert_eq!(json["snapshot"]["stale_mail_inboxes"], 2);
    }

    #[test]
    fn next_action_previews_every_gate_state() {
        let now = 1_800_000_000_000_i64;
        let cooldown = 30 * MINUTE_MS;
        let boss = "boss:queue:riir-ai";
        let ordinary = "stalled:bmo:zed-x";

        // Evidence: boss queue incidents need six ticks, and five have run —
        // the next tick is the sixth, so it wakes; after four it is still
        // building evidence.
        let queue_entry = |ticks: u32| IncidentState {
            ticks,
            min_ticks: 6,
            ..IncidentState::default()
        };
        assert_eq!(
            preview_round(boss, &queue_entry(5), now, cooldown),
            NextAction::Wake { in_min: 0 },
            "the preview counts the tick it describes"
        );
        assert_eq!(
            preview_round(boss, &queue_entry(4), now, cooldown),
            NextAction::Wait {
                reason: WaitReason::BuildingEvidence {
                    ticks: 4,
                    needed: 6
                }
            }
        );

        // Due, never woken: the next tick wakes.
        let due = entry(6, 0, 0);
        assert_eq!(
            preview_round(boss, &due, now, cooldown),
            NextAction::Wake { in_min: 0 }
        );

        // Woken 25 min ago: the boss's first cooldown is an hour, so 35 min
        // remain — rounded up, never shown as due a moment too early.
        let cooling = entry(9, 1, now - 25 * MINUTE_MS);
        assert_eq!(
            preview_round(boss, &cooling, now, cooldown),
            NextAction::Wake { in_min: 35 }
        );
        // An ordinary incident's cooldown is the configured 30 min.
        let ordinary_cooling = entry(9, 1, now - 29 * MINUTE_MS - 59_000);
        assert_eq!(
            preview_round(ordinary, &ordinary_cooling, now, cooldown),
            NextAction::Wake { in_min: 1 }
        );

        // The boss cooldown grows with the round: round 3 waits 3 hours.
        let third = entry(20, 3, now - 2 * 60 * MINUTE_MS);
        assert_eq!(
            preview_round(boss, &third, now, cooldown),
            NextAction::Escalate { in_min: 60 },
            "the fire after the third wake is the cap report"
        );

        // Past the cap report: quiet until the work set changes.
        assert_eq!(
            preview_round(boss, &entry(40, 4, now - 9 * 60 * MINUTE_MS), now, cooldown),
            NextAction::Wait {
                reason: WaitReason::Capped
            }
        );
        assert_eq!(
            preview_round(
                ordinary,
                &entry(40, 4, now - 9 * 60 * MINUTE_MS),
                now,
                cooldown
            ),
            NextAction::Wait {
                reason: WaitReason::Capped
            },
            "an ordinary incident goes silent after its escalation"
        );

        // An ordinary incident's fourth round escalates.
        let last = entry(40, 3, now - 60 * MINUTE_MS);
        assert_eq!(
            preview_round(ordinary, &last, now, cooldown),
            NextAction::Escalate { in_min: 0 }
        );

        // A pre-091 entry has no min_ticks on record: its evidence is
        // already in (it has been through the gate), so only rounds gate it.
        let mut legacy = entry(1, 0, 0);
        legacy.min_ticks = 0;
        assert_eq!(
            preview_round(boss, &legacy, now, cooldown),
            NextAction::Wake { in_min: 0 }
        );
    }

    #[test]
    fn the_preview_never_disagrees_with_the_gate_that_fires() {
        // Every persisted shape the section can show, run through the real
        // gate on the tick the preview describes (same work set, same
        // min_ticks), then again at the minute the preview names.
        let cooldown = 30 * MINUTE_MS;
        let now = 1_800_000_000_000_i64;
        let mut checked = 0;
        for fingerprint in [
            "boss:queue:riir-ai",
            "boss:unread-mail",
            "stalled:bmo:zed-x",
        ] {
            for boss in [true, false] {
                let fingerprint = match boss {
                    true => fingerprint.to_string(),
                    false => format!("x:{fingerprint}"),
                };
                for rounds in 0..=5_u32 {
                    for woke in [
                        None,
                        Some(5),
                        Some(29),
                        Some(31),
                        Some(59),
                        Some(61),
                        Some(125),
                        Some(181),
                    ] {
                        let last_woke_ms = woke.map_or(0, |minutes| now - minutes * MINUTE_MS);
                        for (ticks, min_ticks) in [(1, 6), (6, 6), (7, 6), (1, 1)] {
                            let mut persisted = entry(ticks, rounds, last_woke_ms);
                            persisted.min_ticks = min_ticks;
                            let incident = Incident {
                                fingerprint: fingerprint.clone(),
                                detail: String::new(),
                                min_ticks,
                                reset_key: Some("3:a.md".into()),
                            };
                            persisted.reset_key = incident.reset_key.clone();
                            let preview = preview_round(&fingerprint, &persisted, now, cooldown);

                            let fired_at = |at: i64| {
                                gate_round(&mut persisted.clone(), &incident, at, cooldown)
                            };
                            match preview {
                                NextAction::Wait { .. } => assert_eq!(
                                    fired_at(now),
                                    RoundGate::Wait,
                                    "{fingerprint} ticks={ticks} rounds={rounds} woke={woke:?}"
                                ),
                                NextAction::Wake { in_min } => {
                                    if in_min == 0 {
                                        assert_eq!(fired_at(now), RoundGate::Wake, "{fingerprint}");
                                    } else {
                                        assert_eq!(fired_at(now), RoundGate::Wait, "{fingerprint}");
                                        assert_eq!(
                                            fired_at(now + in_min * MINUTE_MS),
                                            RoundGate::Wake,
                                            "{fingerprint}: due in {in_min} min"
                                        );
                                    }
                                }
                                NextAction::Escalate { in_min } => {
                                    if in_min == 0 {
                                        assert_eq!(
                                            fired_at(now),
                                            RoundGate::Escalate,
                                            "{fingerprint}"
                                        );
                                    } else {
                                        assert_eq!(fired_at(now), RoundGate::Wait, "{fingerprint}");
                                        assert_eq!(
                                            fired_at(now + in_min * MINUTE_MS),
                                            RoundGate::Escalate,
                                            "{fingerprint}: due in {in_min} min"
                                        );
                                    }
                                }
                            }
                            checked += 1;
                        }
                    }
                }
            }
        }
        assert_eq!(checked, 3 * 2 * 6 * 8 * 4, "the grid ran whole");
    }

    #[test]
    fn actions_are_kept_newest_last_and_the_state_file_replaces_in_one_step() {
        let mut state = WatchState::default();
        assert!(!state.record_actions(Vec::new()), "nothing to record");
        let mut all = Vec::new();
        for index in 0..(ACTIONS_KEPT + 7) {
            all.push(BossAction {
                at_ms: index as i64,
                kind: ActionKind::Wake,
                target: format!("rig-{index}"),
                incidents: vec![format!("boss:queue:r{index}")],
            });
        }
        assert!(state.record_actions(all[..3].to_vec()));
        assert!(state.record_actions(all[3..].to_vec()));
        assert_eq!(state.actions.len(), ACTIONS_KEPT);
        // 57 were recorded: the first 7 fell off, 7..=56 remain.
        assert_eq!(state.actions.front().map(|action| action.at_ms), Some(7));
        assert_eq!(state.actions.back().map(|action| action.at_ms), Some(56));

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        write_state(&path, &state).unwrap();
        let back: WatchState = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(back.actions, state.actions, "the feed round-trips");
        assert!(
            !path.with_extension("tmp").exists(),
            "no staging file is left behind"
        );

        // A replaced file never shows a reader a torn write.
        state.last_tick_ms = 42;
        write_state(&path, &state).unwrap();
        let back: WatchState = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(back.last_tick_ms, 42);
    }

    #[test]
    fn fingerprints_are_shortened_on_segment_boundaries() {
        assert_eq!(
            short_fingerprint("idle-rig:4090:01a23bce-3824-76d2-a5f7-98d961202c53"),
            "idle-rig:4090:61202c53"
        );
        assert_eq!(
            short_fingerprint("boss:queue:riir-ai"),
            "boss:queue:riir-ai"
        );
        assert_eq!(short_fingerprint("drift"), "drift");
        assert_eq!(
            short_fingerprint("stalled:amo:katgpt-rs-c8"),
            "stalled:amo:katgpt-rs-c8",
            "a short tail is kept whole"
        );
        // A multi-byte tail keeps its last 8 characters, never its last 8
        // bytes: the cut lands on a segment boundary or a char boundary.
        let wide = format!("x:{}", "é".repeat(30));
        assert_eq!(short_fingerprint(&wide), format!("x:{}", "é".repeat(8)));
        let wide_head = format!("{}:job", "日".repeat(40));
        assert_eq!(
            short_fingerprint(&wide_head),
            wide_head,
            "only the tail is shortened"
        );
        assert_eq!(
            BossAction {
                at_ms: 0,
                kind: ActionKind::Wake,
                target: "bmo".into(),
                incidents: vec!["boss:queue:riir-ai".into()],
            }
            .title(),
            "woke bmo"
        );
        assert_eq!(
            BossAction {
                at_ms: 0,
                kind: ActionKind::Escalate,
                target: "owner".into(),
                incidents: vec!["drift".into()],
            }
            .title(),
            "escalated to owner"
        );
    }

    fn beat(enabled: bool, heartbeat: Heartbeat) -> RigProbe {
        let mut probe = probe("amo");
        probe.boss = Some(BossBeat {
            enabled,
            interval_minutes: 10,
            heartbeat,
            ticks: 3,
            snapshot: None,
        });
        probe
    }

    #[test]
    fn a_peer_ticks_for_a_dead_orchestrator_watchdog_and_never_for_its_own() {
        let watching: crate::Rigs = serde_json::from_str(
            r#"{"self":"bmo","orchestrator":"amo","rigs":{"amo":{"ssh":[]},"bmo":{"ssh":[]}}}"#,
        )
        .unwrap();
        let heartbeat = |probe: RigProbe| {
            detect(
                &[("amo".to_string(), Ok(probe), Duration::ZERO)],
                &watching,
                &[],
                10 * 60_000,
            )
            .into_iter()
            .find(|incident| incident.fingerprint == "boss:heartbeat:amo")
        };
        let dead = heartbeat(beat(true, Heartbeat::Stale { age_min: 47 }))
            .expect("a stale watchdog is an incident");
        assert_eq!(dead.min_ticks, 2);
        assert!(
            dead.detail.contains("STALE: last tick 47 min ago"),
            "{}",
            dead.detail
        );
        assert!(
            dead.detail.contains("launchctl"),
            "the remedy is in the detail"
        );
        let never = heartbeat(beat(true, Heartbeat::NeverRan)).unwrap();
        assert!(never.detail.contains("has ever run"), "{}", never.detail);

        assert!(
            heartbeat(beat(true, Heartbeat::Alive { age_min: 4 })).is_none(),
            "a ticking watchdog is not an incident"
        );
        assert!(
            heartbeat(beat(false, Heartbeat::Stale { age_min: 47 })).is_none(),
            "a rig with the boss lane switched off is not expected to tick"
        );
        assert!(
            heartbeat(probe("amo")).is_none(),
            "an agent-mail too old to report a beat cannot be judged"
        );

        // A rig never reports itself: it is ticking, so its watchdog is alive
        // by construction, and the panel shows its own heartbeat instead.
        let own: crate::Rigs = serde_json::from_str(
            r#"{"self":"amo","orchestrator":"amo","rigs":{"amo":{"ssh":[]}}}"#,
        )
        .unwrap();
        let stale = beat(true, Heartbeat::Stale { age_min: 47 });
        let incidents = detect(
            &[("amo".to_string(), Ok(stale), Duration::ZERO)],
            &own,
            &[],
            10 * 60_000,
        );
        assert!(
            incidents
                .iter()
                .all(|incident| !incident.fingerprint.starts_with("boss:heartbeat"))
        );

        // `boss` is on by default on every rig, so only the designated
        // orchestrator's heartbeat counts: bmo never running the watchdog is
        // not a death.
        let undesignated: crate::Rigs =
            serde_json::from_str(r#"{"self":"amo","rigs":{"amo":{"ssh":[]},"bmo":{"ssh":[]}}}"#)
                .unwrap();
        let incidents = detect(
            &[(
                "bmo".to_string(),
                Ok(beat(true, Heartbeat::NeverRan)),
                Duration::ZERO,
            )],
            &undesignated,
            &[],
            10 * 60_000,
        );
        assert!(
            incidents
                .iter()
                .all(|incident| !incident.fingerprint.starts_with("boss:heartbeat")),
            "{incidents:?}"
        );
    }

    #[test]
    fn a_probe_from_an_older_agent_mail_still_decodes_without_a_boss_beat() {
        let old = serde_json::from_str::<RigProbe>(
            r#"{"rig":"bmo","os":"macos","at":"","cores":8,"quiet":true}"#,
        )
        .unwrap();
        assert!(old.boss.is_none(), "the field is absent, not null");
        let json = serde_json::to_value(beat(true, Heartbeat::Alive { age_min: 2 })).unwrap();
        assert!(json.get("boss").is_some(), "a new probe carries its beat");
        let back: RigProbe = serde_json::from_value(json).unwrap();
        assert_eq!(
            back.boss.map(|boss| boss.heartbeat),
            Some(Heartbeat::Alive { age_min: 2 })
        );
    }

    // ── Issue 085: the idle-rig incident ────────────────────────────

    fn queued_line(id: &str, position: usize) -> crate::jobs::JobLine {
        crate::jobs::JobLine {
            id: id.into(),
            text: format!("#{position} {id}"),
            title: Some(format!("job {id}")),
            lane: Some("Shared".into()),
            position: Some(position),
            minutes: None,
            notify: Some("sub@amo".into()),
            poisoned: 0,
            poison_last_seen: None,
            est_secs: Some(3600),
            urgent: false,
            needs_cores: Some(1.0),
            needs_caps: Vec::new(),
            movable: true,
            tenant: None,
        }
    }

    #[test]
    fn an_idle_rig_queues_a_fitting_shared_job_as_one_incident() {
        let rigs = rigs();
        let mut busy = probe("bmo");
        busy.running.push(crate::jobs::JobLine {
            id: "running-1".into(),
            text: "running".into(),
            title: Some("the 932 guard".into()),
            lane: Some("Exclusive".into()),
            position: None,
            minutes: Some(40),
            notify: None,
            poisoned: 0,
            poison_last_seen: None,
            est_secs: Some(8 * 3600),
            urgent: false,
            needs_cores: Some(1.0),
            needs_caps: Vec::new(),
            movable: false,
            tenant: None,
        });
        busy.queued.push(queued_line("job-a", 1));
        let mut quiet = probe("amo");
        quiet.quiet = true;
        let results = vec![
            ("bmo".to_string(), Ok(busy), Duration::ZERO),
            ("amo".to_string(), Ok(quiet), Duration::ZERO),
        ];
        let incidents = detect(&results, &rigs, &[], 10 * 60_000);
        let idle: Vec<&Incident> = incidents
            .iter()
            .filter(|incident| incident.fingerprint.starts_with("idle-rig:"))
            .collect();
        assert_eq!(idle.len(), 1, "one incident for one fitting job");
        assert_eq!(idle[0].fingerprint, "idle-rig:amo:job-a");
        assert!(idle[0].detail.contains("agent-mail rig move bmo job-a amo"));
        assert!(idle[0].detail.contains("movable"));
    }

    #[test]
    fn an_idle_rig_never_fires_without_a_fit_or_below_the_wait() {
        let rigs = rigs();
        let mut busy = probe("bmo");
        let mut fitting = queued_line("job-a", 1);
        fitting.est_secs = Some(10 * 60); // 10 min ahead — below the threshold
        busy.queued.push(fitting);
        let mut busy2 = probe("m3"); // m3 takes no jobs; but a busy NON-jobs rig is fine
        let mut pinned = queued_line("job-p", 1);
        pinned.movable = false;
        pinned.needs_caps = vec!["cuda".into()]; // amo lacks cuda
        busy2.queued.push(pinned);
        busy2.queued.push({
            let mut line = queued_line("job-q", 2);
            line.lane = Some("Exclusive".into());
            line
        });
        let results = vec![
            ("bmo".to_string(), Ok(busy), Duration::ZERO),
            ("m3".to_string(), Ok(busy2), Duration::ZERO),
            ("amo".to_string(), Ok(probe("amo")), Duration::ZERO),
        ];
        let incidents = detect(&results, &rigs, &[], 10 * 60_000);
        assert!(
            incidents
                .iter()
                .all(|incident| !incident.fingerprint.starts_with("idle-rig:")),
            "below-threshold, cap-mismatched, and exclusive jobs never fire: {incidents:?}"
        );
    }

    #[test]
    fn pinned_jobs_fire_once_per_pair_and_movable_ones_each() {
        let rigs = rigs();
        let mut busy = probe("bmo");
        busy.running.push(crate::jobs::JobLine {
            id: "running-1".into(),
            text: "running".into(),
            title: Some("the long exclusive".into()),
            lane: Some("Exclusive".into()),
            position: None,
            minutes: Some(40),
            notify: None,
            poisoned: 0,
            poison_last_seen: None,
            est_secs: Some(8 * 3600),
            urgent: false,
            needs_cores: Some(1.0),
            needs_caps: Vec::new(),
            movable: false,
            tenant: None,
        });
        let mut pinned_a = queued_line("pin-a", 1);
        pinned_a.movable = false;
        let mut pinned_b = queued_line("pin-b", 2);
        pinned_b.movable = false;
        busy.queued.extend([pinned_a, pinned_b]);
        let results = vec![
            ("bmo".to_string(), Ok(busy), Duration::ZERO),
            ("amo".to_string(), Ok(probe("amo")), Duration::ZERO),
        ];
        let incidents = detect(&results, &rigs, &[], 10 * 60_000);
        let idle: Vec<&str> = incidents
            .iter()
            .filter(|incident| incident.fingerprint.starts_with("idle-rig:"))
            .map(|incident| incident.fingerprint.as_str())
            .collect();
        assert_eq!(
            idle,
            vec!["idle-rig:amo:pin-a"],
            "both pinned jobs sit behind an 8h estimate; only the earliest says it"
        );
    }
}
