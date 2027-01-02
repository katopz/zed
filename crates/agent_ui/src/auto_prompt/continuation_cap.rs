//! Issues 124/127: the continuation-thread admission cap.
//!
//! `max_concurrent_streams` bounds repaint pressure and escalates past itself
//! after 20 minutes; this cap bounds the account-wide usage budget and never
//! escalates. The census lists every continuation-ARMED thread, but only
//! ACTIVE ones (generating, a pending auto-prompt continuation, a queued fork)
//! are priced against the cap: a thread asleep on a future wake or an awaited
//! rig job burns nothing until its trigger fires, and pricing it walled boxes
//! at "11 armed / cap 3" with nothing spinning (issue 127). Top-level
//! threads are priced in their provider's own lane — Codex, Claude and
//! Zed-native GLM each get their own cap value (issue 144: default 2 + 2 + 2,
//! `max_active_continuation_threads_<lane>`) — while subagents (any model),
//! custom external agents (issue 138) and the declared verdict/boss roles
//! (issue 144) are listed as excluded and never counted.
//!
//! The census spans every agent panel in the process — each Zed window has
//! its own panel, and per-panel censuses let two windows each admit under one
//! cap and overwrite each other's snapshot. One leader panel (the first live
//! one registered) publishes the snapshot and runs the sweep.
//!
//! Three gates read it: an automatic stop parks instead of deciding
//! ([`park_stop_over_cap`]), an overflow fork's successor is created with auto
//! prompt off and unsubmitted ([`fork_admission`]) — and resubmitted by the
//! sweep once the box is under the cap — and the boss skips its re-fires
//! (through the published snapshot). Two decisions racing can both see cap−1
//! and overshoot by one; accepted, and the sweep converges it.

use std::collections::HashSet;

use agent_client_protocol::schema::v2 as acp;
use agent_mail::census::{ArmSignals, ArmedThread, Census, PriceClass, Provider};
use gpui::{AnyWindowHandle, App, AppContext as _, Entity, EntityId, Global, WeakEntity};

use super::AutoPromptState;
use crate::conversation_view::ThreadView;
use crate::{AgentPanel, ConversationView};

/// Every agent panel in the process with the window hosting it.
#[derive(Default)]
struct CensusPanels(Vec<(WeakEntity<AgentPanel>, AnyWindowHandle)>);

impl Global for CensusPanels {}

pub(crate) fn register_panel(panel: WeakEntity<AgentPanel>, window: AnyWindowHandle, cx: &mut App) {
    let panels = cx.default_global::<CensusPanels>();
    panels.0.retain(|(panel, _)| panel.upgrade().is_some());
    panels.0.push((panel, window));
}

fn live_panels(cx: &App) -> Vec<(Entity<AgentPanel>, AnyWindowHandle)> {
    cx.try_global::<CensusPanels>()
        .map(|panels| {
            panels
                .0
                .iter()
                .filter_map(|(panel, window)| panel.upgrade().map(|panel| (panel, *window)))
                .collect()
        })
        .unwrap_or_default()
}

/// The panel that publishes the snapshot and sweeps: the first live one, so
/// exactly one window acts per tick.
fn is_leader(panel: EntityId, cx: &App) -> bool {
    live_panels(cx)
        .first()
        .is_some_and(|(leader, _)| leader.entity_id() == panel)
}

/// Sessions with an awaited rig job (issue 121), refreshed by
/// [`census_tick`] off the main thread: the job records are files, and the
/// gates run on the foreground.
#[derive(Default)]
pub(crate) struct AwaitedJobSessions(pub(crate) HashSet<String>);

impl Global for AwaitedJobSessions {}

/// Threads the cap sweep turned auto prompt off on, so only those are turned
/// back on after the drain — never a thread the user switched off.
#[derive(Default)]
pub(crate) struct CapToggledThreads(pub(crate) HashSet<acp::SessionId>);

impl Global for CapToggledThreads {}

/// The sweep's last hold verdict, so a steady hold is journaled once rather
/// than every tick.
#[derive(Default)]
struct LastSweepHold(Option<String>);

impl Global for LastSweepHold {}

/// First words of the blocked-successor banner. The sweep finds blocked
/// successors by it, and strips it before resubmitting — a successor reading
/// "continuation blocked" would stand itself down.
const BLOCKED_BANNER_PREFIX: &str = "> **continuation blocked:";

