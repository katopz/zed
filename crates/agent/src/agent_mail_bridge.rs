//! Fork-owned cross-machine mail for native threads (plan 043): each live
//! session gets an `agent-mail` inbox, which a poller drains into the
//! `send_message` mailbox, and `send_message` to `name@rig` goes out through
//! agent-mail. Child module of the crate root, like `agent_fork`.

use super::*;
use ::agent_mail::{ANY_NAME, Address, Envelope, MailMode, Mailroom};
use acp_thread::ThreadStatus;
use agent_settings::AgentSettings;
use futures::channel::oneshot;
use futures::future::Shared;
use gpui::{BorrowAppContext as _, EntityId, Global, SharedString};
use settings::{Settings as _, SettingsStore};
use std::path::{Path, PathBuf};
use std::time::Instant;
use util::paths::home_dir;

/// Same cadence as the Claude Code waiter hook: a directory listing per live
/// session, cheap enough to run continuously.
const MAIL_POLL_INTERVAL: Duration = Duration::from_millis(500);
const OUTBOX_FLUSH_TICKS: u32 = 120;
/// Refresh liveness entries every ~5 s of poll ticks (issue 046).
const LIVE_REFRESH_TICKS: u32 = 10;
/// The mail-body directive naming the workspace a spawned `[M]` thread
/// should run in (issue 065 lane 3). Line-anchored in any envelope of the
/// claimed batch; the first one wins and every directive line is stripped
/// from the delivered bodies (wire metadata, not thread content).
const WORKSPACE_DIRECTIVE: &str = "workspace:";
/// Backoff ceiling for orphan inboxes whose name resolves to no saved thread
/// (issue 082): ~5 min of poll ticks between re-probes, so a stuck `zed-*`
/// inbox costs a thread-database query every few minutes, not every tick.
const MAX_UNRESOLVED_BACKOFF_TICKS: u32 = 600;
/// Reconcile cadence for the scheduled-mail arm leg (issue 080): one
/// `later/` spool listing per live session every ~5 s, cheap enough to run
/// alongside the 500 ms claim loop.
const SCHEDULED_RECONCILE_TICKS: u32 = 10;
/// Grace after a wake comes due before the sidebar flags it as overdue: a
/// healthy poller claims and delivers within a tick or two, so a wake still
/// unrouted after this is stuck at one of the logged hops (issue 090).
pub const WAKE_OVERDUE_GRACE: Duration = Duration::from_secs(60);

/// Issue 104: waking mail whose newest row has been sitting undelivered this
/// long, in an inbox no saved thread answers to and no live session claims,
/// is dead — the poller retires it out of the due scan (moved to `dead/`,
/// never deleted). Well past `WAIT_MAX` (7 days), so nothing that could
/// still be waited on or woken is thrown away, and far past any live lane's
/// attention horizon.
const MAIL_RETIRE_MIN_AGE: chrono::Duration = chrono::Duration::days(14);

thread_local! {
    /// Per agent, whether its connection's owner released; a thread-local
    /// because `AgentConnection::shutdown` has no `cx` to reach a global with.
    static SHUTDOWN_REQUESTED: std::cell::RefCell<HashMap<EntityId, Rc<std::cell::Cell<bool>>>> =
        std::cell::RefCell::new(HashMap::default());
}

/// `NativeAgentConnection::shutdown`. The mail pins are the strong half of a
/// cycle — agent → pin → `AcpThread` → `Rc<dyn AgentConnection>` → agent — so
/// without this a closed window's agent and its poller never die, and its inbox
/// stays registered as live (issue 094).
pub(crate) fn request_mail_shutdown(agent: EntityId) {
    SHUTDOWN_REQUESTED.with(|requests| {
        if let Some(requested) = requests.borrow().get(&agent) {
            requested.set(true);
        }
    });
}

/// A wake armed for a thread's inbox, as the sidebar renders it (issue 089).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScheduledWake {
    /// Soonest due time among the inbox's waking envelopes parked in `later/`.
    pub due: chrono::DateTime<chrono::Utc>,
    /// When the wake came due and found no thread to deliver to; `None` while
    /// it is still in the future or a live poller is delivering it.
    pub overdue_since: Option<chrono::DateTime<chrono::Utc>>,
}

impl ScheduledWake {
    pub fn is_overdue(&self, now: chrono::DateTime<chrono::Utc>) -> bool {
        self.overdue_since.is_some_and(|since| {
            now.signed_duration_since(since)
                > chrono::Duration::from_std(WAKE_OVERDUE_GRACE)
                    .unwrap_or(chrono::Duration::seconds(60))
        })
    }
}

/// What the sidebar needs to render a row for a session no panel view owns
/// (a thread kept alive by a mail pin): published by its poller, because
/// nothing else observes a view-less `AcpThread`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MailSessionSnapshot {
    pub session_id: acp_v2::SessionId,
    pub inbox: String,
    pub title: Option<SharedString>,
    pub title_generating: bool,
    pub generating: bool,
    pub unconfirmed: bool,
    pub turn_failed: bool,
    pub waiting_for_mail: bool,
    /// [`acp_thread::AcpThread::background_work_count`] at publish time.
    pub background_work: usize,
    /// i129: [`acp_thread::AcpThread::background_work_summary`] at publish
    /// time — the work named, so a view-less row can say what runs instead of
    /// a bare count. `None` when there is no background work.
    pub background_work_summary: Option<SharedString>,
}

/// One agent's view of agent-mail: the inboxes its live sessions claim, and
/// the spool state every agent in this process shares.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AgentInboxes {
    /// Inbox name → the live session claiming it.
    pub live: HashMap<String, MailSessionSnapshot>,
    /// Inbox name → soonest due time of a waking envelope still in `later/`.
    pub scheduled: HashMap<String, chrono::DateTime<chrono::Utc>>,
    /// Inbox name → when its due, waking mail was first seen with no thread
    /// delivering it.
    pub undelivered: HashMap<String, chrono::DateTime<chrono::Utc>>,
}

/// Process-wide registry every agent-mail poller publishes to. One Zed has
/// one [`NativeAgent`] per workspace panel, so the spool (`later/`) is the only
/// state they share; this is its in-memory mirror. Viewers (the sidebar) read
/// it, and each poller skips the inboxes another one's live sessions claim —
/// without that, every poller treats every other panel's sessions as orphans
/// and resumes a second copy of the thread to deliver one wake.
#[derive(Clone, Default)]
pub struct MailInboxes {
    by_agent: HashMap<EntityId, AgentInboxes>,
}

impl Global for MailInboxes {}

impl MailInboxes {
    fn agents(&self) -> impl Iterator<Item = &AgentInboxes> {
        self.by_agent.values()
    }

    /// The inbox a live session answers as, whichever agent owns it.
    pub fn live_inbox(&self, session_id: &acp_v2::SessionId) -> Option<&str> {
        self.agents().find_map(|agent| {
            agent
                .live
                .values()
                .find(|session| session.session_id == *session_id)
                .map(|session| session.inbox.as_str())
        })
    }

    /// The wake armed for `session_id`'s inbox, live or not. A session that is
    /// not live answers as its derived `zed-<id>` name.
    pub fn scheduled_wake(&self, session_id: &acp_v2::SessionId) -> Option<ScheduledWake> {
        self.live_inbox(session_id)
            .map(str::to_string)
            .map(Some)
            .unwrap_or_else(|| Some(native_thread_mail_name(session_id)))
            .and_then(|inbox| self.scheduled_wake_for_inbox(&inbox))
    }

    pub fn scheduled_wake_for_inbox(&self, inbox: &str) -> Option<ScheduledWake> {
        let due = self
            .agents()
            .find_map(|agent| agent.scheduled.get(inbox).copied())?;
        let overdue_since = self
            .agents()
            .find_map(|agent| agent.undelivered.get(inbox).copied());
        Some(ScheduledWake { due, overdue_since })
    }

    /// The live sessions of one agent (one workspace panel's), view or not.
    pub fn sessions_of(&self, agent: EntityId) -> impl Iterator<Item = &MailSessionSnapshot> {
        self.by_agent
            .get(&agent)
            .into_iter()
            .flat_map(|inboxes| inboxes.live.values())
    }

    /// Inboxes live in another agent, for orphan discovery: a name another
    /// poller's session claims has a deliverer of its own.
    pub fn live_elsewhere(&self, agent: EntityId) -> HashSet<String> {
        self.by_agent
            .iter()
            .filter(|(owner, _)| **owner != agent)
            .flat_map(|(_, inboxes)| inboxes.live.keys().cloned())
            .collect()
    }

    fn publish(&mut self, agent: EntityId, snapshot: AgentInboxes) {
        if self.by_agent.get(&agent) != Some(&snapshot) {
            self.by_agent.insert(agent, snapshot);
        }
    }

    fn withdraw(&mut self, agent: EntityId) {
        self.by_agent.remove(&agent);
    }

    /// Test seam for the viewers that render from this registry (the
    /// sidebar): only pollers publish in production, so a viewer's tests
    /// publish a snapshot by hand.
    #[cfg(any(test, feature = "test-support"))]
    pub fn test_publish(&mut self, agent: EntityId, inboxes: AgentInboxes) {
        self.publish(agent, inboxes);
    }
}

pub(crate) struct AgentMailState {
    mailroom: Arc<Mailroom>,
    self_rig: String,
    applied_watch_interval: Option<u64>,
    /// When each live session last (re)entered this Zed, in UTC. Broadcasts
    /// older than a session's re-entry are skipped for it: a stopped thread
    /// the user clicks gets its old inbox name back, and without this gate
    /// `take_broadcasts`' ten-minute lookback would hand it every recent
    /// blast it was never part of, starting a turn behind the user's click.
    pub(crate) live_since: HashMap<acp_v2::SessionId, chrono::DateTime<chrono::Utc>>,
    /// Inbox-name overrides for mail-spawned threads (plan 053): the session
    /// → the requested inbox name it answers as. Pruned alongside
    /// `live_since`; the name also lives in the thread database (issue 082),
    /// so a later mail resumes the original `[M]` thread, which re-binds it.
    pub(crate) spawned_names: HashMap<acp_v2::SessionId, String>,
    /// Strong handles keeping mail-driven threads alive (plan 053): spawned
    /// threads and resumed threads have no panel view to own them, so without
    /// this the `AcpThread` release would clean the session up the moment the
    /// spawn/resume returns. Also the cap source for mail-driven threads.
    pub(crate) pinned_threads: HashMap<acp_v2::SessionId, Entity<acp_thread::AcpThread>>,
    /// Keep-alive pins for threads waiting on mail (issue 075): a thread that
    /// sent mail expecting a reply or a scheduled wake parks idle; if its
    /// panel view closes, the `AcpThread` release would remove the session and
    /// nothing would claim its inbox — the wake would sit parked until the
    /// user clicked the thread back open. The pin holds the `AcpThread` so the
    /// session stays live and the poller keeps delivering; it drops when the
    /// mail is claimed back into the inbox.
    pub(crate) waiting_pins: HashMap<acp_v2::SessionId, Entity<acp_thread::AcpThread>>,
    /// The donor keep-alive (the owner's "one boss awake"): one live session
    /// held so the wake-resume and mail-spawn paths always have a project to
    /// borrow. Without it, closing every thread view releases the last
    /// session, the project store empties, and parked mail can no longer wake
    /// anyone until the user clicks a thread open. The pick is arbitrary (any
    /// live session's project works); the pin itself keeps the session alive,
    /// so it is normally a one-time pick that survives view closes. Not a
    /// mail-driven thread: it consumes no spawn/resume budget slot.
    pub(crate) donor_pin: Option<(acp_v2::SessionId, Entity<acp_thread::AcpThread>)>,
    /// The cold-start host (issue 082): the project of the workspace whose
    /// connection created this agent. After a restart no session exists to
    /// pin as a donor, so wake-resume and mail-spawn borrow this project
    /// instead. Weak: the workspace owns it, and a closed window must not be
    /// kept alive by mail.
    pub(crate) home_project: Option<WeakEntity<Project>>,
    /// Issue 089/090: the scheduled spool as the poller last read it — inbox
    /// name → soonest due waking envelope still in `later/`. The waiting flag
    /// on the `AcpThread` is cleared by any mail claimed for the thread (a
    /// reply, an earlier wake of the same thread), so on its own it cannot say
    /// whether a wake is still armed; this can. Also what keeps a parked
    /// thread's pin up between such a clear and the next arm.
    pub(crate) scheduled: HashMap<String, chrono::DateTime<chrono::Utc>>,
    /// Issue 090: due, waking mail no thread delivered, inbox → first seen.
    pub(crate) undelivered: HashMap<String, chrono::DateTime<chrono::Utc>>,
    /// Issue 097: closes the resume/spawn budget while the model provider
    /// is rate-limiting mail-driven turns.
    pub(crate) admission_backoff: AdmissionBackoff,
    /// Set through [`request_mail_shutdown`]; the poller drops and stops
    /// re-arming pins when it is.
    shutdown_requested: Rc<std::cell::Cell<bool>>,
    _poller: Task<()>,
    _settings: Subscription,
}

/// How long a spawn waits for its `workspace:` target to open before falling
/// back to the incumbent host (issue 065).
const MAIL_WORKSPACE_OPEN_TIMEOUT: Duration = Duration::from_secs(30);

/// Opens a workspace for a mail `workspace:` target that no open project
/// covers, returning its project (issue 065: the `[M]` thread lands in the
/// named repository without a human opening a window). Registered by
/// `agent_ui`, which owns the workspace layer this crate cannot depend on.
#[derive(Clone)]
pub struct MailWorkspaceOpener(pub Rc<dyn Fn(PathBuf, &mut App) -> Task<Result<Entity<Project>>>>);

impl Global for MailWorkspaceOpener {}

/// What [`NativeAgent::spawn_mail_thread`] did with a spawn request.
enum MailSpawn {
    Spawned(acp_v2::SessionId),
    /// The target workspace is being opened; spawn once it resolves.
    OpeningWorkspace {
        target: PathBuf,
        open: Task<Result<Entity<Project>>>,
    },
}

