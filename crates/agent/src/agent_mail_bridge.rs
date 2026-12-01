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
use settings::{Settings as _, SettingsStore};
use std::path::{Path, PathBuf};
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
    _poller: Task<()>,
    _settings: Subscription,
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
        let poller = cx.spawn({
            let mailroom = mailroom.clone();
            async move |this, cx| {
                let mut ticks: u32 = 0;
                let mut unresolved: HashMap<String, UnresolvedProbe> = HashMap::default();
                loop {
                    cx.background_executor().timer(MAIL_POLL_INTERVAL).await;
                    ticks = ticks.wrapping_add(1);
                    // Retry mail parked for unreachable rigs about once a minute.
                    if ticks.is_multiple_of(OUTBOX_FLUSH_TICKS) {
                        let mailroom = mailroom.clone();
                        cx.background_spawn(async move { mailroom.flush_outbox() })
                            .detach();
                    }
                    // Sync the per-session liveness cutoffs with the session
                    // set: sessions that closed are pruned, sessions that
                    // appeared (a new thread, or a stopped thread the user
                    // just clicked back open) re-enter at `now`, so they
                    // claim only broadcasts sent from then on.
                    let Ok(Some((
                        claims,
                        live_entries,
                        inbox_names,
                        mail_budget,
                        spawn_enabled,
                    ))) = this.update(cx, |agent, cx| {
                            let Some(state) = agent.agent_mail.as_mut() else {
                                return None;
                            };
                            let now = chrono::Utc::now();
                            state
                                .live_since
                                .retain(|session_id, _| agent.sessions.contains_key(session_id));
                            state
                                .spawned_names
                                .retain(|session_id, _| agent.sessions.contains_key(session_id));
                            state
                                .pinned_threads
                                .retain(|session_id, _| agent.sessions.contains_key(session_id));
                            state.waiting_pins.retain(|session_id, pin| {
                                agent.sessions.contains_key(session_id)
                                    && (pin.read(cx).is_waiting_for_mail()
                                        || pin.read(cx).status() != ThreadStatus::Idle)
                            });
                            // The donor keep-alive: re-pick only when the last
                            // one is gone. The pin holds its session's
                            // `AcpThread`, so its release cannot fire while the
                            // pin lives; the session can only vanish through
                            // this prune, after which the next tick re-pins
                            // while any session remains.
                            if state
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
                            let mail_budget = if has_host
                                && state.pinned_threads.len() < fork_settings.mail_spawn_thread_cap
                            {
                                Some(
                                    fork_settings.mail_spawn_thread_cap
                                        - state.pinned_threads.len(),
                                )
                            } else {
                                None
                            };
                            Some((claims, live_entries, inbox_names, mail_budget, spawn_enabled))
                        })
                    else {
                        break;
                    };
                    // The liveness registry backs deliver-time `*@rig`
                    // resolution (issue 046): refresh every ~5 s, prune what
                    // no poller (here or elsewhere) keeps fresh.
                    let (live_mailroom, entries) = (mailroom.clone(), live_entries);
                    cx.background_spawn(async move {
                        if ticks.is_multiple_of(LIVE_REFRESH_TICKS) {
                            live_mailroom.prune_stale_live_entries();
                        }
                        for (name, status, kind) in entries {
                            live_mailroom.write_live_entry(&name, status, kind);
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
                    let (resume_targets, spawn_targets) = if let Some(budget) = mail_budget {
                        let mailroom = mailroom.clone();
                        let pending = cx
                            .background_spawn(async move {
                                discover_orphan_targets(&mailroom, &inbox_names)
                            })
                            .await;
                        unresolved.retain(|name, _| pending.contains(name));
                        let candidates = pending
                            .into_iter()
                            .filter(|name| {
                                unresolved
                                    .get(name)
                                    .is_none_or(|probe| probe.is_due(ticks))
                            })
                            .collect::<Vec<_>>();
                        if candidates.is_empty() {
                            (Vec::new(), Vec::new())
                        } else {
                            match lookup_saved_threads(cx, candidates.clone()).await {
                                Ok(resolved) => {
                                    let (resume, spawn) = route_orphan_targets(
                                        candidates,
                                        resolved,
                                        spawn_enabled,
                                        budget,
                                        &mut unresolved,
                                        ticks,
                                    );
                                    (resume, spawn)
                                }
                                Err(error) => {
                                    log::error!(
                                        "agent-mail: looking up saved threads failed: {error:#}"
                                    );
                                    (Vec::new(), Vec::new())
                                }
                            }
                        }
                    } else {
                        (Vec::new(), Vec::new())
                    };
                    let claimed = if claims.is_empty() {
                        Vec::new()
                    } else {
                        let mailroom = mailroom.clone();
                        cx.background_spawn(async move { claim_inboxes(&mailroom, claims) })
                            .await
                    };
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
                    // Issue 080: the arm leg. The waiting flag + keep-alive
                    // pin arm on the send-message tool path when a mail goes
                    // out; a thread that parked on a wake scheduled through
                    // the CLI lane never armed either, so its row read
                    // Completed and, once its view closed, nothing kept the
                    // session alive to claim the wake. Scheduled rows still in
                    // `later/` name the sessions parked waiting; arm flag +
                    // pin for those. This runs after the claim step, so due
                    // mail has already left `later/` and just-delivered wakes
                    // don't re-arm, and only rows due beyond the next tick
                    // arm (one that comes due mid-tick is promoted and
                    // delivered without ever needing the flag).
                    if ticks.is_multiple_of(SCHEDULED_RECONCILE_TICKS) {
                        let mailroom = mailroom.clone();
                        let Ok(pairs) = this.update(cx, |agent, _| {
                            agent
                                .sessions
                                .keys()
                                .map(|session_id| {
                                    let name = agent.mail_name_for_session(session_id);
                                    (session_id.clone(), name)
                                })
                                .collect::<Vec<_>>()
                        }) else {
                            break;
                        };
                        let waiting_sessions = cx
                            .background_spawn(async move {
                                let arm_after = chrono::Utc::now() + MAIL_POLL_INTERVAL;
                                pairs
                                    .into_iter()
                                    .filter_map(|(session_id, name)| {
                                        mailroom
                                            .scheduled(std::slice::from_ref(&name))
                                            .ok()
                                            .filter(|mail| {
                                                mail.iter().any(|envelope| {
                                                    envelope.mode != MailMode::Fyi
                                                        && envelope
                                                            .deliver_at
                                                            .as_deref()
                                                            .and_then(|at| {
                                                                chrono::DateTime::parse_from_rfc3339(
                                                                    at,
                                                                )
                                                                .ok()
                                                            })
                                                            .is_some_and(|due| {
                                                                due.with_timezone(&chrono::Utc)
                                                                    > arm_after
                                                            })
                                                })
                                            })
                                            .map(|_| session_id)
                                    })
                                    .collect::<Vec<_>>()
                            })
                            .await;
                        let Ok(()) = this.update(cx, |agent, cx| {
                            for session_id in waiting_sessions {
                                if let Some(session) = agent.sessions.get(&session_id)
                                    && let Some(acp_thread) = session.acp_thread.upgrade()
                                {
                                    acp_thread.update(cx, |thread, cx| {
                                        thread.set_waiting_for_mail(true, cx)
                                    });
                                    agent.pin_waiting_thread(&session_id, acp_thread);
                                }
                            }
                        }) else {
                            break;
                        };
                    }
                    if claimed.is_empty() && claimed_spawns.is_empty() && claimed_resumes.is_empty()
                    {
                        continue;
                    }
                    let Ok((mut deliveries, resume_tasks)) = this.update(cx, |agent, cx| {
                        let mut deliveries = Vec::new();
                        for (name, mail) in claimed_spawns {
                            let message_count = mail.len();
                            let (workspace, mail) = extract_workspace_target(mail);
                            match agent.spawn_mail_thread(&name, workspace.as_deref(), cx) {
                                Some(session_id) => {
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
                                let task = agent.open_saved_mail_thread(&target, cx);
                                task.map(|task| (target, mail, task))
                            })
                            .collect::<Vec<_>>();
                        deliveries.extend(claimed.into_iter().filter_map(|(session_id, mail)| {
                            agent.post_agent_mail(&session_id, mail, cx)
                        }));
                        (deliveries, resume_tasks)
                    }) else {
                        break;
                    };
                    for (target, mail, task) in resume_tasks {
                        let inbox = target.inbox.clone();
                        match task.await {
                            Ok(acp_thread) => {
                                let Ok(delivery) = this.update(cx, |agent, cx| {
                                    if let Some(name) = target.name_override.clone()
                                        && let Some(state) = agent.agent_mail.as_mut()
                                    {
                                        state
                                            .spawned_names
                                            .insert(target.session_id.clone(), name);
                                    }
                                    agent.pin_mail_thread(&target.session_id, acp_thread);
                                    agent.post_agent_mail(&target.session_id, mail, cx)
                                }) else {
                                    break;
                                };
                                if let Some(delivery) = delivery {
                                    deliveries.push(delivery);
                                }
                            }
                            Err(error) => log::error!(
                                "agent-mail: could not resume the saved thread for inbox \
                                 {inbox}; dropping {} message(s): {error:#}",
                                mail.len()
                            ),
                        }
                    }
                    for delivery in deliveries {
                        cx.update(|cx| delivery.start(cx).detach_and_log_err(cx));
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

/// Inbox names holding waking mail that no live session claims: each one asks
/// for a thread that is not live (resume) or does not exist yet (spawn).
fn discover_orphan_targets(mailroom: &Mailroom, live_names: &[String]) -> Vec<String> {
    orphan_names(mailroom, live_names)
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

/// Splits orphan inboxes into resumes (names that resolved to a saved
/// thread) and spawns (unknown non-`zed-*` names, when spawning is on), under
/// one shared budget with resumes first. A name that resolves to a saved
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
            unresolved.insert(name, probe);
        }
    }
    let resume = resolved.into_iter().take(budget).collect::<Vec<_>>();
    let spawn = spawn
        .into_iter()
        .take(budget - resume.len())
        .collect::<Vec<_>>();
    (resume, spawn)
}

/// Inbox names with pending mail that no live session claims, minus the
/// machine-reserved inboxes: `zed-*` names a specific (historical) session,
/// `_any` is the shared `*@rig` fallback claimed by whichever agent gets
/// there first.
fn orphan_names(mailroom: &Mailroom, live_names: &[String]) -> Vec<String> {
    mailroom
        .pending_names()
        .into_iter()
        .filter(|name| name != ANY_NAME)
        .filter(|name| !live_names.contains(name))
        .collect()
}

/// Whether `name` holds mail that should start (or continue) a turn: an
/// fyi-only batch never wakes anyone, so it never spawns or resumes either.
fn has_waking_mail(mailroom: &Mailroom, name: &String) -> bool {
    mailroom
        .peek(std::slice::from_ref(name))
        .is_ok_and(|mail| mail.iter().any(|envelope| envelope.mode != MailMode::Fyi))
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

    /// Records the workspace project whose connection created this agent as
    /// the cold-start host for mail-driven threads (issue 082). The first
    /// live project wins; a later connection only replaces a dead one.
    pub fn set_mail_home_project(&mut self, project: &Entity<Project>) {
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
    ) -> Option<acp_v2::SessionId> {
        let (project, work_dirs) = match workspace {
            Some(target) => match self.mail_host_for_workspace(target, cx) {
                Some((project, dirs)) => (project, dirs),
                None => {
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
        Some(session_id)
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
    /// them alive itself.
    pub(crate) fn pin_mail_thread(
        &mut self,
        session_id: &acp_v2::SessionId,
        acp_thread: Entity<acp_thread::AcpThread>,
    ) {
        if let Some(state) = self.agent_mail.as_mut() {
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
        if let Some(state) = self.agent_mail.as_mut() {
            state.waiting_pins.insert(session_id.clone(), acp_thread);
        }
    }

    /// Queues claimed mail like a `send_message` from a local thread, so an
    /// idle thread starts a turn and a busy one gets it when its turn ends —
    /// unless the envelope's mode asks otherwise (issue 046): `steering` ends
    /// the running turn at the next message boundary, `urgent` preempts it,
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
        let messages = mail
            .into_iter()
            .map(|envelope| thread_mailbox::MailboxMessage {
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
            });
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
            target.update(cx, |thread, _| thread.set_end_turn_at_next_boundary(true));
        } else if urgent {
            let _completion = preempt_and_deliver(target, session_id.clone(), cx.entity(), cx);
        }
        None
    }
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
            body: body.into(),
        }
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
                    resolved_to: report.resolved_to,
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
}