pub(crate) fn arm_signals(thread_view: &Entity<ThreadView>, cx: &App) -> ArmSignals {
    let thread_view = thread_view.read(cx);
    let thread = thread_view.thread.read(cx);
    let session_id = thread.session_id();
    let state = &thread_view.fork.auto_prompt_state;
    let now = chrono::Utc::now();
    ArmSignals {
        generating: matches!(thread.status(), acp_thread::ThreadStatus::Generating),
        // A detached terminal owns a continuation task. A rig job parks
        // until mail arrives, even before the next job census refresh.
        chain_pending: thread_view.fork.auto_prompt_enabled
            && match state {
                AutoPromptState::Processing | AutoPromptState::Scheduled => true,
                AutoPromptState::WaitingForBackground => {
                    thread_view.fork.awaited_jobs_detail.is_none()
                }
                AutoPromptState::Idle
                | AutoPromptState::Failed(_)
                | AutoPromptState::ForkQueued { .. } => false,
            },
        pending_wake: cx
            .try_global::<agent::MailInboxes>()
            .and_then(|inboxes| inboxes.scheduled_wake(session_id))
            .is_some_and(|wake| wake.due > now && !wake.is_overdue(now)),
        awaited_job: cx
            .try_global::<AwaitedJobSessions>()
            .is_some_and(|sessions| sessions.0.contains(session_id.0.as_ref())),
        fork_queued: matches!(state, AutoPromptState::ForkQueued { .. }),
    }
}

/// The provider lane a thread's connection bills (issue 143); `None` for a
/// custom ACP agent the census does not price.
pub(crate) fn thread_provider(thread: &acp_thread::AcpThread) -> Option<Provider> {
    let connection = thread.connection();
    if connection
        .clone()
        .downcast::<agent::NativeAgentConnection>()
        .is_some()
    {
        return Some(Provider::Glm);
    }
    match connection.agent_id().0.as_ref() {
        agent_servers::CODEX_ID => Some(Provider::Codex),
        agent_servers::CLAUDE_AGENT_ID => Some(Provider::Claude),
        _ => None,
    }
}

/// Declared roles win over the transport (issue 144): a verdict reviewer
/// session (registered by `request_verdict` at spawn) and the thread
/// answering the `boss` inbox are never priced, whichever lane they run on.
fn price_class(thread: &acp_thread::AcpThread, cx: &App) -> PriceClass {
    let session_id = thread.session_id();
    if acp_thread::verdict::is_active(session_id) {
        return PriceClass::Verdict;
    }
    let is_boss = cx
        .try_global::<agent::MailInboxes>()
        .and_then(|inboxes| inboxes.live_inbox(session_id))
        .is_some_and(|inbox| inbox == agent_mail::BOSS_INBOX);
    if is_boss {
        return PriceClass::Boss;
    }
    PriceClass::of(
        thread.parent_session_id().is_some(),
        thread_provider(thread),
    )
}

pub(crate) fn armed_thread(
    thread_view: &Entity<ThreadView>,
    window: u64,
    cx: &App,
) -> Option<ArmedThread> {
    let signals = arm_signals(thread_view, cx);
    if !signals.is_armed() {
        return None;
    }
    let view = thread_view.read(cx);
    let thread = view.thread.read(cx);
    let class = price_class(thread, cx);
    Some(ArmedThread {
        session: thread.session_id().to_string(),
        title: thread
            .title()
            .map(|title| title.to_string())
            .unwrap_or_default(),
        signals,
        class,
        window,
    })
}

/// The armed threads across every panel in the process, minus `skip_view`'s
/// (a deciding view is leased while it decides, and it is the one asking).
fn process_armed(skip_view: Option<EntityId>, cx: &App) -> Vec<ArmedThread> {
    live_panels(cx)
        .into_iter()
        .flat_map(|(panel, window)| {
            panel
                .read(cx)
                .continuation_census(cx, skip_view, window.window_id().as_u64())
        })
        .collect()
}

/// [`process_armed`] for a gate, which may run before any panel registered
/// (tests, first frame): falls back to the deciding view's own panel.
fn others_armed(
    conversation_view: &ConversationView,
    skip_view: EntityId,
    cx: &App,
) -> Vec<ArmedThread> {
    if cx
        .try_global::<CensusPanels>()
        .is_some_and(|panels| !panels.0.is_empty())
    {
        return process_armed(Some(skip_view), cx);
    }
    conversation_view
        .workspace()
        .upgrade()
        .and_then(|workspace| workspace.read(cx).panel::<AgentPanel>(cx))
        .map(|panel| panel.read(cx).continuation_census(cx, Some(skip_view), 0))
        .unwrap_or_default()
}