const ADMISSION_BACKOFF_BASE: Duration = Duration::from_secs(30);
const ADMISSION_BACKOFF_MAX: Duration = Duration::from_secs(10 * 60);

/// Issue 097: admission control for mail-driven turns. A rate-limited turn
/// ends idle and releases its pin (issue 090), which used to free its slot
/// for the next due inbox at once — after a restart with hundreds of due
/// inboxes, every slot cycled through fresh 429s and the provider never got a
/// quiet window. While closed, no thread is resumed or spawned for mail;
/// already-live threads still get their mail and retry on their own schedule.
#[derive(Debug, Default)]
pub(crate) struct AdmissionBackoff {
    closed_until: Option<Instant>,
    consecutive_rate_limits: u32,
}

impl AdmissionBackoff {
    fn is_closed(&self, now: Instant) -> bool {
        self.closed_until.is_some_and(|until| now < until)
    }

    /// `rate_limit` is `Some(provider hint)` for a rate-limited turn.
    fn observe(&mut self, rate_limit: Option<Option<Duration>>, succeeded: bool, now: Instant) {
        match rate_limit {
            Some(retry_after) => {
                self.consecutive_rate_limits = self.consecutive_rate_limits.saturating_add(1);
                let exponent = self.consecutive_rate_limits.saturating_sub(1).min(16);
                let schedule = ADMISSION_BACKOFF_BASE
                    .saturating_mul(1u32 << exponent)
                    .min(ADMISSION_BACKOFF_MAX);
                let delay =
                    crate::jitter_retry_delay(schedule.max(retry_after.unwrap_or_default()));
                let until = now + delay;
                // Several turns fail in the same burst; the latest-reaching
                // window wins so one short hint cannot reopen the gate early.
                if self.closed_until.is_none_or(|current| current < until) {
                    log::warn!(
                        "agent-mail: [admission] provider rate limit #{}: no mail-driven \
                         resume/spawn for {delay:?}",
                        self.consecutive_rate_limits
                    );
                    self.closed_until = Some(until);
                }
            }
            None if succeeded => {
                self.consecutive_rate_limits = 0;
                self.closed_until = None;
            }
            None => {}
        }
    }
}

/// The mail budget's closing reason when the continuation census is full —
/// compared, not only logged: the boss inbox is exempt from this gate alone
/// (issue 144).
const CENSUS_CAP_CLOSED: &str = "the box is at its continuation-thread cap";

/// What one poller tick plans, snapshotted from the agent before any mail
/// I/O runs.
#[derive(Debug)]
struct TickPlan {
    /// `(session, inbox, broadcast cutoff)` for every live session.
    claims: Vec<(acp_v2::SessionId, String, chrono::DateTime<chrono::Utc>)>,
    live_entries: Vec<(String, &'static str, &'static str)>,
    inbox_names: Vec<String>,
    /// Slots left under `mail_spawn_thread_cap` when a host project exists.
    mail_budget: Option<usize>,
    /// The cap itself, for the stall summary (issue 104).
    cap: usize,
    /// This machine's rig name, for live-address disambiguation in the
    /// stall summary (issue 104).
    self_rig: String,
    spawn_enabled: bool,
    /// Inboxes another poller in this process has a live session on.
    live_elsewhere: HashSet<String>,
    /// Why `mail_budget` is `None`, for the stall log.
    budget_closed: Option<&'static str>,
}

/// Per-hop log gate (issue 090): a condition that persists every tick (due
/// mail nobody routes, a closed budget) is logged when it first appears and
/// then about once a minute, so a missed wake names its hop without flooding.
#[derive(Default)]
struct WakeDiagnostics {
    logged_at: HashMap<&'static str, u32>,
}

const WAKE_DIAGNOSTIC_INTERVAL_TICKS: u32 = 120;

impl WakeDiagnostics {
    fn log(
        &mut self,
        hop: &'static str,
        ticks: u32,
        level: log::Level,
        message: impl FnOnce() -> String,
    ) {
        let last = self
            .logged_at
            .get(hop)
            .copied()
            .unwrap_or(ticks.wrapping_sub(WAKE_DIAGNOSTIC_INTERVAL_TICKS));
        if ticks.wrapping_sub(last) < WAKE_DIAGNOSTIC_INTERVAL_TICKS {
            return;
        }
        self.logged_at.insert(hop, ticks);
        log::log!(level, "{}", message());
    }

    /// Records a hop as just logged without logging: a caller that printed
    /// the message itself (the stall full-list on membership change) still
    /// wants the interval gate to suppress the templated follow-up.
    fn mark(&mut self, hop: &'static str, ticks: u32) {
        self.logged_at.insert(hop, ticks);
    }
}

/// Issue 104: budget-stall reporting state. The full stalled-inbox list is
/// logged when the stall first appears and whenever its membership changes
/// (a newly stalled lane must be named); between those, one line per
/// `WAKE_DIAGNOSTIC_INTERVAL_TICKS` carries the streak and the cap instead
/// of re-printing every name every ~20 s.
#[derive(Default)]
struct StallSummary {
    /// First tick of the current stall; `None` while delivery is healthy.
    first_tick: Option<u32>,
    /// The stalled-inbox set as the last full report printed it.
    logged_names: Vec<String>,
}

impl StallSummary {
    fn reset(&mut self) {
        self.first_tick = None;
        self.logged_names.clear();
    }

    fn observe(
        &mut self,
        ticks: u32,
        names: &[String],
        cap: usize,
        reason: &str,
        live_names: &HashSet<String>,
        self_rig: &str,
        diagnostics: &mut WakeDiagnostics,
    ) {
        let first = *self.first_tick.get_or_insert(ticks);
        let mut names: Vec<String> = names.to_vec();
        names.sort();
        let changed = self.logged_names != names;
        let streak = streak_label(ticks.saturating_sub(first));
        // A stalled `zed-*` name whose suffix names a live inbox is a dead
        // spelling of a live lane (`zed-boss` vs `boss@amo`); print the live
        // address beside it so mail to the dead spelling is not chased.
        let mut collisions = 0usize;
        let disambiguated: Vec<String> = names
            .iter()
            .map(|name| match live_lane_address(name, live_names, self_rig) {
                Some(address) => {
                    collisions += 1;
                    format!("{name} (live: {address})")
                }
                None => name.clone(),
            })
            .collect();
        if changed {
            let collisions_note = if collisions > 0 {
                format!(", {collisions} name(s) colliding with a live lane")
            } else {
                String::new()
            };
            log::warn!(
                "agent-mail: [stall] {} due inbox(es) cannot be delivered: {reason} — cap {cap}, \
                 streak {streak}{collisions_note}: {disambiguated:?}",
                names.len(),
            );
            diagnostics.mark("budget", ticks);
        } else {
            let collisions_note = if collisions > 0 {
                format!(", {collisions} name(s) colliding with a live lane (see the first report)")
            } else {
                String::new()
            };
            diagnostics.log("budget", ticks, log::Level::Warn, || {
                format!(
                    "agent-mail: [stall] {} inboxes · streak {streak} · cap {cap} — {reason} · \
                     full inbox list in the first report{collisions_note}",
                    names.len()
                )
            });
        }
        self.logged_names = names;
    }
}

/// `zed-<name>` stalled while `<name>` is a live inbox here or elsewhere:
/// the stalled spelling is a dead variant of a live lane. Returns the live
/// address (`<base>@<rig>`) for the stall report.
fn live_lane_address(name: &str, live_names: &HashSet<String>, self_rig: &str) -> Option<String> {
    let base = name.strip_prefix("zed-")?;
    if base.is_empty() || !live_names.contains(base) {
        return None;
    }
    Some(format!("{base}@{self_rig}"))
}

/// Poll-tick count → `"<1 min"` / `"N min"` (one tick is MAIL_POLL_INTERVAL).
fn streak_label(ticks: u32) -> String {
    let secs = (ticks as u128 * MAIL_POLL_INTERVAL.as_millis()) / 1000;
    let mins = u64::try_from(secs / 60).unwrap_or(u64::MAX);
    if mins == 0 {
        "<1 min".to_string()
    } else {
        format!("{mins} min")
    }
}

/// How long an envelope has been sitting on this rig, for the retirement
/// age check (issue 104): scheduled mail ages from its due time (a wake
/// parked in `later/` for next month is not stale, it is armed), plain mail
/// from its send time. `None` when neither timestamp parses — the row is
/// never retired on a maybe.
fn envelope_age(envelope: &Envelope) -> Option<chrono::Duration> {
    let activity = envelope.deliver_at.as_deref().unwrap_or(&envelope.sent_at);
    let activity = chrono::DateTime::parse_from_rfc3339(activity).ok()?;
    Some(chrono::Utc::now().signed_duration_since(activity))
}

/// One inbox's rows in the scheduled spool, as the arm leg and the sidebar
/// read them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SpoolWake {
    /// When the soonest waking envelope comes due.
    soonest: chrono::DateTime<chrono::Utc>,
    /// When the soonest envelope due beyond the current tick comes due: the
    /// row the arm leg may act on. One due within the tick is promoted and
    /// delivered instead, and arming it would leave a phantom Waiting state
    /// racing the delivery.
    beyond_tick: Option<chrono::DateTime<chrono::Utc>>,
}

/// The scheduled spool for `names`: for each inbox that could be read, its
/// armed wake — `None` when the inbox holds no waking row. An fyi row never
/// wakes anyone, so it arms nothing and shows no indicator. An inbox whose
/// `later/` could not be read is absent, so a transient read error never reads
/// as "the wake is gone". Each inbox is read on its own (not in one batch)
/// because `scheduled` returns envelopes without the inbox they came from, and
/// a `*@rig` envelope is filed under the inbox it resolved to while still
/// addressed `*@rig`.
fn spool_wakes(mailroom: &Mailroom, names: &[String]) -> HashMap<String, Option<SpoolWake>> {
    let arm_after = mailroom.now() + MAIL_POLL_INTERVAL;
    let mut wakes = HashMap::default();
    for name in names {
        let spool = mailroom.scheduled(std::slice::from_ref(name));
        let mut wake: Option<SpoolWake> = None;
        for envelope in spool {
            if envelope.mode == MailMode::Fyi {
                continue;
            }
            let Some(due) = envelope
                .deliver_at
                .as_deref()
                .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
                .map(|due| due.with_timezone(&chrono::Utc))
            else {
                continue;
            };
            let wake = wake.get_or_insert(SpoolWake {
                soonest: due,
                beyond_tick: None,
            });
            if due < wake.soonest {
                wake.soonest = due;
            }
            if due > arm_after && wake.beyond_tick.is_none_or(|armed| due < armed) {
                wake.beyond_tick = Some(due);
            }
        }
        wakes.insert(name.clone(), wake);
    }
    wakes
}

impl AgentMailState {
    /// Mail is on only where agent-mail is set up (`~/.agent-mail/rigs.json`),
    /// so machines without it pay nothing. Tests opt in with [`Self::start`].
    pub(crate) fn start_if_installed(cx: &mut Context<NativeAgent>) -> Option<Self> {
        if cfg!(any(test, feature = "test-support")) {
            return None;
        }
        let mailroom = Mailroom::from_env().ok()?;
        let self_rig = mailroom.rigs().ok()?.self_rig;
        Some(Self::start(mailroom, self_rig, cx))
    }

