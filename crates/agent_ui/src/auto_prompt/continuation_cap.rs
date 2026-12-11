//! Issue 124: the continuation-thread admission cap.
//!
//! `max_concurrent_streams` bounds repaint pressure and escalates past itself
//! after 20 minutes; this cap bounds the account-wide usage budget and never
//! escalates. It counts continuation-ARMED threads — generating, a pending
//! auto-prompt continuation, an armed wake, an awaited rig job or a queued
//! fork — so idle threads, however many, are inventory rather than load.
//! Three gates read it: an automatic stop parks instead of deciding
//! ([`park_stop_over_cap`]), an overflow fork's successor is created with auto
//! prompt off ([`fork_admission`]), and the boss skips its re-fires (through
//! the snapshot [`census_tick`] publishes). Two decisions racing can both see
//! cap−1 and overshoot by one; accepted in v1, and the tick's sweep is the
//! convergence act.

use std::collections::HashSet;

use agent_client_protocol::schema::v2 as acp;
use agent_mail::census::{ArmSignals, ArmedThread, Census};
use gpui::{App, AppContext as _, Entity, EntityId, Global};

use super::AutoPromptState;
use crate::conversation_view::ThreadView;
use crate::{AgentPanel, ConversationView};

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

pub(crate) fn arm_signals(thread_view: &Entity<ThreadView>, cx: &App) -> ArmSignals {
    let thread_view = thread_view.read(cx);
    let thread = thread_view.thread.read(cx);
    let session_id = thread.session_id();
    let state = &thread_view.fork.auto_prompt_state;
    let now = chrono::Utc::now();
    ArmSignals {
        generating: matches!(thread.status(), acp_thread::ThreadStatus::Generating),
        chain_pending: thread_view.fork.auto_prompt_enabled
            && matches!(
                state,
                AutoPromptState::Processing
                    | AutoPromptState::Scheduled
                    | AutoPromptState::WaitingForBackground
            ),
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

pub(crate) fn armed_thread(thread_view: &Entity<ThreadView>, cx: &App) -> Option<ArmedThread> {
    let signals = arm_signals(thread_view, cx);
    if !signals.is_armed() {
        return None;
    }
    let thread = thread_view.read(cx).thread.read(cx);
    Some(ArmedThread {
        session: thread.session_id().to_string(),
        title: thread
            .title()
            .map(|title| title.to_string())
            .unwrap_or_default(),
        signals,
    })
}

/// The armed threads other than `skip_view`'s (the deciding view: it is
/// leased while it decides, and it is the one asking for admission).
fn others_armed(conversation_view: &ConversationView, skip_view: EntityId, cx: &App) -> Vec<ArmedThread> {
    conversation_view
        .workspace()
        .upgrade()
        .and_then(|workspace| workspace.read(cx).panel::<AgentPanel>(cx))
        .map(|panel| panel.read(cx).continuation_census(cx, Some(skip_view)))
        .unwrap_or_default()
}

fn journal_in_background(
    gate: &'static str,
    verdict: &'static str,
    armed: usize,
    cap: u32,
    thread: String,
    note: String,
    cx: &App,
) {
    cx.background_spawn(async move {
        auto_prompt::journal_census_gate(gate, verdict, armed, cap, &thread, &note);
    })
    .detach();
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
    let cap = auto_prompt::continuation_cap();
    if cap == 0 || matches!(stop_reason, acp::StopReason::MaxTokens) {
        return false;
    }
    let in_overflow = thread
        .read(cx)
        .token_usage()
        .is_some_and(|usage| usage.input_tokens as usize > overflow_gate_tokens);
    if in_overflow {
        return false;
    }
    let armed = others_armed(conversation_view, cx.entity().entity_id(), cx).len();
    let session_id = thread.read(cx).session_id().to_string();
    if !agent_mail::census::at_or_over_cap(armed, cap) {
        journal_in_background("stop", "admitted", armed, cap, session_id, String::new(), cx);
        return false;
    }
    log::warn!(
        "[auto_prompt] fleet at continuation cap ({}) — parking instead of continuing; the boss re-fires the open work once the census drops (session={session_id}, issue 124)",
        agent_mail::census::provenance_line(armed, cap)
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
        armed,
        cap,
        session_id,
        "fleet at continuation cap".to_string(),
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
/// handoff and drop the Summary), but at the cap it is created with auto
/// prompt off and not submitted, under a banner saying why. Manual forks are
/// explicit human intent and bypass the gate.
pub(super) fn fork_admission(
    conversation_view: &ConversationView,
    from_session_id: &acp::SessionId,
    is_manual: bool,
    cx: &mut gpui::Context<ConversationView>,
) -> ForkAdmission {
    let cap = auto_prompt::continuation_cap();
    let armed = others_armed(conversation_view, cx.entity().entity_id(), cx).len();
    let census_line = agent_mail::census::provenance_line(armed, cap);
    let blocked = !is_manual && agent_mail::census::at_or_over_cap(armed, cap);
    let banner = blocked.then(|| {
        format!(
            "> **continuation blocked: {armed} armed ≥ cap {cap} — boss re-queue required.** \
             This successor was created with auto prompt OFF and not submitted (issue 124). \
             Send it, or re-enable auto prompt, once the fleet is under the cap."
        )
    });
    journal_in_background(
        "fork",
        if blocked { "blocked" } else { "admitted" },
        armed,
        cap,
        from_session_id.to_string(),
        if is_manual { "manual".to_string() } else { String::new() },
        cx,
    );
    if blocked {
        log::warn!(
            "[auto_prompt] overflow fork from {from_session_id:?} over continuation cap ({census_line}) — successor created with auto prompt OFF (issue 124)"
        );
    }
    ForkAdmission {
        blocked,
        census_line,
        banner,
    }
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

/// `candidates` are the armed threads whose auto prompt is on, as
/// `(session, generating)`; `armed` counts every armed thread, and
/// `already_swept` how many of those the sweep switched off earlier (a
/// generating one stays armed until its turn ends — counting it again would
/// disable a fresh thread every tick).
pub(crate) fn plan_sweep(
    armed: usize,
    already_swept: usize,
    cap: u32,
    mut candidates: Vec<(acp::SessionId, bool)>,
    cap_toggled: &HashSet<acp::SessionId>,
) -> SweepPlan {
    if cap == 0 {
        return SweepPlan::Hold;
    }
    let cap = cap as usize;
    let still_continuing = armed.saturating_sub(already_swept);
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
    if armed < cap {
        let mut toggled: Vec<_> = cap_toggled.iter().cloned().collect();
        toggled.sort_by(|a, b| a.0.cmp(&b.0));
        if let Some(session) = toggled.into_iter().next() {
            return SweepPlan::Enable(session);
        }
    }
    SweepPlan::Hold
}

/// One census tick (from the panel's drain loop): refreshes the awaited-job
/// sessions, publishes the snapshot for the boss, and runs the sweep.
pub(crate) async fn census_tick(panel: gpui::WeakEntity<AgentPanel>, cx: &mut gpui::AsyncApp) {
    let Ok(sessions) = panel.update(cx, |panel, cx| {
        panel
            .conversation_views()
            .into_iter()
            .filter_map(|view| view.read(cx).active_thread())
            .map(|thread_view| {
                let session_id = thread_view.read(cx).thread.read(cx).session_id().clone();
                let inbox = cx
                    .try_global::<agent::MailInboxes>()
                    .and_then(|inboxes| inboxes.live_inbox(&session_id))
                    .map(str::to_string)
                    .unwrap_or_else(|| agent::native_thread_mail_name(&session_id));
                (session_id.to_string(), inbox)
            })
            .collect::<Vec<_>>()
    }) else {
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
    let Ok(census) = panel.update(cx, |panel, cx| {
        cx.set_global(AwaitedJobSessions(awaited));
        let census = Census {
            armed: panel.continuation_census(cx, None),
            cap: auto_prompt::continuation_cap(),
            at: chrono::Utc::now().timestamp(),
        };
        panel.sweep_continuation_cap(&census, cx);
        census
    }) else {
        return;
    };
    cx.background_spawn(async move { auto_prompt::publish_census(&census) })
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(plan_sweep(2, 0, 3, Vec::new(), &HashSet::new()), SweepPlan::Hold);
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
    fn sweep_is_off_when_the_cap_is_unlimited() {
        assert_eq!(
            plan_sweep(50, 0, 0, vec![(session("a"), false)], &HashSet::new()),
            SweepPlan::Hold
        );
    }
}