pub(super) fn journal_in_background(
    gate: &'static str,
    verdict: &'static str,
    census_line: String,
    thread: String,
    note: String,
    cx: &App,
) {
    cx.background_spawn(async move {
        auto_prompt::journal_census_gate(gate, verdict, &census_line, &thread, &note);
    })
    .detach();
}

/// The census a gate decides on: other threads, active priced, dormant shown.
struct GateView {
    census: Census,
    breakdown: String,
    blocked: bool,
}

fn gate_view(
    conversation_view: &ConversationView,
    skip_view: EntityId,
    applicant: PriceClass,
    cx: &App,
) -> GateView {
    let census = auto_prompt::continuation_census(
        others_armed(conversation_view, skip_view, cx),
        chrono::Utc::now().timestamp(),
    );
    let breakdown = format!("applicant={applicant:?} {}", census.breakdown());
    let blocked = census.blocks_continuation(applicant);
    GateView {
        census,
        breakdown,
        blocked,
    }
}

/// Stop-time gate: at the cap, an automatic stop parks instead of deciding,
/// and the stop is tagged for the boss to re-fire once the census drops.
/// A thread in the overflow machinery (window full, or past the fork gate)
/// is exempt — its Summary and fork are the continuation contract, and the
/// fork carries its own gate ([`fork_admission`]). Returns whether it parked.
pub(super) fn park_stop_over_cap(
    conversation_view: &ConversationView,
    thread: &Entity<acp_thread::AcpThread>,
    stop_reason: &acp::StopReason,
    overflow_gate_tokens: usize,
    cx: &mut gpui::Context<ConversationView>,
) -> bool {
    if matches!(stop_reason, acp::StopReason::MaxTokens) {
        return false;
    }
    let in_overflow = thread
        .read(cx)
        .token_usage()
        .is_some_and(|usage| usage.input_tokens as usize > overflow_gate_tokens);
    if in_overflow {
        return false;
    }
    let applicant = price_class(thread.read(cx), cx);
    let view = gate_view(conversation_view, cx.entity().entity_id(), applicant, cx);
    let census_line = view.census.provenance_line();
    let session_id = thread.read(cx).session_id().to_string();
    if !view.blocked {
        journal_in_background(
            "stop",
            "admitted",
            census_line,
            session_id,
            view.breakdown,
            cx,
        );
        return false;
    }
    log::warn!(
        "[auto_prompt] fleet at continuation cap ({census_line}) — parking instead of continuing; the boss re-fires the open work once the census drops (session={session_id}, issue 124)"
    );
    let thread_ref = thread.read(cx);
    let had_summary = thread_ref
        .last_assistant_message_text(cx)
        .is_some_and(|message| message.contains("## Summary"));
    let cwd = thread_ref.work_dirs().and_then(|dirs| {
        dirs.paths()
            .first()
            .map(|dir| dir.to_string_lossy().into_owned())
    });
    {
        let session_id = session_id.clone();
        cx.background_spawn(async move {
            auto_prompt::note_cap_parked_stop(&session_id, cwd.as_deref(), had_summary);
        })
        .detach();
    }
    journal_in_background(
        "stop",
        "parked",
        census_line,
        session_id,
        view.breakdown,
        cx,
    );
    true
}

/// The fork gate's verdict for one overflow successor.
pub(super) struct ForkAdmission {
    pub blocked: bool,
    pub census_line: String,
    pub banner: Option<String>,
}

/// Fork gate: the successor is always created (refusing would strand the
/// handoff and drop the Summary), but a priced fork at capacity has auto
/// prompt off and not submitted, under a banner saying why; the sweep
/// resubmits it once the box is under the cap ([`recovery_target`]). Manual
/// forks are explicit human intent and bypass the gate.
pub(super) fn fork_admission(
    conversation_view: &ConversationView,
    from_session_id: &acp::SessionId,
    is_manual: bool,
    successor: Option<Provider>,
    cx: &mut gpui::Context<ConversationView>,
) -> ForkAdmission {
    // A rerouted successor is admitted against the lane it will bill.
    // A delayed fork must never borrow an unrelated view's exemption.
    let applicant = match successor {
        Some(provider) => PriceClass::of(false, Some(provider)),
        None => conversation_view
            .active_thread()
            .map(|view| view.read(cx).thread.read(cx))
            .filter(|thread| thread.session_id() == from_session_id)
            .map(|thread| price_class(thread, cx))
            .unwrap_or(PriceClass::Priced),
    };
    let view = gate_view(conversation_view, cx.entity().entity_id(), applicant, cx);
    let census_line = view.census.provenance_line();
    let blocked = !is_manual && view.blocked;
    let banner = blocked.then(|| {
        format!(
            "{BLOCKED_BANNER_PREFIX} {} active ≥ cap {} — queued.** \
             This successor was created with auto prompt OFF and not submitted \
             (issues 124/127); Zed resubmits it automatically once the box is under the cap.",
            applicant
                .provider()
                .map_or(view.census.active_count(), |provider| view
                    .census
                    .lane_active(provider)),
            applicant
                .provider()
                .map_or(view.census.cap, |provider| view.census.lane_cap(provider))
        )
    });
    let verdict = match (blocked, is_manual) {
        (true, _) => "blocked",
        (false, true) => "admitted-manual",
        (false, false) => "admitted",
    };
    journal_in_background(
        "fork",
        verdict,
        census_line.clone(),
        from_session_id.to_string(),
        view.breakdown,
        cx,
    );
    if blocked {
        log::warn!(
            "[auto_prompt] overflow fork from {from_session_id:?} over continuation cap ({census_line}) — successor created with auto prompt OFF, queued for resubmission (issue 127)"
        );
    }
    ForkAdmission {
        blocked,
        census_line,
        banner,
    }
}