    pub(crate) fn start(
        mailroom: Mailroom,
        self_rig: String,
        cx: &mut Context<NativeAgent>,
    ) -> Self {
        let mailroom = Arc::new(mailroom);
        let agent_id = cx.entity_id();
        let shutdown_requested = Rc::new(std::cell::Cell::new(false));
        SHUTDOWN_REQUESTED.with(|requests| {
            requests
                .borrow_mut()
                .insert(agent_id, shutdown_requested.clone());
        });
        if !cx.has_global::<MailInboxes>() {
            cx.set_global(MailInboxes::default());
        }
        // A dead poller must stop claiming its inboxes the moment it dies, or
        // every other poller in this process reads them as another agent's
        // live sessions and never delivers their wakes.
        cx.on_release(move |_agent, cx| {
            SHUTDOWN_REQUESTED.with(|requests| {
                requests.borrow_mut().remove(&agent_id);
            });
            if cx.has_global::<MailInboxes>() {
                cx.update_global::<MailInboxes, ()>(|inboxes, _| inboxes.withdraw(agent_id));
            }
        })
        .detach();
        let poller = cx.spawn({
            let mailroom = mailroom.clone();
            async move |this, cx| {
                let mut ticks: u32 = 0;
                let mut unresolved: HashMap<String, UnresolvedProbe> = HashMap::default();
                let mut diagnostics = WakeDiagnostics::default();
                let mut stall = StallSummary::default();
                let mut census_at_cap = false;
                loop {
                    cx.background_executor().timer(MAIL_POLL_INTERVAL).await;
                    ticks = ticks.wrapping_add(1);
                    // Issue 124 wake-delivery admission: resuming a thread for
                    // its mail starts a turn, so the box's continuation cap
                    // gates it before the turn, not only at the turn's end. A
                    // missing or stale snapshot admits.
                    if ticks.is_multiple_of(SCHEDULED_RECONCILE_TICKS) {
                        let home = mailroom.home().to_path_buf();
                        let at_cap = cx
                            .background_spawn(async move {
                                agent_mail::census::read_fresh_snapshot(
                                    &home,
                                    chrono::Utc::now().timestamp(),
                                )
                                .is_some_and(|census| {
                                    // Mail resumes start native threads: only
                                    // the GLM lane gates them (issue 143).
                                    census.lane_at_cap(agent_mail::census::Provider::Glm)
                                })
                            })
                            .await;
                        if at_cap != census_at_cap {
                            log::info!(
                                "agent-mail: [admission] continuation cap {} — mail-driven resumes {}",
                                if at_cap { "reached" } else { "cleared" },
                                if at_cap { "wait in their inboxes" } else { "resume" }
                            );
                        }
                        census_at_cap = at_cap;
                    }
                    // Retry mail parked for unreachable rigs about once a minute.
                    if ticks.is_multiple_of(OUTBOX_FLUSH_TICKS) {
                        let mailroom = mailroom.clone();
                        cx.background_spawn(async move { mailroom.flush_outbox() })
                            .detach();
                    }
                    // Issues 080/089: read the scheduled spool before anything
                    // else, so the session prune below and the arm leg work off
                    // the same picture. Every inbox holding parked rows is read
                    // — live or not — so a wake armed through the CLI lane for a
                    // thread that is not live is visible too.
                    if ticks.is_multiple_of(SCHEDULED_RECONCILE_TICKS) {
                        let live = this
                            .update(cx, |agent, _| agent.mail_live_inboxes())
                            .ok();
                        let Some(live) = live else {
                            break;
                        };
                        let scheduled_names = cx
                            .background_spawn({
                                let mailroom = mailroom.clone();
                                async move { mailroom.scheduled_inboxes() }
                            })
                            .await;
                        let spool = cx
                            .background_spawn({
                                let mailroom = mailroom.clone();
                                let scheduled_names = scheduled_names.clone();
                                async move { spool_wakes(&mailroom, &scheduled_names) }
                            })
                            .await;
                        let Ok(()) = this.update(cx, |agent, cx| {
                            agent.reconcile_scheduled_wakes(&live, &scheduled_names, spool, cx)
                        }) else {
                            break;
                        };
                    }
                    // Sync the per-session liveness cutoffs with the session
                    // set: sessions that closed are pruned, sessions that
                    // appeared (a new thread, or a stopped thread the user
                    // just clicked back open) re-enter at `now`, so they
                    // claim only broadcasts sent from then on.
                    let Ok(Some(plan)) = this.update(cx, |agent, cx| {
                        let Some(state) = agent.agent_mail.as_mut() else {
                            return None;
                        };
                        let shutting_down = state.shutdown_requested.get();
                        if shutting_down {
                            state.donor_pin = None;
                            state.pinned_threads.clear();
                            state.waiting_pins.clear();
                        }
                        let now = chrono::Utc::now();
                        state
                            .live_since
                            .retain(|session_id, _| agent.sessions.contains_key(session_id));
                        state
                            .spawned_names
                            .retain(|session_id, _| agent.sessions.contains_key(session_id));
                        // A mail-driven pin (a spawned or resumed thread) is a
                        // keep-alive for work in flight, not a lease: once the
                        // thread is idle and expects no mail, releasing it is
                        // what gives the resume budget its slot back. Held
                        // forever (issue 090), each resume burned one of
                        // `mail_spawn_thread_cap` for the agent's lifetime,
                        // and past the cap every later due wake sat unclaimed
                        // until the user opened the thread by hand.
                        // Issue 104: the cap counts threads with a turn in
                        // flight only (`status != Idle`). A thread parked idle
                        // on an armed wake used to hold its slot too — with
                        // dozens of stale lanes re-arming wakes, the cap
                        // saturated with threads running no turns and every
                        // due delivery stalled behind them (the box-wide
                        // "lanes appear stale" report). The keep-alive for
                        // those parked threads lives in `waiting_pins`
                        // (issue 075), so nothing is released that a wake
                        // still needs; concurrent turns stay bounded by the
                        // cap, which is the model-pool guard issue 099 added.
                        state.pinned_threads.retain(|session_id, pin| {
                            agent.sessions.contains_key(session_id)
                                && pin.read(cx).status() != ThreadStatus::Idle
                        });
                        state.waiting_pins.retain(|session_id, pin| {
                            // The pin outlives the flag: any mail claimed for the
                            // thread clears `is_waiting_for_mail` while later
                            // rows are still armed, and dropping the pin in that
                            // gap released a view-less thread (its wake then
                            // needed the resume path, or a click).
                            let inbox = state
                                .spawned_names
                                .get(session_id)
                                .cloned()
                                .unwrap_or_else(|| native_thread_mail_name(session_id));
                            let armed = state.scheduled.contains_key(&inbox);
                            agent.sessions.contains_key(session_id)
                                && (pin.read(cx).is_waiting_for_mail()
                                    || pin.read(cx).status() != ThreadStatus::Idle
                                    || armed)
                        });
                            // The donor keep-alive: re-pick only when the last
                            // one is gone. The pin holds its session's
                            // `AcpThread`, so its release cannot fire while the
                            // pin lives; the session can only vanish through
                            // this prune, after which the next tick re-pins
                            // while any session remains.
                            if !shutting_down
                                && state
                                    .donor_pin
                                    .as_ref()
                                    .is_none_or(|(session_id, _)| {
                                        !agent.sessions.contains_key(session_id)
                                    })
                            {
                                state.donor_pin = agent.sessions.keys().next().cloned().and_then(
                                    |session_id| {
                                        agent.sessions.get(&session_id).and_then(|session| {
                                            session
                                                .acp_thread
                                                .upgrade()
                                                .map(|acp_thread| (session_id, acp_thread))
                                        })
                                    },
                                );
                            }
                            let mut claims = Vec::new();
                            let mut live_entries = Vec::new();
                            let mut inbox_names = Vec::new();
                            for (session_id, session) in &agent.sessions {
                                let inbox = state
                                    .spawned_names
                                    .get(session_id)
                                    .cloned()
                                    .unwrap_or_else(|| native_thread_mail_name(session_id));
                                let cutoff =
                                    *state.live_since.entry(session_id.clone()).or_insert(now);
                                let (status, kind) = live_status(session, cx);
                                claims.push((session_id.clone(), inbox.clone(), cutoff));
                                live_entries.push((inbox.clone(), status, kind));
                                inbox_names.push(inbox);
                            }
                            let has_host = !agent.sessions.is_empty()
                                || state
                                    .home_project
                                    .as_ref()
                                    .is_some_and(|project| project.upgrade().is_some());
                            let fork_settings = AgentSettings::get_global(cx).fork.clone();
                            let spawn_enabled = fork_settings.agent_mail_spawn_threads;
                            let cap = fork_settings.mail_spawn_thread_cap;
                            let self_rig = state.self_rig.clone();
                            let budget_closed = if shutting_down {
                                Some("the connection's owner released")
                            } else if !has_host {
                                Some("no open project to host a thread")
                            } else if state.pinned_threads.len() >= fork_settings.mail_spawn_thread_cap
                            {
                                Some("the mail-thread cap is reached")
                            } else if state.admission_backoff.is_closed(Instant::now()) {
                                Some("the model provider is rate-limiting mail-driven turns")
                            } else if census_at_cap {
                                Some(CENSUS_CAP_CLOSED)
                            } else {
                                None
                            };
                            let mail_budget = budget_closed.is_none().then_some(
                                fork_settings.mail_spawn_thread_cap - state.pinned_threads.len(),
                            );
                            let live_elsewhere = cx
                                .global::<MailInboxes>()
                                .live_elsewhere(cx.entity_id());
                            agent.publish_mail_inboxes(cx);
                            Some(TickPlan {
                                claims,
                                live_entries,
                                inbox_names,
                                mail_budget,
                                cap,
                                self_rig,
                                spawn_enabled,
                                live_elsewhere,
                                budget_closed,
                            })
                        })
                    else {
                        break;
                    };
                    let TickPlan {
                        claims,
                        live_entries,
                        inbox_names,
                        mail_budget,
                        cap,
                        self_rig,
                        spawn_enabled,
                        live_elsewhere,
                        budget_closed,
                    } = plan;
                    // The liveness registry backs deliver-time `*@rig`
                    // resolution (issue 046): refresh every ~5 s, prune what
                    // no poller (here or elsewhere) keeps fresh.
                    let (live_mailroom, entries) = (mailroom.clone(), live_entries);
                    cx.background_spawn(async move {
                        if ticks.is_multiple_of(LIVE_REFRESH_TICKS) {
                            live_mailroom.prune_stale_live_entries();
                        }
                        for (name, status, kind) in entries {
                            live_mailroom.write_live_entry(&name, status, kind, agent_mail::census::Provider::Glm);
                        }
                    })
                    .detach();
                    // Plan 053 + issues 075/082: mail waiting in an inbox no
                    // live session claims names a thread that is not live.
                    // A name that resolves to a saved thread (`zed-<id>`, or
                    // a persisted `[M]` name) resumes it — the address names
                    // that thread, so this is not opt-in. Any other name is
                    // a thread that does not exist yet: spawned when
                    // `agent_mail_spawn_threads` is on, else parked. Both
                    // share the cap and need a host project (mail_budget is
                    // None without one); fyi-only batches never wake anyone.
                    // Discovery precedes the claim, so a spawn or resume that
                    // fails on the next tick's retry never drops mail already
                    // claimed.
                    // Hop `discover`: due, waking mail for inboxes no live
                    // session of this agent claims. Discovery runs whatever the
                    // budget says, because its scan is also what promotes due
                    // `later/` rows and what names the orphans a closed budget
                    // leaves undelivered.
                    let pending = {
                        let mailroom = mailroom.clone();
                        let live_names = inbox_names.clone();
                        let live_elsewhere = live_elsewhere.clone();
                        cx.background_spawn(async move {
                            discover_orphan_targets(&mailroom, &live_names, &live_elsewhere)
                        })
                        .await
                    };
                    unresolved.retain(|name, _| pending.contains(name));
                    if !pending.is_empty() {
                        diagnostics.log(
                            "discover",
                            ticks,
                            log::Level::Info,
                            || {
                                format!(
                                    "agent-mail: [discover] due mail waits for {} inbox(es) no live \
                                     thread of this agent claims: {pending:?}",
                                    pending.len()
                                )
                            },
                        );
                    }
                    let candidates = pending
                        .iter()
                        .filter(|name| {
                            unresolved
                                .get(*name)
                                .is_none_or(|probe| probe.is_due(ticks))
                        })
                        .cloned()
                        .collect::<Vec<_>>();
                    let (resume_targets, spawn_targets) = if let Some(budget) = mail_budget {
                        // Delivery is possible again — the stall (if any) is over.
                        stall.reset();
                        resolve_route_retire(
                            cx,
                            &mailroom,
                            candidates,
                            spawn_enabled,
                            budget,
                            &mut unresolved,
                            ticks,
                        )
                        .await
                    } else {
                        // Hop `budget`: the gate was closed, so delivery cannot
                        // run. Named here because this is where a due wake used
                        // to die without a trace (issue 090). Resolution and
                        // retirement still run below (budget 0) — they cost no
                        // turn — so the summary names the stalled lanes and
                        // stale inboxes drain even while every slot is held
                        // (issue 104).
                        // Issue 144: the boss lane re-fires every other lane,
                        // so the continuation cap never parks its wake — a
                        // capped box must keep its recovery driver. Every
                        // other gate (no host, mail-thread cap, rate-limit
                        // backoff) still binds it.
                        let boss_exempt = budget_closed == Some(CENSUS_CAP_CLOSED)
                            && candidates.iter().any(|name| name == agent_mail::BOSS_INBOX);
                        let candidates = if boss_exempt {
                            candidates
                                .into_iter()
                                .filter(|name| name != agent_mail::BOSS_INBOX)
                                .collect()
                        } else {
                            candidates
                        };
                        let boss_targets = if boss_exempt {
                            resolve_route_retire(
                                cx,
                                &mailroom,
                                vec![agent_mail::BOSS_INBOX.to_string()],
                                spawn_enabled,
                                1,
                                &mut unresolved,
                                ticks,
                            )
                            .await
                        } else {
                            (Vec::new(), Vec::new())
                        };
                        if pending.is_empty() {
                            stall.reset();
                        } else {
                            let live: HashSet<String> = inbox_names
                                .iter()
                                .chain(live_elsewhere.iter())
                                .cloned()
                                .collect();
                            if let Some(reason) = budget_closed {
                                stall.observe(
                                    ticks,
                                    &pending,
                                    cap,
                                    reason,
                                    &live,
                                    &self_rig,
                                    &mut diagnostics,
                                );
                            }
                            resolve_route_retire(
                                cx,
                                &mailroom,
                                candidates,
                                spawn_enabled,
                                0,
                                &mut unresolved,
                                ticks,
                            )
                            .await;
                        }
                        boss_targets
                    };
                    let inbox_by_session: HashMap<acp_v2::SessionId, String> = claims
                        .iter()
                        .map(|(session_id, inbox, _)| (session_id.clone(), inbox.clone()))
                        .collect();
                    let claimed = if claims.is_empty() {
                        Vec::new()
                    } else {
                        let mailroom = mailroom.clone();
                        cx.background_spawn(async move { claim_inboxes(&mailroom, claims) })
                            .await
                    };
                    for (session_id, mail) in &claimed {
                        log::info!(
                            "agent-mail: [claim] {} envelope(s) claimed for live session {session_id}",
                            mail.len()
                        );
                    }
                    // Issue 152: the delivery ack. These rows are headed into a
                    // live thread's mailbox this tick; without the stamp they
                    // re-queue at CLAIMED_WAKE_STALE (another turn for handled
                    // work) and expire dead-lettered if a re-claim is missed.
                    // Spawn and resume claims stay unstamped: a failed spawn or
                    // resume drops its mail today and re-claims on the next
                    // pass — the requeue is that path's recovery.
                    if !claimed.is_empty() {
                        let stamp_rows: Vec<(String, Vec<String>)> = claimed
                            .iter()
                            .filter_map(|(session_id, mail)| {
                                let inbox = inbox_by_session.get(session_id)?;
                                let ids: Vec<String> = mail
                                    .iter()
                                    .filter(|envelope| envelope.deliver_at.is_some())
                                    .map(|envelope| envelope.id.clone())
                                    .collect();
                                (!ids.is_empty()).then(|| (inbox.clone(), ids))
                            })
                            .collect();
                        if !stamp_rows.is_empty() {
                            let mailroom = mailroom.clone();
                            cx.background_spawn(async move {
                                for (inbox, ids) in stamp_rows {
                                    mailroom.mark_wake_delivered(&inbox, &ids);
                                }
                            })
                            .detach();
                        }
                    }
                    let claimed_spawns = if spawn_targets.is_empty() {
                        Vec::new()
                    } else {
                        let mailroom = mailroom.clone();
                        cx.background_spawn(async move {
                            spawn_targets
                                .into_iter()
                                .filter_map(|name| {
                                    mailroom
                                        .claim(std::slice::from_ref(&name))
                                        .ok()
                                        .filter(|mail| !mail.is_empty())
                                        .map(|mail| (name, mail))
                                })
                                .collect::<Vec<_>>()
                        })
                        .await
                    };
                    // A resume claims its inbox only once a project can host
                    // the thread: claimed mail that then finds no host cannot
                    // be put back (a claim is a `new/` → `cur/` rename), so
                    // the host check belongs before the claim, not after it.
                    let resume_targets = match this.update(cx, |agent, cx| {
                        agent.hostable_resumes(resume_targets, cx)
                    }) {
                        Ok(targets) => targets,
                        Err(_) => break,
                    };
                    let claimed_resumes = if resume_targets.is_empty() {
                        Vec::new()
                    } else {
                        let mailroom = mailroom.clone();
                        cx.background_spawn(async move {
                            resume_targets
                                .into_iter()
                                .filter_map(|target| {
                                    let inbox = target.inbox.clone();
                                    mailroom
                                        .claim(std::slice::from_ref(&inbox))
                                        .ok()
                                        .filter(|mail| !mail.is_empty())
                                        .map(|mail| (target, mail))
                                })
                                .collect::<Vec<_>>()
                        })
                        .await
                    };
                    // Claimed mail has left the spool. Re-read just the
                    // inboxes this tick touched so the snapshot — and the pin
                    // and the sidebar row that derive from it — never outlive
                    // the wake it describes; the periodic reconcile alone would
                    // let a delivered wake read as armed for up to its cadence.
                    let touched = claimed
                        .iter()
                        .filter_map(|(session_id, _)| inbox_by_session.get(session_id).cloned())
                        .chain(claimed_spawns.iter().map(|(name, _)| name.clone()))
                        .chain(claimed_resumes.iter().map(|(target, _)| target.inbox.clone()))
                        .collect::<Vec<_>>();
                    if !touched.is_empty() {
                        let touched_for_spool = touched.clone();
                        let spool = cx
                            .background_spawn({
                                let mailroom = mailroom.clone();
                                async move { spool_wakes(&mailroom, &touched_for_spool) }
                            })
                            .await;
                        let Ok(()) = this.update(cx, |agent, cx| {
                            agent.refresh_scheduled_wakes(spool, cx)
                        }) else {
                            break;
                        };
                    }
                    // Hop `route` outcome: which due orphans got no deliverer
                    // this tick, so the sidebar can flag a wake that has been
                    // overdue past the grace.
                    let unrouted = pending
                        .into_iter()
                        .filter(|inbox| {
                            !claimed_spawns.iter().any(|(name, _)| name == inbox)
                                && !claimed_resumes.iter().any(|(target, _)| &target.inbox == inbox)
                        })
                        .collect::<Vec<_>>();
                    let Ok(()) =
                        this.update(cx, |agent, cx| agent.record_undelivered(&unrouted, cx))
                    else {
                        break;
                    };
                    if claimed.is_empty() && claimed_spawns.is_empty() && claimed_resumes.is_empty()
                    {
                        continue;
                    }
                    let Ok((mut deliveries, resume_tasks, opening)) = this.update(cx, |agent, cx| {
                        let mut deliveries = Vec::new();
                        let mut opening = Vec::new();
                        for (name, mail) in claimed_spawns {
                            let message_count = mail.len();
                            let (workspace, mail) = extract_workspace_target(mail);
                            match agent.spawn_mail_thread(&name, workspace.as_deref(), cx) {
                                Some(MailSpawn::OpeningWorkspace { target, open }) => {
                                    opening.push((name, mail, target, open));
                                }
                                Some(MailSpawn::Spawned(session_id)) => {
                                    log::info!(
                                        "agent-mail: [spawn] thread {session_id} spawned for inbox {name}"
                                    );
                                    if let Some(delivery) =
                                        agent.post_agent_mail(&session_id, mail, cx)
                                    {
                                        deliveries.push(delivery);
                                    }
                                }
                                None => log::error!(
                                    "agent-mail: could not spawn a thread for inbox {name}; \
                                     dropping {message_count} message(s)"
                                ),
                            }
                        }
                        let resume_tasks = claimed_resumes
                            .into_iter()
                            .filter_map(|(target, mail)| {
                                let inbox = target.inbox.clone();
                                let message_count = mail.len();
                                match agent.open_saved_mail_thread(&target, cx) {
                                    Some(task) => {
                                        log::info!(
                                            "agent-mail: [resume] opening saved thread {} for inbox {inbox}",
                                            target.session_id
                                        );
                                        Some((target, mail, task))
                                    }
                                    None => {
                                        log::error!(
                                            "agent-mail: [stall] no host project for inbox {inbox}; \
                                             dropping {message_count} claimed message(s)"
                                        );
                                        None
                                    }
                                }
                            })
                            .collect::<Vec<_>>();
                        deliveries.extend(claimed.into_iter().filter_map(|(session_id, mail)| {
                            agent.post_agent_mail(&session_id, mail, cx)
                        }));
                        (deliveries, resume_tasks, opening)
                    }) else {
                        break;
                    };
                    for (target, mail, task) in resume_tasks {
                        let inbox = target.inbox.clone();
                        match task.await {
                            Ok(acp_thread) => {
                                let delivery = this.update(cx, |agent, cx| {
                                    if let Some(name) = target.name_override.clone()
                                        && let Some(state) = agent.agent_mail.as_mut()
                                    {
                                        state
                                            .spawned_names
                                            .insert(target.session_id.clone(), name);
                                    }
                                    agent.pin_mail_thread(&target.session_id, acp_thread);
                                    agent.post_agent_mail(&target.session_id, mail, cx)
                                });
                                match delivery {
                                    Ok(Some(delivery)) => deliveries.push(delivery),
                                    Ok(None) => {}
                                    Err(error) => {
                                        log::error!(
                                            "agent-mail: [deliver] agent released while resuming \
                                             inbox {inbox}: {error:#}"
                                        );
                                        break;
                                    }
                                }
                            }
                            Err(error) => log::error!(
                                "agent-mail: [resume] could not resume the saved thread for inbox \
                                 {inbox}; dropping {} message(s): {error:#}",
                                mail.len()
                            ),
                        }
                    }
                    // Issue 065: spawns whose `workspace:` target needed a window
                    // opened first. A failed or slow open falls back to the
                    // incumbent host so the claimed mail is never dropped.
                    for (name, mail, target, open) in opening {
                        let timeout = cx.background_executor().timer(MAIL_WORKSPACE_OPEN_TIMEOUT);
                        let project = futures::select_biased! {
                            project = open.fuse() => project,
                            _ = timeout.fuse() => Err(anyhow::anyhow!(
                                "timed out after {MAIL_WORKSPACE_OPEN_TIMEOUT:?}"
                            )),
                        };
                        let delivery = this.update(cx, |agent, cx| {
                            let session_id = match project {
                                Ok(project) => Some(agent.spawn_mail_thread_on(
                                    &name,
                                    project,
                                    PathList::new(&[target.as_path()]),
                                    cx,
                                )),
                                Err(error) => {
                                    log::warn!(
                                        "agent-mail: could not open workspace {target:?} for \
                                         [M] {name} ({error:#}); spawning in the incumbent host"
                                    );
                                    agent.mail_host(&PathList::default(), cx).map(
                                        |(project, dirs)| {
                                            agent.spawn_mail_thread_on(&name, project, dirs, cx)
                                        },
                                    )
                                }
                            };
                            match session_id {
                                Some(session_id) => agent.post_agent_mail(&session_id, mail, cx),
                                None => {
                                    log::error!(
                                        "agent-mail: no host for inbox {name}; dropping {} \
                                         message(s)",
                                        mail.len()
                                    );
                                    None
                                }
                            }
                        });
                        match delivery {
                            Ok(Some(delivery)) => deliveries.push(delivery),
                            Ok(None) => {}
                            Err(_) => break,
                        }
                    }
                    for delivery in deliveries {
                        let turn = cx.update(|cx| delivery.start(cx));
                        let this = this.clone();
                        cx.spawn(async move |cx| {
                            let result = turn.await;
                            let rate_limit = match &result {
                                Ok(_) => None,
                                Err(error) => {
                                    log::error!("agent-mail: [deliver] mail turn failed: {error:#}");
                                    rate_limit_retry_after(error)
                                }
                            };
                            this.update(cx, |agent, _| {
                                if let Some(state) = agent.agent_mail.as_mut() {
                                    state
                                        .admission_backoff
                                        .observe(rate_limit, result.is_ok(), Instant::now());
                                }
                            })
                            .ok();
                        })
                        .detach();
                    }
                }
            }
        });
        let settings = cx.observe_global::<SettingsStore>(|agent, cx| {
            if let Some(state) = agent.agent_mail.as_mut() {
                state.apply_watch_interval(cx);
            }
        });
        let mut state = Self {
            mailroom,
            self_rig,
            applied_watch_interval: None,
            live_since: HashMap::default(),
            spawned_names: HashMap::default(),
            pinned_threads: HashMap::default(),
            waiting_pins: HashMap::default(),
            donor_pin: None,
            home_project: None,
            scheduled: HashMap::default(),
            undelivered: HashMap::default(),
            admission_backoff: AdmissionBackoff::default(),
            shutdown_requested,
            _poller: poller,
            _settings: settings,
        };
        state.apply_watch_interval(cx);
        state
    }