/// Issue 143 follow-up: an automatic overflow successor runs on the best
/// provider by the `*@rig` route (Codex, then Claude while at least
/// `route_usage_threshold_left` of the window is left — default 75 %, issue
/// 144 — with lane room, then GLM), not blindly on its source's agent — otherwise every
/// GLM chain stays GLM forever. `None` keeps the source agent: manual forks
/// (human intent), subagents, unpriced agents, or the source already best.
pub(super) fn successor_provider(
    conversation_view: &ConversationView,
    from_session_id: &acp::SessionId,
    is_manual: bool,
    available: impl Fn(Provider) -> bool,
    cx: &mut gpui::Context<ConversationView>,
) -> Option<Provider> {
    if is_manual {
        return None;
    }
    let source = conversation_view
        .active_thread()
        .map(|view| view.read(cx).thread.read(cx))
        .filter(|thread| {
            thread.session_id() == from_session_id && thread.parent_session_id().is_none()
        })
        .and_then(thread_provider)?;
    let census = auto_prompt::continuation_census(
        others_armed(conversation_view, cx.entity().entity_id(), cx),
        chrono::Utc::now().timestamp(),
    );
    let inputs = agent_mail::provider_route::RouteInputs {
        threshold_used: auto_prompt::route_usage_threshold_used(),
        usage: Some(provider_usage(cx)),
        census: Some(census),
    };
    let successor = inputs.successor(source, available);
    (successor != source).then_some(successor)
}

/// Issue 141 owner law: a thread holding a pending scheduled wake (the
/// sidebar's schedule icon) is never auto-forked — the wake IS its
/// continuation. Without this, an overflowing chain that had armed custody
/// wakes forked a fresh successor every few minutes while the wakes moved
/// along with each handoff. Returns the wake's due time when it blocks.
pub(super) fn pending_wake_blocks_fork(
    from_session_id: &acp::SessionId,
    cx: &App,
) -> Option<chrono::DateTime<chrono::Utc>> {
    let now = chrono::Utc::now();
    cx.try_global::<agent::MailInboxes>()
        .and_then(|inboxes| inboxes.scheduled_wake(from_session_id))
        .filter(|wake| wake.due > now && !wake.is_overdue(now))
        .map(|wake| wake.due)
}

/// Automatic forks one lineage (continuation-chain root) may make in a
/// rolling hour. The fleet-wide 30/hour ceiling never fires on a single
/// runaway chain at ~16–20 forks/hour, and a runaway must not spend the
/// budget other lanes need (issue 141).
pub(crate) const MAX_LINEAGE_FORKS_PER_HOUR: usize = 5;
const LINEAGE_FORK_WINDOW: std::time::Duration = std::time::Duration::from_secs(3_600);

/// Rolling fork timestamps per lineage root.
#[derive(Default)]
pub(crate) struct LineageForks(collections::HashMap<acp::SessionId, Vec<std::time::Instant>>);

impl Global for LineageForks {}

impl LineageForks {
    /// Records a fork for `root` at `now`; `false` (and nothing recorded)
    /// when the lineage already forked [`MAX_LINEAGE_FORKS_PER_HOUR`] times
    /// within the window.
    pub(crate) fn admit(&mut self, root: &acp::SessionId, now: std::time::Instant) -> bool {
        self.0.retain(|_, times| {
            times.retain(|at| now.saturating_duration_since(*at) < LINEAGE_FORK_WINDOW);
            !times.is_empty()
        });
        let times = self.0.entry(root.clone()).or_default();
        if times.len() >= MAX_LINEAGE_FORKS_PER_HOUR {
            return false;
        }
        times.push(now);
        true
    }
}