    /// Pushes `agent_mail_watch_interval_minutes` to the orchestrator rig
    /// when it is set and differs from what this Zed last applied.
    fn apply_watch_interval(&mut self, cx: &mut Context<NativeAgent>) {
        let Some(minutes) = AgentSettings::get_global(cx)
            .fork
            .agent_mail_watch_interval_minutes
        else {
            return;
        };
        if self.applied_watch_interval == Some(minutes) {
            return;
        }
        self.applied_watch_interval = Some(minutes);
        let mailroom = self.mailroom.clone();
        cx.background_spawn(async move { mailroom.set_orchestrator_interval(minutes) })
            .detach_and_log_err(cx);
    }
}

/// The address a saved native thread answers mail at (`zed-<id>@<rig>`),
/// for when no live [`NativeAgent`] can report a mail-spawned name override.
/// `None` where agent-mail is not set up on this machine.
pub fn saved_thread_mail_address(session_id: &acp_v2::SessionId) -> Option<String> {
    let self_rig = Mailroom::from_env().ok()?.rigs().ok()?.self_rig;
    Some(format!(
        "{}@{self_rig}",
        native_thread_mail_name(session_id)
    ))
}

/// This machine's rig name from `rigs.json`. The read is uncached I/O, so
/// render-path callers must cache the result rather than call this per frame.
pub fn self_rig() -> Option<String> {
    Some(Mailroom::from_env().ok()?.rigs().ok()?.self_rig)
}

/// A native thread's inbox name, stable for the session's lifetime.
pub fn native_thread_mail_name(session_id: &acp_v2::SessionId) -> String {
    let short = session_id
        .0
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(8)
        .collect::<String>();
    format!("zed-{short}")
}

/// The liveness-registry view of a session (issue 046): `"idle"` vs
/// `"generating"`, plus `"thread"` vs `"subagent"` so `*@rig` resolution can
/// prefer free top-level threads over free subagents.
fn live_status(session: &Session, cx: &App) -> (&'static str, &'static str) {
    let status = match session
        .acp_thread
        .upgrade()
        .map(|acp_thread| acp_thread.read(cx).status())
    {
        None | Some(ThreadStatus::Idle) => "idle",
        Some(_) => "generating",
    };
    let kind = if session.thread.read(cx).is_subagent() {
        "subagent"
    } else {
        "thread"
    };
    (status, kind)
}

/// `name@rig` targets go through agent-mail. Thread titles that merely contain
/// an `@` (spaces, punctuation) stay local because they aren't valid addresses.
pub(crate) fn is_mail_address(to: &str) -> bool {
    to.contains('@') && Address::parse(to.trim()).is_ok()
}

/// The inbox on this rig a address names, or `None` when it names another
/// rig or the shared `*@rig` fallback (resolved to an inbox only at delivery).
fn local_inbox_name(address: &Address, self_rig: Option<&str>) -> Option<String> {
    let self_rig = self_rig?;
    let rig = address.rig.as_deref().unwrap_or(self_rig);
    (rig == self_rig && address.name != ANY_NAME).then(|| address.name.clone())
}

fn claim_inboxes(
    mailroom: &Mailroom,
    inboxes: Vec<(acp_v2::SessionId, String, chrono::DateTime<chrono::Utc>)>,
) -> Vec<(acp_v2::SessionId, Vec<Envelope>)> {
    inboxes
        .into_iter()
        .filter_map(|(session_id, name, cutoff)| {
            let reader = name.clone();
            let names = [name];
            if !mailroom.has_mail(&names) && !mailroom.has_broadcast(&reader) {
                return None;
            }
            match mailroom.claim(&names) {
                Ok(mut mail) => {
                    mail.extend(mailroom.take_broadcasts_since(&reader, cutoff));
                    (!mail.is_empty()).then_some((session_id, mail))
                }
                Err(error) => {
                    log::error!("agent-mail: claiming mail for {session_id} failed: {error:#}");
                    None
                }
            }
        })
        .collect()
}

/// Inbox names holding waking mail that no live session claims — here or in
/// any other agent of this process — each one asking for a thread that is not
/// live (resume) or does not exist yet (spawn).
fn discover_orphan_targets(
    mailroom: &Mailroom,
    live_names: &[String],
    live_elsewhere: &HashSet<String>,
) -> Vec<String> {
    orphan_names(mailroom, live_names, live_elsewhere)
        .into_iter()
        .filter(|name| has_waking_mail(mailroom, name))
        .collect()
}

/// Re-probe schedule for an orphan inbox that resolved to no saved thread
/// (issue 082): an empty thread is never saved and a deleted one is gone, so
/// its mail can sit in `new/` indefinitely; doubling the gap per miss keeps
/// the poller from querying the thread database for it every tick, while a
/// thread saved later is still found within the ceiling.
#[derive(Debug, Clone, Copy)]
struct UnresolvedProbe {
    misses: u32,
    next_tick: u32,
}

impl UnresolvedProbe {
    fn is_due(&self, tick: u32) -> bool {
        tick.wrapping_sub(self.next_tick) < u32::MAX / 2
    }

    fn record_miss(previous: Option<Self>, tick: u32) -> Self {
        let misses = previous.map_or(1, |probe| probe.misses.saturating_add(1));
        let gap = 1u32
            .checked_shl(misses.min(31))
            .unwrap_or(u32::MAX)
            .min(MAX_UNRESOLVED_BACKOFF_TICKS);
        Self {
            misses,
            next_tick: tick.wrapping_add(gap),
        }
    }
}

/// The resolve hop (issue 082) plus the retire hop (issue 104): each due
/// orphan candidate either names a saved thread (resume), may spawn, or
/// backs off as unresolvable — and waking mail whose newest row has sat
/// past the retirement age with no saved thread answering is archived out
/// of the due scan. Runs whatever the budget says: a closed cap must not
/// stop stale inboxes from draining, only turns from starting.
async fn resolve_route_retire(
    cx: &mut AsyncApp,
    mailroom: &Mailroom,
    candidates: Vec<String>,
    spawn_enabled: bool,
    budget: usize,
    unresolved: &mut HashMap<String, UnresolvedProbe>,
    ticks: u32,
) -> (Vec<SavedThreadTarget>, Vec<String>) {
    if candidates.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let Ok(resolved) = lookup_saved_threads(cx, candidates.clone()).await else {
        // The thread database is unreadable: nothing is resolvable, so
        // nothing is retireable either — retry next tick.
        log::error!("agent-mail: [resolve] looking up saved threads failed");
        return (Vec::new(), Vec::new());
    };
    for target in &resolved {
        log::info!(
            "agent-mail: [resolve] inbox {} names saved thread {}",
            target.inbox,
            target.session_id
        );
    }
    let resolved_names: HashSet<&String> = resolved.iter().map(|target| &target.inbox).collect();
    for name in candidates
        .iter()
        .filter(|name| !resolved_names.contains(*name))
    {
        let mail = mailroom.peek(std::slice::from_ref(name));
        if !mail.is_empty()
            && mail.iter().all(|envelope| {
                envelope_age(envelope).is_some_and(|age| age >= MAIL_RETIRE_MIN_AGE)
            })
            && let Ok(rows) = mailroom.retire_inbox(name)
            && rows > 0
        {
            unresolved.remove(name);
            log::warn!(
                "agent-mail: [retire] inbox {name} held {rows} waking row(s) with no saved \
                 thread, newest older than {} days — moved to dead/ (archived, never deleted)",
                MAIL_RETIRE_MIN_AGE.num_days(),
            );
        }
    }
    route_orphan_targets(
        candidates,
        resolved,
        spawn_enabled,
        budget,
        unresolved,
        ticks,
    )
}

/// Splits orphan inboxes into resumes (names that resolved to a saved
/// thread) and spawns (unknown non-`zed-*` names, when spawning is on), under
/// one shared budget. Spawns get a reserved share whenever any wait (issue
/// 098): with resumes strictly first, a post-restart backlog of hundreds of
/// stale saved-thread wakes took every freed slot for hours and a fresh task
/// mailed to a new name never spawned. A one-slot budget alternates by tick.
/// Unused shares flow to the other side. A name that resolves to a saved
/// thread never spawns — that duplicate `[M]` thread is what issue 082 kills.
/// Names that go neither way back off.
fn route_orphan_targets(
    candidates: Vec<String>,
    resolved: Vec<SavedThreadTarget>,
    spawn_enabled: bool,
    budget: usize,
    unresolved: &mut HashMap<String, UnresolvedProbe>,
    tick: u32,
) -> (Vec<SavedThreadTarget>, Vec<String>) {
    let mut spawn = Vec::new();
    for name in candidates {
        if resolved.iter().any(|target| target.inbox == name) {
            unresolved.remove(&name);
        } else if spawn_enabled && !name.starts_with("zed-") {
            unresolved.remove(&name);
            spawn.push(name);
        } else {
            let probe = UnresolvedProbe::record_miss(unresolved.get(&name).copied(), tick);
            // Hop `resolve` failure: nothing in the thread database answers to
            // this name, so the wake parks in the inbox. Logged when it first
            // happens and again once the backoff has reached its ceiling.
            if probe.misses == 1
                || probe.next_tick.wrapping_sub(tick) == MAX_UNRESOLVED_BACKOFF_TICKS
            {
                log::warn!(
                    "agent-mail: [stall] inbox {name} holds waking mail but names no saved \
                     thread (miss #{}); the mail stays parked",
                    probe.misses
                );
            }
            unresolved.insert(name, probe);
        }
    }
    let spawn_reserve = match (spawn.is_empty(), budget) {
        (true, _) | (false, 0) => 0,
        (false, 1) => usize::from(tick % 2 == 1),
        (false, budget) => (budget / 4).clamp(1, spawn.len()),
    };
    // Issue 099: the scarce slots go to the most recently active threads —
    // a parked wake on a thread nobody touched for days is the cheapest to
    // leave waiting.
    let mut resolved = resolved;
    resolved.sort_by_key(|target| std::cmp::Reverse(target.updated_at));
    let resume = resolved
        .into_iter()
        .take(budget - spawn_reserve)
        .collect::<Vec<_>>();
    let spawn = spawn
        .into_iter()
        .take(budget - resume.len())
        .collect::<Vec<_>>();
    (resume, spawn)
}

/// Inbox names with pending mail that no live session claims, minus the
/// machine-reserved inboxes: `zed-*` names a specific (historical) session,
/// `_any` is the shared `*@rig` fallback claimed by whichever agent gets
/// there first, and the system inboxes (`watch-*` waiters, `jobs`, `_*`)
/// are send-only senders whose replies nobody reads — opening a thread for
/// one spawned an `[M] watch-xx` thread per stray reply, a batch of them
/// after every restart, and such a thread acted on mail meant for no one.
/// `codex-*` names belong to Codex threads, which agent_ui delivers to over
/// their own ACP connection (issue 132): a native `[M]` thread spawned for
/// one would act on another agent's job result.
/// A name another poller's session claims is left to that poller: resuming
/// it here would open a second copy of a live thread.
fn orphan_names(
    mailroom: &Mailroom,
    live_names: &[String],
    live_elsewhere: &HashSet<String>,
) -> Vec<String> {
    mailroom
        .pending_names()
        .into_iter()
        .filter(|name| name != ANY_NAME)
        .filter(|name| !::agent_mail::boss::is_system_inbox(name))
        .filter(|name| !::agent_mail::session_record::is_codex_inbox(name))
        .filter(|name| !live_names.contains(name))
        .filter(|name| !live_elsewhere.contains(name))
        .collect()
}

/// Whether `name` holds mail that should start (or continue) a turn: an
/// fyi-only batch never wakes anyone, so it never spawns or resumes either.
fn has_waking_mail(mailroom: &Mailroom, name: &String) -> bool {
    mailroom
        .peek(std::slice::from_ref(name))
        .iter()
        .any(|envelope| envelope.mode != MailMode::Fyi)
}

/// A saved thread an orphan inbox asks for: its full session id, its
/// original work dirs, and — for a mail-spawned `[M]` thread — the inbox
/// name it answers as, re-bound when the resume lands.
#[derive(Debug)]
struct SavedThreadTarget {
    inbox: String,
    session_id: acp_v2::SessionId,
    work_dirs: PathList,
    name_override: Option<String>,
    /// Last activity of the saved thread; the most recent resume first.
    updated_at: chrono::DateTime<chrono::Utc>,
}

/// Finds the saved top-level thread each inbox name asks for: `zed-*` names
/// derive from the session id (the first 8 alphanumeric characters); any
/// other name resolves through the persisted `[M]` names (issue 082).
async fn lookup_saved_threads(
    cx: &mut AsyncApp,
    names: Vec<String>,
) -> Result<Vec<SavedThreadTarget>> {
    let database = cx
        .update(|cx| ThreadsDatabase::connect(cx))
        .await
        .map_err(|error| anyhow::anyhow!(error))?;
    let threads = database.list_threads().await?;
    let mail_names = if names.iter().any(|name| !name.starts_with("zed-")) {
        database.list_mail_names().await?
    } else {
        HashMap::default()
    };
    Ok(names
        .into_iter()
        .filter_map(|inbox| {
            let spawned_id = (!inbox.starts_with("zed-"))
                .then(|| mail_names.get(&inbox))
                .flatten();
            threads
                .iter()
                .find(|thread| {
                    thread.parent_session_id.is_none()
                        && match spawned_id {
                            Some(session_id) => &thread.id == session_id,
                            None => native_thread_mail_name(&thread.id) == inbox,
                        }
                })
                .map(|thread| SavedThreadTarget {
                    name_override: spawned_id.map(|_| inbox.clone()),
                    inbox,
                    session_id: thread.id.clone(),
                    work_dirs: thread.folder_paths.clone(),
                    updated_at: thread.updated_at,
                })
        })
        .collect())
}

impl NativeAgent {
    pub(crate) fn agent_mail_address(&self, session_id: &acp_v2::SessionId) -> Option<String> {
        let state = self.agent_mail.as_ref()?;
        Some(format!(
            "{}@{}",
            self.mail_name_for_session(session_id),
            state.self_rig
        ))
    }

    /// The inbox name a session answers as (plan 053): mail-spawned threads
    /// keep the name their first mail asked for; every other session derives
    /// `zed-<id>` from its session id.
    pub(crate) fn mail_name_for_session(&self, session_id: &acp_v2::SessionId) -> String {
        if let Some(state) = self.agent_mail.as_ref()
            && let Some(name) = state.spawned_names.get(session_id)
        {
            return name.clone();
        }
        native_thread_mail_name(session_id)
    }

    /// `(session, inbox)` for every live session of this agent: what the
    /// reconcile leg arms and the registry publishes.
    fn mail_live_inboxes(&self) -> Vec<(acp_v2::SessionId, String)> {
        self.sessions
            .iter()
            .filter(|(_, session)| session.acp_thread.upgrade().is_some())
            .map(|(session_id, _)| (session_id.clone(), self.mail_name_for_session(session_id)))
            .collect()
    }

    /// Issues 080/089: makes the scheduled spool the one source of truth for
    /// "this thread is parked on a wake". `spool` is what `later/` holds right
    /// now (inbox → armed wake); it replaces the previous snapshot, arms the
    /// waiting flag + keep-alive pin on every live session that still has a
    /// row due beyond this tick, and republishes the registry so the sidebar
    /// re-derives its rows. The flag alone could not carry this: any mail
    /// claimed for the thread (a reply, an earlier wake of the same thread)
    /// clears it while later rows are still armed, which both read as
    /// "finished" in the sidebar and dropped the pin of a view-less thread.
    fn reconcile_scheduled_wakes(
        &mut self,
        live: &[(acp_v2::SessionId, String)],
        scheduled_names: &[String],
        spool: HashMap<String, Option<SpoolWake>>,
        cx: &mut Context<Self>,
    ) {
        let mut armed: Vec<acp_v2::SessionId> = Vec::new();
        if let Some(state) = self.agent_mail.as_mut() {
            // Rows that left `later/` leave the snapshot; an inbox whose
            // `later/` could not be read this sweep keeps what the last one
            // said, so a transient read error cannot unpin a parked thread.
            state
                .scheduled
                .retain(|inbox, _| scheduled_names.contains(inbox));
            for (inbox, wake) in &spool {
                match wake {
                    Some(wake) => {
                        state.scheduled.insert(inbox.clone(), wake.soonest);
                    }
                    None => {
                        state.scheduled.remove(inbox);
                    }
                }
            }
            armed = live
                .iter()
                .filter(|(_, inbox)| {
                    spool
                        .get(inbox)
                        .is_some_and(|wake| wake.is_some_and(|wake| wake.beyond_tick.is_some()))
                })
                .map(|(session_id, _)| session_id.clone())
                .collect();
        }
        for session_id in armed {
            if let Some(session) = self.sessions.get(&session_id)
                && let Some(acp_thread) = session.acp_thread.upgrade()
            {
                acp_thread.update(cx, |thread, cx| thread.set_waiting_for_mail(true, cx));
                self.pin_waiting_thread(&session_id, acp_thread);
            }
        }
        self.publish_mail_inboxes(cx);
    }

    /// Publishes this agent's live inboxes and the spool snapshot to the
    /// process-wide [`MailInboxes`], notifying its observers only when
    /// something a viewer renders changed (a status flip, a wake armed or
    /// gone) — the poller calls this every tick, and an unconditional publish
    /// would rebuild the sidebar twice a second.
    pub(crate) fn publish_mail_inboxes(&mut self, cx: &mut Context<Self>) {
        let Some(state) = self.agent_mail.as_ref() else {
            return;
        };
        let mut live = HashMap::default();
        for (session_id, session) in &self.sessions {
            let Some(acp_thread) = session.acp_thread.upgrade() else {
                continue;
            };
            let inbox = self.mail_name_for_session(session_id);
            let thread = session.thread.read(cx);
            let acp_thread = acp_thread.read(cx);
            let status = acp_thread.status();
            live.insert(
                inbox.clone(),
                MailSessionSnapshot {
                    session_id: session_id.clone(),
                    inbox,
                    title: thread.title(),
                    title_generating: thread.is_generating_title(),
                    generating: status == ThreadStatus::Generating,
                    unconfirmed: status == ThreadStatus::Unconfirmed,
                    turn_failed: acp_thread.turn_failed(),
                    waiting_for_mail: acp_thread.is_waiting_for_mail(),
                    background_work: acp_thread.background_work_count(cx),
                    background_work_summary: acp_thread
                        .background_work_summary(cx)
                        .map(SharedString::from),
                },
            );
        }
        let snapshot = AgentInboxes {
            live,
            scheduled: state.scheduled.clone(),
            undelivered: state.undelivered.clone(),
        };
        if !cx.has_global::<MailInboxes>() {
            return;
        }
        let agent_id = cx.entity_id();
        let unchanged = cx.global::<MailInboxes>().by_agent.get(&agent_id) == Some(&snapshot);
        if !unchanged {
            cx.update_global::<MailInboxes, ()>(|inboxes, _| inboxes.publish(agent_id, snapshot));
        }
    }