/// Lineage fork ceiling for one automatic fork. Test binaries skip it, like
/// the fleet-wide ceiling: tests fork one lane repeatedly by design.
pub(super) fn lineage_fork_allowed(root: &acp::SessionId, cx: &mut App) -> bool {
    if cfg!(any(test, feature = "test-support")) {
        return true;
    }
    cx.default_global::<LineageForks>()
        .admit(root, std::time::Instant::now())
}

/// How the sweep changes toggles this tick.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SweepPlan {
    /// Over the cap: turn auto prompt off on these (pending continuations
    /// first — they have not burned yet — then generating ones, whose chain
    /// then ends with the current turn).
    Disable(Vec<acp::SessionId>),
    /// Under the cap: turn one thread the sweep disabled back on. One per
    /// tick, so each re-enable sees a fresh census.
    Enable(acp::SessionId),
    Hold,
}

/// `active` counts ACTIVE threads only — dormant waiters can neither be
/// toggled nor hold the count up, which is what made the issue-124 sweep
/// limit-cycle (issue 127). `candidates` are the active threads whose auto
/// prompt is on, as `(session, generating)`; `already_swept` counts active
/// threads the sweep already switched off (a generating one stays active
/// until its turn ends — counting it again would disable a fresh thread
/// every tick).
pub(crate) fn plan_sweep(
    active: usize,
    already_swept: usize,
    cap: u32,
    mut candidates: Vec<(acp::SessionId, bool)>,
    cap_toggled: &HashSet<acp::SessionId>,
) -> SweepPlan {
    if cap == 0 {
        return SweepPlan::Hold;
    }
    let cap = cap as usize;
    let still_continuing = active.saturating_sub(already_swept);
    if still_continuing > cap {
        candidates.sort_by_key(|(_, generating)| *generating);
        let excess = still_continuing - cap;
        let disable: Vec<_> = candidates
            .into_iter()
            .take(excess)
            .map(|(session, _)| session)
            .collect();
        return if disable.is_empty() {
            SweepPlan::Hold
        } else {
            SweepPlan::Disable(disable)
        };
    }
    if active < cap {
        let mut toggled: Vec<_> = cap_toggled.iter().cloned().collect();
        toggled.sort_by(|a, b| a.0.cmp(&b.0));
        if let Some(session) = toggled.into_iter().next() {
            return SweepPlan::Enable(session);
        }
    }
    SweepPlan::Hold
}

/// Every thread view across the panels, with its session and window.
fn all_thread_views(
    cx: &App,
) -> Vec<(
    acp::SessionId,
    Entity<ThreadView>,
    Entity<AgentPanel>,
    AnyWindowHandle,
)> {
    let mut found = Vec::new();
    for (panel, window) in live_panels(cx) {
        for view in panel.read(cx).conversation_views() {
            let Some(thread_view) = view.read(cx).active_thread().cloned() else {
                continue;
            };
            let session_id = thread_view.read(cx).thread.read(cx).session_id().clone();
            found.push((session_id, thread_view, panel.clone(), window));
        }
    }
    found
}