    /// Issue 090: which resume targets have a project to host them. The rest
    /// stay in their inbox and are retried next tick — their mail must not be
    /// claimed, because a claim cannot be undone and claimed mail with no host
    /// used to be dropped without a log line.
    fn hostable_resumes(
        &self,
        targets: Vec<SavedThreadTarget>,
        cx: &App,
    ) -> Vec<SavedThreadTarget> {
        targets
            .into_iter()
            .filter(|target| {
                let hostable = self.mail_host(&target.work_dirs, cx).is_some();
                if !hostable {
                    log::warn!(
                        "agent-mail: [stall] wake for inbox {} (thread {}) is due but no open \
                         project can host the thread; it stays in the inbox",
                        target.inbox,
                        target.session_id
                    );
                }
                hostable
            })
            .collect()
    }

    /// Re-reads the inboxes a tick just claimed mail for: an inbox whose
    /// armed rows are all gone leaves the snapshot, one with rows left keeps
    /// its soonest due time. See [`Self::reconcile_scheduled_wakes`] for why
    /// the snapshot, not the waiting flag, decides what a row shows.
    fn refresh_scheduled_wakes(
        &mut self,
        spool: HashMap<String, Option<SpoolWake>>,
        cx: &mut Context<Self>,
    ) {
        if let Some(state) = self.agent_mail.as_mut() {
            for (inbox, wake) in &spool {
                match wake {
                    Some(wake) => {
                        state.scheduled.insert(inbox.clone(), wake.soonest);
                    }
                    None => {
                        state.scheduled.remove(inbox);
                    }
                }
            }
        }
        self.publish_mail_inboxes(cx);
    }

    /// Issue 089: a wake this agent's thread just scheduled for a local
    /// inbox, recorded straight from the send so viewers see it at once. The
    /// next spool reconcile replaces it with what `later/` really holds.
    fn record_scheduled_wake(
        &mut self,
        inbox: String,
        due: chrono::DateTime<chrono::Utc>,
        cx: &mut Context<Self>,
    ) {
        if let Some(state) = self.agent_mail.as_mut() {
            state
                .scheduled
                .entry(inbox)
                .and_modify(|soonest| *soonest = (*soonest).min(due))
                .or_insert(due);
        }
        self.publish_mail_inboxes(cx);
    }

    /// Issue 090: due, waking mail this tick routed to nobody, so the sidebar
    /// can show a wake that has been overdue past the grace.
    fn record_undelivered(&mut self, unrouted: &[String], cx: &mut Context<Self>) {
        let now = chrono::Utc::now();
        if let Some(state) = self.agent_mail.as_mut() {
            state
                .undelivered
                .retain(|inbox, _| unrouted.contains(inbox));
            for inbox in unrouted {
                state.undelivered.entry(inbox.clone()).or_insert(now);
            }
        }
        self.publish_mail_inboxes(cx);
    }

    /// Records the workspace project whose connection created this agent as
    /// the cold-start host for mail-driven threads (issue 082). The first
    /// live project wins; a later connection only replaces a dead one.
    ///
    /// Only a local project can be the host: the mail spool is this machine's,
    /// so a due wake naming a local inbox must not resume its thread against a
    /// remote or collab project, whose files are elsewhere (issue 094 row D).
    /// Such a window still gets its connection — the native agent is the one
    /// agent a shared project supports — it just never hosts mail.
    pub fn set_mail_home_project(&mut self, project: &Entity<Project>, cx: &App) {
        if !project.read(cx).is_local() {
            return;
        }
        if let Some(state) = self.agent_mail.as_mut()
            && state
                .home_project
                .as_ref()
                .is_none_or(|home| home.upgrade().is_none())
        {
            state.home_project = Some(project.downgrade());
        }
    }

    /// The project a mail-driven thread runs in, plus the work dirs to use
    /// when the thread has none of its own: a live session whose project
    /// covers `work_dirs`, else the cold-start home project if it covers
    /// them, else any live session, else the home project (issue 082 — the
    /// restart case, where no session exists yet).
    fn mail_host(&self, work_dirs: &PathList, cx: &App) -> Option<(Entity<Project>, PathList)> {
        let home = self
            .agent_mail
            .as_ref()
            .and_then(|state| state.home_project.as_ref())
            .and_then(|project| project.upgrade());
        let session_host = |session: &Session| {
            let project = self.projects.get(&session.project_id)?.project.clone();
            let dirs = session
                .acp_thread
                .upgrade()
                .and_then(|acp_thread| acp_thread.read(cx).work_dirs().cloned())
                .unwrap_or_default();
            Some((project, dirs))
        };
        let home_host = |project: Entity<Project>| {
            let roots = project
                .read(cx)
                .visible_worktrees(cx)
                .map(|worktree| worktree.read(cx).abs_path())
                .collect::<Vec<_>>();
            (project, PathList::new(&roots))
        };
        if let Some(session) = self.donor_for_work_dirs(work_dirs, cx) {
            return session_host(session);
        }
        if let Some(project) = home.clone()
            && project_covers(&project, work_dirs, cx)
        {
            return Some(home_host(project));
        }
        if let Some(session) = self.sessions.values().next() {
            return session_host(session);
        }
        home.map(home_host)
    }

    /// The project to host a mail spawn that names a workspace (issue 065
    /// lane 3): a live session's project covering the target (the donor
    /// machinery), else the cold-start home project covering it, else `None`
    /// — the caller logs and falls back to the incumbent host. Work dirs are
    /// the target itself, so the spawned thread starts in the named
    /// workspace; a covering project means its worktrees already resolve the
    /// target's files.
    fn mail_host_for_workspace(
        &self,
        target: &Path,
        cx: &App,
    ) -> Option<(Entity<Project>, PathList)> {
        let dirs = PathList::new(&[target]);
        if let Some(session) = self.donor_for_work_dirs(&dirs, cx) {
            let project = self.projects.get(&session.project_id)?.project.clone();
            return Some((project, dirs));
        }
        let home = self
            .agent_mail
            .as_ref()
            .and_then(|state| state.home_project.as_ref())
            .and_then(|project| project.upgrade());
        if let Some(project) = home
            && project_covers(&project, &dirs, cx)
        {
            return Some((project, dirs));
        }
        None
    }

    /// Creates the thread an unknown inbox name asks for (plan 053): a fresh
    /// top-level thread titled `[M] <name>` on a live session's project (or
    /// the cold-start home project), answering as `<name>@<this rig>` from
    /// then on — persisted, so the name survives a restart (issue 082).
    /// `None` when no host project exists — normally filtered out by the
    /// budget gate, but possible if the last host closed between the poller's
    /// snapshot and this call, in which case the already-claimed mail is
    /// dropped with an error log.
    fn spawn_mail_thread(
        &mut self,
        name: &str,
        workspace: Option<&Path>,
        cx: &mut Context<Self>,
    ) -> Option<MailSpawn> {
        let (project, work_dirs) = match workspace {
            Some(target) => match self.mail_host_for_workspace(target, cx) {
                Some((project, dirs)) => (project, dirs),
                None => {
                    // Issue 065: no open project covers the target, so open one
                    // instead of landing the thread in an unrelated repository.
                    if let Some(opener) = cx.try_global::<MailWorkspaceOpener>().cloned() {
                        log::info!("agent-mail: opening workspace {target:?} to host [M] {name}");
                        return Some(MailSpawn::OpeningWorkspace {
                            target: target.to_path_buf(),
                            open: (opener.0)(target.to_path_buf(), cx),
                        });
                    }
                    log::warn!(
                        "agent-mail: workspace {target:?} has no open project to host \
                         [M] {name}; spawning in the incumbent host instead — open the \
                         workspace in a window so its mail spawns land there"
                    );
                    self.mail_host(&PathList::default(), cx)?
                }
            },
            None => self.mail_host(&PathList::default(), cx)?,
        };
        Some(MailSpawn::Spawned(
            self.spawn_mail_thread_on(name, project, work_dirs, cx),
        ))
    }

    /// Creates the `[M] <name>` thread on `project` with `work_dirs`.
    fn spawn_mail_thread_on(
        &mut self,
        name: &str,
        project: Entity<Project>,
        work_dirs: PathList,
        cx: &mut Context<Self>,
    ) -> acp_v2::SessionId {
        let acp_thread = self.new_session(project, work_dirs, cx);
        let session_id = acp_thread.read(cx).session_id().clone();
        if let Some(session) = self.sessions.get(&session_id) {
            let title = SharedString::from(format!("[M] {name}"));
            session
                .thread
                .update(cx, |thread, cx| thread.set_title(title, cx));
        }
        if let Some(state) = self.agent_mail.as_mut() {
            state
                .spawned_names
                .insert(session_id.clone(), name.to_string());
        }
        self.pin_mail_thread(&session_id, acp_thread);
        let database = ThreadsDatabase::connect(cx);
        let (name_to_save, id_to_save) = (name.to_string(), session_id.clone());
        cx.spawn(async move |_, _| {
            let database = database.await.map_err(|error| anyhow::anyhow!(error))?;
            database.save_mail_name(name_to_save, id_to_save).await
        })
        .detach_and_log_err(cx);
        log::info!("agent-mail: spawned thread [M] {name} as {session_id}");
        session_id
    }

    /// Begins resuming the saved thread an orphan inbox asks for (plan 053
    /// follow-up): the thread's original work dirs, hosted by the project
    /// that covers them when one exists (so the resumed thread lands in the
    /// right repository instead of an arbitrary donor's), else any host —
    /// including the cold-start home project when no session is live (issue
    /// 082). `None` when no host project exists; the claimed mail is then
    /// dropped with an error log.
    fn open_saved_mail_thread(
        &mut self,
        target: &SavedThreadTarget,
        cx: &mut Context<Self>,
    ) -> Option<Task<Result<Entity<acp_thread::AcpThread>>>> {
        let (project, host_dirs) = self.mail_host(&target.work_dirs, cx)?;
        let work_dirs = if target.work_dirs.is_empty() {
            host_dirs
        } else {
            target.work_dirs.clone()
        };
        Some(self.open_thread_with_work_dirs(
            target.session_id.clone(),
            project,
            Some(work_dirs),
            cx,
        ))
    }

    /// The session best placed to host a resumed thread for `work_dirs`: one
    /// whose project holds a worktree inside (or containing) one of the
    /// dirs. `None` when no session's project covers them.
    fn donor_for_work_dirs(&self, work_dirs: &PathList, cx: &App) -> Option<&Session> {
        self.sessions.values().find(|session| {
            self.projects
                .get(&session.project_id)
                .is_some_and(|project_state| project_covers(&project_state.project, work_dirs, cx))
        })
    }

    /// Pins a mail-driven thread's `AcpThread` (plan 053): spawned and
    /// resumed threads have no panel view to own them, so the bridge keeps
    /// them alive itself. Never once the owner released: a pin then only
    /// closes the cycle that keeps a dead window's agent alive.
    pub(crate) fn pin_mail_thread(
        &mut self,
        session_id: &acp_v2::SessionId,
        acp_thread: Entity<acp_thread::AcpThread>,
    ) {
        if let Some(state) = self.agent_mail.as_mut()
            && !state.shutdown_requested.get()
        {
            state.pinned_threads.insert(session_id.clone(), acp_thread);
        }
    }

    /// Pins a thread that is waiting on mail (issue 075): the keep-alive that
    /// lets a parked thread keep receiving its wake after its panel view
    /// closes. The poller drops the pin once the thread is neither waiting
    /// nor generating any more.
    pub(crate) fn pin_waiting_thread(
        &mut self,
        session_id: &acp_v2::SessionId,
        acp_thread: Entity<acp_thread::AcpThread>,
    ) {
        if let Some(state) = self.agent_mail.as_mut()
            && !state.shutdown_requested.get()
        {
            state.waiting_pins.insert(session_id.clone(), acp_thread);
        }
    }