fn sweep(census: &Census, cx: &mut App) {
    let toggled = cx.default_global::<CapToggledThreads>().0.clone();
    let views = all_thread_views(cx);
    let census_line = census.provenance_line();
    let mut targets = Vec::new();
    let mut enabled = HashSet::new();
    let mut holds = Vec::new();
    // Issue 143: each provider lane has its own cap, so each is swept alone.
    for provider in Provider::ALL {
        let mut candidates = Vec::new();
        let mut already_swept = 0;
        let mut lane_armed = 0;
        let mut lane_dormant = 0;
        for armed in &census.armed {
            if armed.class.provider() == Some(provider) {
                lane_armed += 1;
                lane_dormant += usize::from(!armed.signals.is_active());
            }
        }
        for (session_id, thread_view, _, _) in &views {
            let is_active = census.armed.iter().any(|armed| {
                armed.session == session_id.0.as_ref()
                    && armed.signals.is_active()
                    && armed.class.provider() == Some(provider)
            });
            if !is_active {
                continue;
            }
            let thread_view = thread_view.read(cx);
            if thread_view.fork.auto_prompt_enabled {
                let generating = matches!(
                    thread_view.thread.read(cx).status(),
                    acp_thread::ThreadStatus::Generating
                );
                candidates.push((session_id.clone(), generating));
            } else if toggled.contains(session_id) {
                already_swept += 1;
            }
        }
        let lane_cap = census.lane_cap(provider);
        match plan_sweep(
            census.lane_active(provider),
            already_swept,
            lane_cap,
            candidates,
            &toggled,
        ) {
            SweepPlan::Hold => {
                if lane_dormant > 0 && lane_cap > 0 && lane_armed >= lane_cap as usize {
                    holds.push(provider.as_str());
                }
            }
            SweepPlan::Disable(sessions) => targets.extend(sessions),
            SweepPlan::Enable(session) => {
                enabled.insert(session.clone());
                targets.push(session);
            }
        }
    }
    if targets.is_empty() {
        let hold = (!holds.is_empty()).then(|| format!("hold-dormant:{}", holds.join("+")));
        let previous = cx.default_global::<LastSweepHold>();
        let changed = previous.0 != hold;
        previous.0 = hold.clone();
        if changed && let Some(hold) = hold {
            journal_in_background(
                "sweep",
                "hold-dormant",
                census_line,
                hold,
                census.breakdown(),
                cx,
            );
        }
        return;
    }
    cx.default_global::<LastSweepHold>().0 = None;
    for session_id in targets {
        let enable = enabled.contains(&session_id);
        if let Some((_, thread_view, panel, _)) =
            views.iter().find(|(session, ..)| *session == session_id)
        {
            thread_view.update(cx, |thread_view, cx| {
                thread_view.fork.auto_prompt_enabled = enable;
                if !enable
                    && !matches!(
                        thread_view.fork.auto_prompt_state,
                        AutoPromptState::ForkQueued { .. }
                    )
                {
                    // Drops a pending decision, delayed dispatch or
                    // usage-limit wake before it burns. A queued fork's
                    // retry loop sees the toggle and abandons itself.
                    thread_view.fork._auto_prompt_task = None;
                    thread_view.fork.auto_prompt_state = AutoPromptState::Idle;
                }
                cx.notify();
            });
            panel.update(cx, |panel, _| {
                panel.record_auto_prompt_choice(session_id.clone(), enable)
            });
        }
        let toggled = cx.default_global::<CapToggledThreads>();
        if enable {
            toggled.0.remove(&session_id);
        } else {
            toggled.0.insert(session_id.clone());
        }
        log::warn!(
            "[auto_prompt] continuation cap sweep: auto prompt {} on {session_id:?} ({census_line}, issue 127)",
            if enable { "re-enabled" } else { "switched off" },
        );
        journal_in_background(
            "sweep",
            if enable { "re-enabled" } else { "switched-off" },
            census_line.clone(),
            session_id.to_string(),
            census.breakdown(),
            cx,
        );
    }
}

/// A blocked successor to resubmit this tick: the oldest eligible
/// never-sent thread whose editor still holds the blocked banner. One per
/// tick, so each resubmission sees a fresh census.
fn recovery_target(
    census: &Census,
    cx: &App,
) -> Option<(Entity<ThreadView>, Entity<AgentPanel>, AnyWindowHandle)> {
    all_thread_views(cx)
        .into_iter()
        .find(|(_, thread_view, _, _)| can_recover(thread_view.read(cx), census, cx))
        .map(|(_, thread_view, panel, window)| (thread_view, panel, window))
}

pub(crate) fn can_recover(thread_view: &ThreadView, census: &Census, cx: &App) -> bool {
    !thread_view.fork.auto_prompt_enabled
        && thread_view.thread.read(cx).entries().is_empty()
        && thread_view
            .message_editor
            .read(cx)
            .text(cx)
            .trim_start()
            .starts_with(BLOCKED_BANNER_PREFIX)
        && !census.blocks_continuation(price_class(thread_view.thread.read(cx), cx))
}

pub(crate) fn send_handoff(
    thread_view: &mut ThreadView,
    window: &mut gpui::Window,
    cx: &mut gpui::Context<ThreadView>,
) {
    let text = thread_view.message_editor.read(cx).text(cx);
    let handoff = strip_blocked_banner(&text).to_string();
    thread_view.message_editor.update(cx, |editor, cx| {
        editor.set_message(
            vec![acp::ContentBlock::Text(acp::TextContent::new(handoff))],
            window,
            cx,
        );
    });
    thread_view.fork.auto_prompt_enabled = true;
    thread_view.send(window, cx);
}

/// The handoff with its blocked banner removed.
fn strip_blocked_banner(text: &str) -> &str {
    let trimmed = text.trim_start();
    if !trimmed.starts_with(BLOCKED_BANNER_PREFIX) {
        return text;
    }
    match trimmed.find("\n\n") {
        Some(end) => trimmed[end..].trim_start(),
        None => "",
    }
}

/// One census tick (from each panel's drain loop; only the leader acts):
/// refreshes the awaited-job sessions, publishes the process-wide snapshot,
/// runs the sweep, and resubmits one blocked successor when under the cap.
pub(crate) async fn census_tick(panel: WeakEntity<AgentPanel>, cx: &mut gpui::AsyncApp) {
    let panel_id = panel.entity_id();
    let sessions = cx.update(|cx| {
        if !is_leader(panel_id, cx) {
            return None;
        }
        Some(
            all_thread_views(cx)
                .into_iter()
                .map(|(session_id, ..)| {
                    let inbox = cx
                        .try_global::<agent::MailInboxes>()
                        .and_then(|inboxes| inboxes.live_inbox(&session_id))
                        .map(str::to_string)
                        .unwrap_or_else(|| agent::native_thread_mail_name(&session_id));
                    (session_id.to_string(), inbox)
                })
                .collect::<Vec<_>>(),
        )
    });
    let Some(sessions) = sessions else {
        return;
    };
    let awaited = cx
        .background_spawn(async move {
            let Ok(mailroom) = agent_mail::Mailroom::from_env() else {
                return HashSet::new();
            };
            let now = chrono::Utc::now();
            sessions
                .into_iter()
                .filter(|(session_id, inbox)| {
                    !agent_mail::session_record::awaited_jobs(
                        &mailroom,
                        session_id,
                        std::slice::from_ref(inbox),
                        now,
                    )
                    .is_empty()
                })
                .map(|(session_id, _)| session_id)
                .collect::<HashSet<_>>()
        })
        .await;
    let (census, recovery) = cx.update(|cx| {
        cx.set_global(AwaitedJobSessions(awaited));
        let census = auto_prompt::continuation_census(
            process_armed(None, cx),
            chrono::Utc::now().timestamp(),
        );
        sweep(&census, cx);
        let recovery = recovery_target(&census, cx);
        (census, recovery)
    });
    if let Some((thread_view, panel, window)) = recovery {
        let census_line = census.provenance_line();
        let resubmitted = cx.update_window(window, |_, window, cx| {
            let session_id = thread_view.update(cx, |thread_view, cx| {
                send_handoff(thread_view, window, cx);
                thread_view.thread.read(cx).session_id().clone()
            });
            panel.update(cx, |panel, _| {
                panel.record_auto_prompt_choice(session_id.clone(), true)
            });
            session_id
        });
        match resubmitted {
            Ok(session_id) => {
                log::warn!(
                    "[auto_prompt] blocked successor {session_id:?} resubmitted — box under the continuation cap ({census_line}, issue 127)"
                );
                cx.update(|cx| {
                    journal_in_background(
                        "fork",
                        "resubmitted",
                        census_line,
                        session_id.to_string(),
                        String::new(),
                        cx,
                    )
                });
            }
            Err(error) => {
                log::warn!("[auto_prompt] blocked successor resubmission failed: {error:#}")
            }
        }
    }
    let usage = cx.update(provider_usage);
    cx.background_spawn(async move {
        auto_prompt::publish_census(&census);
        auto_prompt::publish_provider_usage(&usage);
    })
    .await;
}