    /// Queues claimed mail like a `send_message` from a local thread, so an
    /// idle thread starts a turn and a busy one lands it at the next message
    /// boundary — unless the envelope's mode asks otherwise (issue 046):
    /// `steering` and `queued` end the running turn at the next boundary
    /// (issue 105 made queued steering-when-busy), `urgent` preempts it,
    /// `fyi` never wakes anyone: it parks and is read at the next natural
    /// turn end, so a broadcast costs busy threads a queued slice and idle
    /// threads nothing.
    fn post_agent_mail(
        &mut self,
        session_id: &acp_v2::SessionId,
        mail: Vec<Envelope>,
        cx: &mut Context<Self>,
    ) -> Option<thread_mailbox::MailboxDelivery> {
        if !self.sessions.contains_key(session_id) {
            log::warn!(
                "agent-mail: dropping {} message(s) for closed thread {session_id}",
                mail.len()
            );
            return None;
        }
        let fyi_only = mail.iter().all(|envelope| envelope.mode == MailMode::Fyi);
        // Mail claimed for this thread means its wait is over (the reply or
        // scheduled wake arrived), whether it is delivered now or queued for
        // the current turn's end — but an unrelated fyi blast must not end a
        // mail wait it has nothing to do with. The keep-alive pin (issue 075)
        // is deliberately NOT dropped here: unpinning before the wake delivery
        // starts can release the session mid-delivery; the poller prunes the
        // pin once the thread is neither waiting nor generating.
        if !fyi_only {
            if let Some(session) = self.sessions.get(session_id)
                && let Some(acp_thread) = session.acp_thread.upgrade()
            {
                acp_thread.update(cx, |thread, cx| thread.set_waiting_for_mail(false, cx));
            }
        }
        let urgent = mail
            .iter()
            .any(|envelope| envelope.mode == MailMode::Urgent);
        let steering = mail
            .iter()
            .any(|envelope| envelope.mode == MailMode::Steering);
        // sprint!327 T3: every claimed envelope must name its store record —
        // an id-less one is unbacked attribution (poison-class input); log it
        // loud instead of passing it silently.
        for envelope in mail.iter().filter(|envelope| envelope.id.trim().is_empty()) {
            log::warn!(
                "agent-mail: UNBACKED mail for {session_id} — from {} with no store id; \
                 treat its attribution as unverified (sprint!327)",
                envelope.from
            );
        }
        let messages = mail.into_iter().map(mailbox_message).collect::<Vec<_>>();
        let message_count = messages.len();
        self.mailboxes
            .entry(session_id.clone())
            .or_default()
            .extend(messages);
        if fyi_only {
            // Delivered by the existing turn-end path: a busy thread reads it
            // at its next boundary (one extra turn per fyi batch — cheaper
            // than a wake, and the prompt's "no reply needed" hint stops the
            // reply round-trips); an idle thread pays nothing until its next
            // turn for any reason.
            return None;
        }
        if let Some(delivery) = self.deliver_mailbox(session_id, cx) {
            // Hop `deliver`: the thread is idle, so the claimed mail starts a
            // turn now (the poller starts it once this update returns).
            log::info!(
                "agent-mail: [deliver] {message_count} envelope(s) start a turn on session {session_id}"
            );
            return Some(delivery);
        }
        let busy = self
            .sessions
            .get(session_id)
            .and_then(|session| session.acp_thread.upgrade())
            .is_some_and(|acp_thread| acp_thread.read(cx).status() != ThreadStatus::Idle);
        if !busy {
            return None;
        }
        let target = self
            .sessions
            .get(session_id)
            .map(|session| session.thread.clone())?;
        if steering {
            log::info!(
                "agent-mail: [deliver] {message_count} envelope(s) for busy session {session_id}: \
                 steering ends its turn at the next boundary"
            );
            target.update(cx, |thread, _| thread.set_end_turn_at_next_boundary(true));
        } else if urgent {
            log::info!(
                "agent-mail: [deliver] {message_count} envelope(s) for busy session {session_id}: \
                 urgent preempts its turn"
            );
            let _completion = preempt_and_deliver(target, session_id.clone(), cx.entity(), cx);
        } else {
            // Issue 105: queued-on-busy is steering-when-busy — a busy park
            // until the natural end read as a swallow under fleet turn
            // lengths, so the boundary flag ends the turn at the next
            // message boundary and the drain delivers on the following
            // `Stopped`. (fyi-only batches returned above and never wake.)
            log::info!(
                "agent-mail: [deliver] {message_count} envelope(s) for busy session {session_id}: \
                 queued ends its turn at the next boundary"
            );
            target.update(cx, |thread, _| thread.set_end_turn_at_next_boundary(true));
        }
        None
    }
}

fn mailbox_message(envelope: Envelope) -> thread_mailbox::MailboxMessage {
    thread_mailbox::MailboxMessage {
        fyi: envelope.mode == MailMode::Fyi,
        from_title: match envelope.mode {
            MailMode::Fyi => format!(
                "{} via agent-mail, to {} (fyi — no reply needed)",
                envelope.from, envelope.to
            ),
            _ => format!("{} via agent-mail, to {}", envelope.from, envelope.to),
        }
        .into(),
        from_session_id: acp_v2::SessionId::new(envelope.from),
        body: envelope.body,
        backing: thread_mailbox::MailBacking::Store {
            id: envelope.id,
            sent_at: envelope.sent_at,
        },
    }
}

/// The prompt an external ACP thread (Codex, issue 132) gets for mail claimed
/// from its inbox: the same envelope sections a native thread gets, so the
/// thread view renders the same mail header, minus the trailer that points at
/// the native-only `send_message` tool (the envelope's `session_id` is the
/// sender's `name@rig`, which `agent-mail send` replies to).
pub fn external_mail_prompt(mail: Vec<Envelope>) -> String {
    let messages = mail.into_iter().map(mailbox_message).collect::<Vec<_>>();
    thread_mailbox::format_mailbox_sections(&messages, false)
}

/// Whether `project` holds a worktree inside (or containing) one of
/// `work_dirs`.
fn project_covers(project: &Entity<Project>, work_dirs: &PathList, cx: &App) -> bool {
    project.read(cx).worktrees(cx).any(|worktree| {
        let root = worktree.read(cx).abs_path();
        work_dirs
            .paths()
            .iter()
            .any(|dir| root.starts_with(dir) || dir.starts_with(&*root))
    })
}

/// The mail-body `workspace:` target of a claimed spawn batch (issue 065
/// lane 3): a line whose trimmed form starts with [`WORKSPACE_DIRECTIVE`] in
/// any envelope names the workspace the spawned `[M]` thread should run in —
/// per-spawn, not per-box. The first absolute target wins (a `~/` prefix
/// expands to the home dir); every directive line is stripped from the
/// delivered bodies, in every envelope, so the thread never sees the wire
/// metadata. A relative or empty value is refused with one loud warning and
/// the spawn keeps the incumbent host.
fn extract_workspace_target(mail: Vec<Envelope>) -> (Option<PathBuf>, Vec<Envelope>) {
    let mut target: Option<PathBuf> = None;
    let mut refused: Option<String> = None;
    let mail = mail
        .into_iter()
        .map(|mut envelope| {
            let body = std::mem::take(&mut envelope.body);
            let trailing_newline = body.ends_with('\n');
            let mut kept: Vec<&str> = Vec::new();
            for line in body.lines() {
                if let Some(value) = line.trim_start().strip_prefix(WORKSPACE_DIRECTIVE) {
                    let value = value.trim();
                    if target.is_none() && refused.is_none() {
                        match expand_workspace_value(value) {
                            Some(path) if path.is_absolute() => target = Some(path),
                            _ => refused = Some(value.to_string()),
                        }
                    }
                    continue;
                }
                kept.push(line);
            }
            envelope.body = kept.join("\n");
            if trailing_newline {
                envelope.body.push('\n');
            }
            envelope
        })
        .collect::<Vec<_>>();
    if let Some(value) = refused {
        log::warn!("agent-mail: workspace directive {value:?} is not an absolute path; ignored");
    }
    (target, mail)
}

/// A `workspace:` value: trimmed, with a leading `~` expanded to the home
/// dir (`~/git/riir-ai`, plain `~`). Everything else passes through — the
/// absolute check happens at the caller.
fn expand_workspace_value(value: &str) -> Option<PathBuf> {
    if value.is_empty() {
        return None;
    }
    if value == "~" {
        return Some(home_dir().clone());
    }
    if let Some(rest) = value.strip_prefix("~/") {
        return Some(home_dir().join(rest));
    }
    Some(PathBuf::from(value))
}

#[cfg(test)]
mod workspace_directive_tests {
    use super::*;

    fn envelope(body: &str) -> Envelope {
        Envelope {
            id: "id".into(),
            from: "sender@rig".into(),
            to: "zed-new@rig".into(),
            sent_at: "2026-12-02T00:00:00Z".into(),
            reply_to: None,
            deliver_at: None,
            mode: MailMode::Queued,
            via_boss: false,
            provider: None,
            body: body.into(),
        }
    }

    #[test]
    fn system_inboxes_never_become_orphan_threads() {
        let home = tempfile::tempdir().unwrap();
        let mailroom = Mailroom::new(home.path().to_path_buf());
        mailroom.init("amo").unwrap();
        for name in ["watch-c8", "jobs", "codex-b64c6a60cb96", "task-foo"] {
            let to = Address::parse(&format!("{name}@amo")).unwrap();
            let envelope = mailroom
                .compose(&to, "katgpt-rs-54@amo", "not mine".to_string(), None)
                .unwrap();
            mailroom.send(&envelope).unwrap();
        }
        assert_eq!(
            orphan_names(&mailroom, &[], &HashSet::default()),
            vec!["task-foo".to_string()],
            "a reply to a watchdog waiter, or a Codex thread's job mail, must not spawn an [M] thread"
        );
    }

    #[test]
    fn first_absolute_target_wins_and_lines_are_stripped() {
        let (target, mail) = extract_workspace_target(vec![
            envelope("plain text\n"),
            envelope("workspace: /Users/katopz/git/riir-ai\ndo the thing"),
            envelope("workspace: /Users/katopz/git/other"),
        ]);
        assert_eq!(
            target.as_deref(),
            Some(Path::new("/Users/katopz/git/riir-ai"))
        );
        assert_eq!(mail[0].body, "plain text\n");
        assert_eq!(mail[1].body, "do the thing");
        assert_eq!(mail[2].body, "");
    }

    #[test]
    fn home_relative_value_expands() {
        let (target, mail) =
            extract_workspace_target(vec![envelope("workspace: ~/git/katgpt-rs\nhi")]);
        assert_eq!(
            target.as_deref(),
            Some(home_dir().join("git/katgpt-rs").as_path())
        );
        assert_eq!(mail[0].body, "hi");
    }

    #[test]
    fn relative_value_is_refused_and_body_still_stripped() {
        let (target, mail) = extract_workspace_target(vec![envelope("workspace: riir-ai\nhi")]);
        assert_eq!(target, None);
        assert_eq!(mail[0].body, "hi");
    }

    #[test]
    fn no_directive_is_a_no_op() {
        let (target, mail) = extract_workspace_target(vec![envelope("just words\n")]);
        assert_eq!(target, None);
        assert_eq!(mail[0].body, "just words\n");
    }
}

/// Preempts a mid-turn thread for urgent mail (issue 046): cancels the
/// running turn, waits for the thread to go idle, then delivers the mailbox —
/// the shape of the owner typing over a turn. The completion receiver
/// resolves with the delivered turn's stop reason so a `wait_for_reply`
/// sender still gets its reply.
pub(crate) fn preempt_and_deliver(
    target: Entity<Thread>,
    session_id: acp_v2::SessionId,
    agent: Entity<NativeAgent>,
    cx: &mut Context<NativeAgent>,
) -> Shared<oneshot::Receiver<Result<acp_v2::StopReason, Arc<anyhow::Error>>>> {
    let (completion_tx, completion_rx) =
        oneshot::channel::<Result<acp_v2::StopReason, Arc<anyhow::Error>>>();
    let completion = completion_rx.shared();
    let cancel = target.update(cx, |thread, cx| thread.cancel(cx));
    cx.spawn(async move |_, cx| {
        cancel.await;
        // The cancelled turn's Stopped event lands asynchronously; poll for
        // idle briefly so the delivery starts a turn instead of queueing.
        for _ in 0..50 {
            let idle = agent.read_with(cx, |agent, cx| {
                agent
                    .sessions
                    .get(&session_id)
                    .and_then(|session| session.acp_thread.upgrade())
                    .is_none_or(|acp_thread| acp_thread.read(cx).status() == ThreadStatus::Idle)
            });
            if idle {
                break;
            }
            cx.background_executor()
                .timer(Duration::from_millis(100))
                .await;
        }
        let Some(delivery) = agent.update(cx, |agent, cx| {
            agent.deliver_mailbox_preempting(&session_id, true, cx)
        }) else {
            let _ = completion_tx.send(Ok(acp_v2::StopReason::Cancelled));
            return;
        };
        let stop = cx.update(|cx| delivery.start(cx));
        let _ = completion_tx.send(stop.await.map_err(Arc::new));
    })
    .detach();
    completion
}