/// The highest used fraction over a provider's windows; a window whose
/// reset already passed counts as empty (a Codex reading is only as fresh as
/// the last Codex turn on this machine).
fn max_window_use(
    windows: impl IntoIterator<Item = crate::claude_usage::UsageWindow>,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<f32> {
    windows
        .into_iter()
        .map(|window| match window.resets_at {
            Some(resets_at) if resets_at <= now => 0.0,
            _ => window.used,
        })
        .reduce(f32::max)
}

/// Issue 143: the readings the `*@rig` router routes by. Starting the stores
/// here (the leader's tick, never in tests) is what gives the router a
/// reading on a box that has not opened a Codex or Claude thread yet.
fn provider_usage(cx: &mut App) -> agent_mail::provider_route::ProviderUsage {
    let now = chrono::Utc::now();
    let codex = crate::codex_usage::CodexUsageStore::global(cx)
        .read(cx)
        .usage()
        .and_then(|usage| max_window_use(usage.windows.iter().map(|window| window.usage), now));
    let claude = crate::claude_usage::ClaudeUsageStore::global(cx)
        .read(cx)
        .usage()
        .and_then(|usage| {
            max_window_use(
                [usage.five_hour, usage.seven_day, usage.seven_day_opus]
                    .into_iter()
                    .flatten(),
                now,
            )
        });
    agent_mail::provider_route::ProviderUsage {
        codex,
        claude,
        route_threshold_used: Some(auto_prompt::route_usage_threshold_used()),
        at: now.timestamp(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lineage_fork_ceiling_binds_one_lineage_and_spares_others() {
        let mut forks = LineageForks::default();
        let runaway = acp::SessionId::new("runaway-root");
        let other = acp::SessionId::new("other-root");
        let start = std::time::Instant::now();
        for _ in 0..MAX_LINEAGE_FORKS_PER_HOUR {
            assert!(forks.admit(&runaway, start));
        }
        assert!(!forks.admit(&runaway, start), "the next fork is refused");
        assert!(
            forks.admit(&other, start),
            "other lineages keep their budget"
        );
        let later = start + LINEAGE_FORK_WINDOW + std::time::Duration::from_secs(1);
        assert!(forks.admit(&runaway, later), "the window rolls over");
    }

    fn session(id: &str) -> acp::SessionId {
        acp::SessionId::new(id)
    }

    #[test]
    fn sweep_disables_pending_before_generating_and_only_the_excess() {
        let plan = plan_sweep(
            5,
            0,
            3,
            vec![
                (session("gen-a"), true),
                (session("queued-b"), false),
                (session("gen-c"), true),
            ],
            &HashSet::new(),
        );
        assert_eq!(
            plan,
            SweepPlan::Disable(vec![session("queued-b"), session("gen-a")])
        );
    }

    #[test]
    fn sweep_holds_at_cap_and_re_enables_one_under_it() {
        let toggled: HashSet<_> = [session("b"), session("a")].into_iter().collect();
        assert_eq!(plan_sweep(3, 0, 3, Vec::new(), &toggled), SweepPlan::Hold);
        assert_eq!(
            plan_sweep(2, 0, 3, Vec::new(), &toggled),
            SweepPlan::Enable(session("a"))
        );
        assert_eq!(
            plan_sweep(2, 0, 3, Vec::new(), &HashSet::new()),
            SweepPlan::Hold
        );
    }

    #[test]
    fn sweep_does_not_re_disable_for_threads_it_already_switched_off() {
        // Two swept threads are still finishing their turn: 5 armed, 3
        // continuing, at the cap — nothing more to disable.
        assert_eq!(
            plan_sweep(5, 2, 3, vec![(session("a"), true)], &HashSet::new()),
            SweepPlan::Hold
        );
    }

    #[test]
    fn dormant_waiters_never_drive_the_sweep() {
        // Issue 127: 1 active + 10 dormant waiters. The old armed-priced
        // sweep disabled here and re-enabled next tick, forever.
        let toggled: HashSet<_> = [session("a")].into_iter().collect();
        assert_eq!(
            plan_sweep(1, 0, 3, vec![(session("gen"), true)], &toggled),
            SweepPlan::Enable(session("a"))
        );
        assert_eq!(
            plan_sweep(1, 0, 3, vec![(session("gen"), true)], &HashSet::new()),
            SweepPlan::Hold
        );
    }

    #[test]
    fn the_blocked_banner_is_stripped_before_resubmission() {
        let text = format!(
            "{BLOCKED_BANNER_PREFIX} 3 active ≥ cap 3 — queued.** more\n\n## 1. Thread Summary\n\nwork"
        );
        assert_eq!(strip_blocked_banner(&text), "## 1. Thread Summary\n\nwork");
        assert_eq!(strip_blocked_banner("## 1. plain"), "## 1. plain");
    }

    #[test]
    fn max_window_use_takes_the_fullest_window_and_drops_reset_ones() {
        use crate::claude_usage::UsageWindow;
        let now = chrono::Utc::now();
        let window = |used: f32, offset_minutes: i64| UsageWindow {
            used,
            resets_at: Some(now + chrono::Duration::minutes(offset_minutes)),
        };
        assert_eq!(
            max_window_use([window(0.2, 30), window(0.7, 600)], now),
            Some(0.7)
        );
        assert_eq!(
            max_window_use([window(0.2, 30), window(0.9, -5)], now),
            Some(0.2)
        );
        assert_eq!(max_window_use([], now), None);
    }

    #[test]
    fn sweep_is_off_when_the_cap_is_unlimited() {
        assert_eq!(
            plan_sweep(50, 0, 0, vec![(session("a"), false)], &HashSet::new()),
            SweepPlan::Hold
        );
    }
}