impl NativeThreadEnvironment {
    pub(crate) fn send_agent_mail(
        &self,
        request: ThreadMessageRequest,
        cx: &mut AsyncApp,
    ) -> Task<Result<ThreadMessageOutcome>> {
        let agent = self.agent.clone();
        let sender_thread = self.thread.clone();
        cx.spawn(async move |cx| {
            let sender = sender_thread.read_with(cx, |thread, _| thread.id().clone())?;
            let mailroom = agent
                .read_with(cx, |agent, _| {
                    agent
                        .agent_mail
                        .as_ref()
                        .map(|state| state.mailroom.clone())
                })?
                .context(
                    "agent-mail is not set up on this machine (no ~/.agent-mail/rigs.json); \
                     `name@rig` targets need it",
                )?;
            let to = Address::parse(request.to.trim())?;
            agent_mail::ensure_broadcast_mode(&to, request.mode)?;
            let from = agent.read_with(cx, |agent, _| agent.mail_name_for_session(&sender))?;
            let deliver_at = request
                .deliver_at
                .as_deref()
                .map(|when| ::agent_mail::parse_when(when, chrono::Local::now()))
                .transpose()?;
            let mode = request.mode;
            let target = to.clone();
            let report = cx
                .background_spawn(async move {
                    let mut envelope = mailroom.compose(&to, &from, request.message, None)?;
                    envelope.deliver_at = deliver_at.map(|at| at.to_rfc3339());
                    envelope.mode = mode;
                    mailroom.send(&envelope)
                })
                .await?;
            // The sender now waits on the reply (or its own scheduled wake):
            // its turn usually ends here, and the sidebar marks it waiting
            // until the mail is claimed back into its inbox. Fire-and-forget
            // mail expects nothing back, so it neither waits nor pins. The
            // pin keeps the session live while its view is closed, so the
            // wake still reaches the thread (issue 075).
            let expects_mail_back = request.wait_for_reply || request.deliver_at.is_some();
            // A wake this thread just armed is known here and now, so the
            // sidebar learns of it from this send rather than from the next
            // spool reconcile (issue 089: arming a visible thread's wake must
            // repaint its row without waiting for an unrelated event).
            let self_rig = agent
                .read_with(cx, |agent, _| {
                    agent
                        .agent_mail
                        .as_ref()
                        .map(|state| state.self_rig.clone())
                })
                .ok()
                .flatten();
            agent
                .update(cx, |agent, cx| {
                    let acp_thread = agent
                        .sessions
                        .get(&sender)
                        .and_then(|session| session.acp_thread.upgrade());
                    if let Some(acp_thread) = acp_thread {
                        acp_thread.update(cx, |thread, cx| {
                            thread.set_waiting_for_mail(expects_mail_back, cx)
                        });
                        if expects_mail_back {
                            agent.pin_waiting_thread(&sender, acp_thread);
                        }
                    }
                    if let (Some(due), Some(inbox)) = (
                        deliver_at.filter(|_| mode != MailMode::Fyi),
                        local_inbox_name(&target, self_rig.as_deref()),
                    ) {
                        agent.record_scheduled_wake(inbox, due.with_timezone(&chrono::Utc), cx);
                    }
                })
                .log_err();
            let deliver_at = deliver_at.map(|at| at.to_rfc3339());
            let mode = match mode {
                MailMode::Queued => None,
                mode => Some(mode.as_str().to_string()),
            };
            Ok(ThreadMessageOutcome {
                session_id: acp_v2::SessionId::new(report.to.clone()),
                title: report.to.into(),
                delivery: ThreadMessageDelivery::Mailed {
                    id: report.id,
                    via: report.via,
                    deliver_at,
                    queued: report.queued,
                    mode,
                    wake_path: report
                        .resolved_to
                        .as_ref()
                        .and_then(|resolution| resolution.wake_path())
                        .map(str::to_string),
                    resolved_provider: report
                        .resolved_to
                        .as_ref()
                        .and_then(|resolution| resolution.provider)
                        .map(|provider| provider.as_str().to_string()),
                    reason: report
                        .resolved_to
                        .as_ref()
                        .and_then(|resolution| resolution.reason.clone()),
                    forward_hops: report
                        .resolved_to
                        .as_ref()
                        .map(|resolution| resolution.forward_hops)
                        .filter(|hops| *hops > 0),
                    resolved_to: report.resolved_to.map(|resolution| resolution.inbox),
                },
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unresolved_probe_backs_off_to_the_ceiling() {
        let first = UnresolvedProbe::record_miss(None, 10);
        assert_eq!((first.misses, first.next_tick), (1, 12));
        assert!(!first.is_due(11));
        assert!(first.is_due(12));

        let mut probe = first;
        for _ in 0..40 {
            probe = UnresolvedProbe::record_miss(Some(probe), 100);
        }
        assert_eq!(probe.next_tick, 100 + MAX_UNRESOLVED_BACKOFF_TICKS);

        let wrapped = UnresolvedProbe::record_miss(None, u32::MAX);
        assert!(!wrapped.is_due(u32::MAX));
        assert!(wrapped.is_due(1));
    }

    #[test]
    fn route_never_spawns_a_name_that_resolves_to_a_saved_thread() {
        let mut unresolved = HashMap::default();
        let resolved = vec![SavedThreadTarget {
            inbox: "task-foo".into(),
            session_id: acp_v2::SessionId::new("abc"),
            work_dirs: PathList::default(),
            name_override: Some("task-foo".into()),
            updated_at: chrono::Utc::now(),
        }];
        let candidates = ["task-foo", "task-new", "zed-dead0000"]
            .map(String::from)
            .to_vec();
        let (resume, spawn) =
            route_orphan_targets(candidates.clone(), resolved, true, 8, &mut unresolved, 5);
        assert_eq!(resume.len(), 1);
        assert_eq!(spawn, vec!["task-new".to_string()]);
        assert_eq!(
            unresolved.keys().cloned().collect::<Vec<_>>(),
            vec!["zed-dead0000".to_string()]
        );

        let (resume, spawn) =
            route_orphan_targets(candidates, Vec::new(), false, 8, &mut unresolved, 6);
        assert!(resume.is_empty() && spawn.is_empty());
        assert_eq!(
            unresolved.len(),
            3,
            "with spawning off every miss backs off"
        );
        assert_eq!(unresolved["zed-dead0000"].misses, 2);
    }

    #[test]
    fn route_reserves_a_spawn_share_behind_a_resume_backlog() {
        let target = |index: usize| SavedThreadTarget {
            inbox: format!("saved-{index}"),
            session_id: acp_v2::SessionId::new(format!("session-{index}")),
            work_dirs: PathList::default(),
            name_override: None,
            updated_at: chrono::DateTime::<chrono::Utc>::from_timestamp(index as i64, 0)
                .unwrap_or_default(),
        };
        let backlog = |count: usize| (0..count).map(target).collect::<Vec<_>>();
        let candidates = |count: usize| {
            (0..count)
                .map(|index| format!("saved-{index}"))
                .chain(["task-new".to_string()])
                .collect::<Vec<_>>()
        };
        let mut unresolved = HashMap::default();

        let (resume, spawn) =
            route_orphan_targets(candidates(300), backlog(300), true, 8, &mut unresolved, 2);
        assert_eq!(
            (resume.len(), spawn.len()),
            (7, 1),
            "a backlog cannot take every slot"
        );

        let (resume, spawn) =
            route_orphan_targets(candidates(300), backlog(300), true, 1, &mut unresolved, 3);
        assert_eq!(
            (resume.len(), spawn.len()),
            (0, 1),
            "odd ticks give a lone slot to spawns"
        );
        let (resume, spawn) =
            route_orphan_targets(candidates(300), backlog(300), true, 1, &mut unresolved, 4);
        assert_eq!(
            (resume.len(), spawn.len()),
            (1, 0),
            "even ticks give it to resumes"
        );

        let (resume, spawn) =
            route_orphan_targets(candidates(2), backlog(2), true, 8, &mut unresolved, 4);
        assert_eq!(
            (resume.len(), spawn.len()),
            (2, 1),
            "unused shares flow across"
        );

        let (resume, spawn) =
            route_orphan_targets(candidates(300), backlog(300), true, 0, &mut unresolved, 5);
        assert!(resume.is_empty() && spawn.is_empty());
    }

    #[test]
    fn route_resumes_the_most_recently_active_threads_first() {
        let target = |inbox: &str, seconds: i64| SavedThreadTarget {
            inbox: inbox.into(),
            session_id: acp_v2::SessionId::new(inbox.to_string()),
            work_dirs: PathList::default(),
            name_override: None,
            updated_at: chrono::DateTime::<chrono::Utc>::from_timestamp(seconds, 0)
                .unwrap_or_default(),
        };
        let resolved = vec![
            target("zed-old00000", 10),
            target("zed-new00000", 30),
            target("zed-mid00000", 20),
        ];
        let candidates = resolved.iter().map(|target| target.inbox.clone()).collect();
        let (resume, spawn) =
            route_orphan_targets(candidates, resolved, true, 2, &mut HashMap::default(), 2);
        assert!(spawn.is_empty());
        assert_eq!(
            resume
                .iter()
                .map(|target| target.inbox.as_str())
                .collect::<Vec<_>>(),
            vec!["zed-new00000", "zed-mid00000"]
        );
    }

    #[test]
    fn live_lane_address_names_the_live_spelling_of_a_dead_variant() {
        // Issue 104: `zed-boss` stalled while `boss` is a live lane — the
        // stall report must print the live address beside the dead spelling.
        let live: HashSet<String> = ["boss".to_string(), "orchestrator".to_string()]
            .into_iter()
            .collect();
        assert_eq!(
            live_lane_address("zed-boss", &live, "amo"),
            Some("boss@amo".to_string())
        );
        // A real session-derived `zed-<id8>` name has no live twin.
        assert_eq!(live_lane_address("zed-06084082", &live, "amo"), None);
        // A live name stalled itself is not a variant of anything.
        assert_eq!(live_lane_address("boss", &live, "amo"), None);
        assert_eq!(live_lane_address("zed-", &live, "amo"), None);
    }

    #[test]
    fn streak_labels_render_minutes_under_the_poll_interval() {
        assert_eq!(streak_label(0), "<1 min");
        assert_eq!(streak_label(119), "<1 min");
        assert_eq!(streak_label(120), "1 min");
        assert_eq!(streak_label(1440), "12 min");
    }

    #[test]
    fn stall_summary_prints_the_full_list_once_then_one_liners() {
        let mut diagnostics = WakeDiagnostics::default();
        let mut stall = StallSummary::default();
        let live: HashSet<String> = ["boss".to_string()].into_iter().collect();
        let names = ["zed-boss".to_string(), "zed-06084082".to_string()];

        // First tick: the membership is new, so the full (disambiguated) list
        // is the report and the templated one-liner stays gated behind it.
        stall.observe(
            10,
            &names,
            3,
            "the mail-thread cap is reached",
            &live,
            "amo",
            &mut diagnostics,
        );
        assert_eq!(stall.first_tick, Some(10));
        assert_eq!(stall.logged_at_of(&diagnostics), Some(10));

        // Same membership later: the one-liner gate holds the line down.
        stall.observe(
            30,
            &names,
            3,
            "the mail-thread cap is reached",
            &live,
            "amo",
            &mut diagnostics,
        );
        assert_eq!(stall.first_tick, Some(10), "the streak keeps running");
        assert_eq!(stall.logged_at_of(&diagnostics), Some(10));

        // A newly stalled lane joins: the full list is re-printed (it must
        // name the new member) and the gate is re-armed.
        let grown = [names.as_slice(), &["zed-fde254c1".to_string()]].concat();
        stall.observe(
            60,
            &grown,
            3,
            "the mail-thread cap is reached",
            &live,
            "amo",
            &mut diagnostics,
        );
        assert_eq!(stall.logged_at_of(&diagnostics), Some(60));

        // A healthy tick resets the streak.
        stall.reset();
        assert_eq!(stall.first_tick, None);
        assert!(stall.logged_names.is_empty());
    }

    impl StallSummary {
        fn logged_at_of(&self, diagnostics: &WakeDiagnostics) -> Option<u32> {
            diagnostics.logged_at.get("budget").copied()
        }
    }

    #[test]
    fn envelope_age_counts_scheduled_mail_from_its_due_time() {
        let envelope = |sent_at: &str, deliver_at: Option<&str>| Envelope {
            id: "id".into(),
            from: "a@amo".into(),
            to: "b@amo".into(),
            sent_at: sent_at.into(),
            reply_to: None,
            deliver_at: deliver_at.map(str::to_string),
            mode: MailMode::Queued,
            via_boss: false,
            provider: None,
            body: "body".into(),
        };
        // Sent 20 days ago, never scheduled: 20 days old.
        let sent = chrono::Utc::now() - chrono::Duration::days(20);
        let age = envelope_age(&envelope(&sent.to_rfc3339(), None)).unwrap();
        assert!(age >= MAIL_RETIRE_MIN_AGE, "plain old mail is retireable");

        // Sent long ago but due tomorrow: not old — an armed wake is not
        // stale, however long ago it was composed.
        let due = chrono::Utc::now() + chrono::Duration::days(1);
        let age = envelope_age(&envelope(
            &(chrono::Utc::now() - chrono::Duration::days(20)).to_rfc3339(),
            Some(&due.to_rfc3339()),
        ))
        .unwrap();
        assert!(
            age < chrono::Duration::days(2),
            "a future wake is not stale"
        );

        // An unparseable timestamp is a maybe: never retire on it.
        assert_eq!(envelope_age(&envelope("not-a-timestamp", None)), None);
    }

    #[test]
    fn admission_backoff_closes_on_rate_limit_and_reopens_on_success() {
        let start = Instant::now();
        let mut backoff = AdmissionBackoff::default();
        assert!(!backoff.is_closed(start));

        backoff.observe(Some(None), false, start);
        assert!(
            backoff.is_closed(start),
            "a rate-limited turn closes admission"
        );
        assert!(backoff.is_closed(start + ADMISSION_BACKOFF_BASE - Duration::from_millis(1)));

        // A plain failure neither extends nor clears the window.
        let window = backoff.closed_until;
        backoff.observe(None, false, start);
        assert_eq!(backoff.closed_until, window);

        backoff.observe(None, true, start);
        assert!(
            !backoff.is_closed(start),
            "a successful turn reopens admission"
        );
        assert_eq!(backoff.consecutive_rate_limits, 0);
    }

    #[test]
    fn admission_backoff_grows_honors_hints_and_caps() {
        let start = Instant::now();
        let mut backoff = AdmissionBackoff::default();
        backoff.observe(Some(None), false, start);
        backoff.observe(Some(None), false, start);
        assert!(
            backoff.is_closed(start + ADMISSION_BACKOFF_BASE * 2 - Duration::from_millis(1)),
            "the second consecutive limit doubles the window"
        );

        let hint = Duration::from_secs(20 * 60);
        let mut hinted = AdmissionBackoff::default();
        hinted.observe(Some(Some(hint)), false, start);
        assert!(
            hinted.is_closed(start + hint - Duration::from_millis(1)),
            "a longer provider hint wins"
        );

        let mut capped = AdmissionBackoff::default();
        for _ in 0..40 {
            capped.observe(Some(None), false, start);
        }
        let limit = crate::maximum_retry_delay_with_jitter(ADMISSION_BACKOFF_MAX);
        assert!(
            !capped.is_closed(start + limit + Duration::from_millis(1)),
            "the window is capped"
        );
    }

    #[test]
    fn rate_limit_survives_the_completion_stringification() {
        let rejection = LanguageModelCompletionError::from_http_status(
            language_model::LanguageModelProviderName::new("test"),
            http_client::StatusCode::TOO_MANY_REQUESTS,
            "Rate limit reached for requests".into(),
            Some(Duration::from_secs(7)),
        );
        let error = anyhow!(rejection).context("turn failed");
        assert_eq!(
            crate::rate_limit_retry_after(&error),
            Some(Some(Duration::from_secs(7)))
        );

        let marked = anyhow::Error::new(crate::MailTurnRateLimited {
            message: "Rate limit reached for requests".into(),
            retry_after: None,
        });
        assert_eq!(marked.to_string(), "Rate limit reached for requests");
        assert_eq!(crate::rate_limit_retry_after(&marked), Some(None));
        assert_eq!(
            crate::rate_limit_retry_after(&anyhow!("other failure")),
            None
        );
    }
}
