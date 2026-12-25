//! Fork-owned "Rigs" dock panel + status-bar badge (plan 049 T3/T4): what
//! every rig is doing, its managed jobs with a live log tail, this rig's
//! mail, read from the same agent-mail data as `agent-mail top`, and the
//! fleet boss's heartbeat, incidents and recent actions (issue 091).
//!
//! Registered only where agent-mail is set up (`~/.agent-mail/rigs.json`), so
//! no stray icon shows elsewhere (the retired war room's lesson). Polls only
//! while the panel is open; the badge refreshes at most once a minute. Mail
//! is only peeked, never claimed.

use agent_mail::jobs::{JobAction, JobLine};
use agent_mail::rig::{self, RigProbe};
use agent_mail::watch::{
    ActionKind, BossAction, BossBeat, BossStatus, Heartbeat, NextAction, TrackedIncident,
    WaitReason, WorkSnapshot,
};
use agent_mail::{Envelope, MailboxSummary, Mailroom, Rigs};
use gpui::{
    Action, App, AppContext as _, Context, EventEmitter, FocusHandle, Focusable,
    InteractiveElement, IntoElement, MouseButton, ParentElement, Render, SharedString, Stateful,
    StatefulInteractiveElement, Styled, Task, Window, actions, div, px,
};
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use ui::{
    ActiveTheme, Color, Icon, IconButton, IconName, IconSize, Label, LabelSize, Tooltip, prelude::*,
};
use workspace::dock::{DockPosition, Panel, PanelEvent};
use workspace::{StatusItemView, Workspace};

actions!(
    rig_panel,
    [
        /// Toggle the Rigs panel: rig state, managed jobs, and agent mail.
        Toggle,
        /// Focus the Rigs panel.
        ToggleFocus,
    ]
);

const RIG_PANEL_KEY: &str = "RigPanel";
/// Panel tick: the selected running job's log refreshes at this pace.
const TICK: Duration = Duration::from_secs(3);
/// Fleet refresh = this many ticks (15 s): slow on purpose, SSH to every rig.
const FLEET_TICKS: u32 = 5;
const BADGE_EVERY: Duration = Duration::from_secs(60);
const LOG_LINES: usize = 40;
const MAIL_RECENT: usize = 20;
/// Boss section: incidents and actions shown before the lists run on.
const BOSS_INCIDENTS: usize = 12;
const BOSS_ACTIONS: usize = 10;

/// The mailroom, when agent-mail is set up on this machine.
fn installed() -> Option<Arc<Mailroom>> {
    let mailroom = Mailroom::from_env().ok()?;
    mailroom.rigs().ok()?;
    Some(Arc::new(mailroom))
}

pub fn init(cx: &mut App) {
    let Some(mailroom) = installed() else {
        return;
    };
    cx.observe_new(
        move |workspace: &mut Workspace, window, cx: &mut Context<Workspace>| {
            let Some(window) = window else {
                return;
            };
            workspace.register_action(|workspace, _: &Toggle, window, cx| {
                if !workspace.toggle_panel_focus::<RigPanel>(window, cx) {
                    workspace.close_panel::<RigPanel>(window, cx);
                }
            });
            workspace.register_action(|workspace, _: &ToggleFocus, window, cx| {
                workspace.toggle_panel_focus::<RigPanel>(window, cx);
            });
            let panel = cx.new(|cx| RigPanel::new(mailroom.clone(), cx));
            workspace.add_panel(panel, window, cx);
            let badge = cx.new(|cx| RigBadge::new(mailroom.clone(), cx));
            workspace.status_bar().update(cx, |status_bar, cx| {
                status_bar.add_right_item(badge, window, cx)
            });
        },
    )
    .detach();
}

type Fleet = Vec<(String, Result<RigProbe, String>)>;

/// This rig's own state — local file reads only, so it renders before the
/// remote probes return (issue 126).
struct LocalSnapshot {
    rigs: Option<Rigs>,
    mail: MailboxSummary,
    /// The watchdog's state on this rig; its heartbeat reads `NeverRan` where
    /// no tick ever completed here.
    boss: BossStatus,
}

async fn fetch_local(mailroom: Arc<Mailroom>, cx: &gpui::AsyncApp) -> LocalSnapshot {
    cx.background_spawn(async move {
        LocalSnapshot {
            rigs: mailroom.rigs().ok(),
            mail: mailroom.mailbox_summary(MAIL_RECENT),
            boss: mailroom.boss_status(),
        }
    })
    .await
}

/// Probes every rig off the UI thread. Probe-only: the fleet-cache write (and
/// its repo-wide issue scan) belongs to the watchdog tick, not to a view.
async fn fetch_fleet(mailroom: Arc<Mailroom>, cx: &gpui::AsyncApp) -> Result<Fleet, String> {
    cx.background_spawn(async move {
        rig::probe_fleet(&mailroom, &[])
            .map(|results| {
                results
                    .into_iter()
                    .map(|(name, outcome, _)| (name, outcome.map_err(|error| format!("{error:#}"))))
                    .collect()
            })
            .map_err(|error| format!("{error:#}"))
    })
    .await
}

pub struct RigPanel {
    focus_handle: FocusHandle,
    mailroom: Arc<Mailroom>,
    rigs: Option<Rigs>,
    fleet: Fleet,
    fleet_at: Option<Instant>,
    error: Option<String>,
    mail: MailboxSummary,
    collapsed: HashSet<String>,
    selected_job: Option<(String, String)>,
    log: Option<String>,
    open_message: Option<String>,
    /// The inbox folder whose mail is expanded in the Mail section.
    open_inbox: Option<String>,
    confirm_cancel: bool,
    hovered_job: Option<(String, String)>,
    mail_open: bool,
    /// The Boss section's data from the last fleet refresh.
    boss: Option<BossStatus>,
    boss_open: bool,
    poll: Option<Task<()>>,
}

impl EventEmitter<PanelEvent> for RigPanel {}

impl RigPanel {
    fn new(mailroom: Arc<Mailroom>, cx: &mut Context<Self>) -> Self {
        Self {
            focus_handle: cx.focus_handle(),
            mailroom,
            rigs: None,
            fleet: Vec::new(),
            fleet_at: None,
            error: None,
            mail: MailboxSummary::default(),
            collapsed: HashSet::new(),
            selected_job: None,
            log: None,
            open_message: None,
            open_inbox: None,
            confirm_cancel: false,
            hovered_job: None,
            mail_open: true,
            boss: None,
            boss_open: true,
            poll: None,
        }
    }

    fn start_polling(&mut self, cx: &mut Context<Self>) {
        if self.poll.is_some() {
            return;
        }
        let mailroom = self.mailroom.clone();
        self.poll = Some(cx.spawn(async move |this, cx| {
            let mut tick: u32 = 0;
            loop {
                if tick.is_multiple_of(FLEET_TICKS) {
                    let LocalSnapshot { rigs, mail, boss } =
                        fetch_local(mailroom.clone(), cx).await;
                    let applied = this.update(cx, |panel, cx| {
                        panel.rigs = rigs.or(panel.rigs.take());
                        panel.mail = mail;
                        panel.boss = Some(boss);
                        cx.notify();
                    });
                    if applied.is_err() {
                        break;
                    }
                    let fleet = fetch_fleet(mailroom.clone(), cx).await;
                    let applied = this.update(cx, |panel, cx| {
                        match fleet {
                            Ok(fleet) => {
                                panel.fleet = fleet;
                                panel.error = None;
                            }
                            Err(error) => panel.error = Some(error),
                        }
                        panel.fleet_at = Some(Instant::now());
                        cx.notify();
                    });
                    if applied.is_err() {
                        break;
                    }
                }
                let tailing = this
                    .read_with(cx, |panel, _| panel.tailing_job())
                    .ok()
                    .flatten();
                if let Some((rig_name, id)) = tailing {
                    let room = mailroom.clone();
                    let log = cx
                        .background_spawn(async move {
                            room.job_on_rig(&rig_name, &id, JobAction::Log(LOG_LINES))
                        })
                        .await;
                    let applied = this.update(cx, |panel, cx| {
                        panel.log = Some(
                            log.unwrap_or_else(|error| format!("(log unavailable: {error:#})")),
                        );
                        cx.notify();
                    });
                    if applied.is_err() {
                        break;
                    }
                }
                cx.background_executor().timer(TICK).await;
                tick = tick.wrapping_add(1);
            }
        }));
    }

    /// The selected job, while it is still running (finished logs don't change).
    fn tailing_job(&self) -> Option<(String, String)> {
        let (rig_name, id) = self.selected_job.clone()?;
        let running = self
            .probe(&rig_name)?
            .running
            .iter()
            .any(|job| job.id == id);
        (running || self.log.is_none()).then_some((rig_name, id))
    }

    fn probe(&self, rig_name: &str) -> Option<&RigProbe> {
        self.fleet
            .iter()
            .find(|(name, _)| name == rig_name)
            .and_then(|(_, outcome)| outcome.as_ref().ok())
    }

    fn select_job(&mut self, rig_name: String, id: String, cx: &mut Context<Self>) {
        let same = self.selected_job.as_ref() == Some(&(rig_name.clone(), id.clone()));
        self.selected_job = (!same).then_some((rig_name, id));
        self.log = None;
        self.confirm_cancel = false;
        cx.notify();
    }

    fn cancel_selected(&mut self, cx: &mut Context<Self>) {
        let Some((rig_name, id)) = self.selected_job.clone() else {
            return;
        };
        self.confirm_cancel = false;
        let room = self.mailroom.clone();
        cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_spawn(async move {
                    room.job_on_rig(&rig_name, &id, JobAction::Cancel { as_name: None })
                })
                .await;
            this.update(cx, |panel, cx| {
                panel.log = Some(match outcome {
                    Ok(text) => text,
                    Err(error) => format!("cancel failed: {error:#}"),
                });
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn render_rig(
        &self,
        name: &str,
        outcome: &Result<RigProbe, String>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let rig = self.rigs.as_ref().and_then(|rigs| rigs.rigs.get(name));
        let role = rig.and_then(|rig| rig.role.clone()).unwrap_or_default();
        let no_jobs = rig.is_some_and(|rig| !rig.accepts_jobs);
        let (state, state_color) = match outcome {
            Err(_) => ("OFFLINE", Color::Error),
            Ok(probe) if probe.quiet => ("QUIET", Color::Success),
            Ok(_) => ("BUSY", Color::Warning),
        };
        let open = !self.collapsed.contains(name);
        let job_count = outcome
            .as_ref()
            .ok()
            .map(|probe| probe.running.len() + probe.queued.len())
            .unwrap_or(0);
        let toggle_name = name.to_string();

        // Folded-group indicators, like the thread sidebar's collapsed headers:
        // a spinner while busy, an accent dot for owner escalations, an error
        // icon when the probe failed.
        let mut indicators: Vec<AnyElement> = Vec::new();
        if !open {
            match outcome {
                Err(_) => indicators.push(
                    Icon::new(IconName::Close)
                        .size(IconSize::XSmall)
                        .color(Color::Error)
                        .into_any_element(),
                ),
                Ok(probe) => {
                    if !probe.quiet {
                        // Issue 140: no rotation animation here — an animated
                        // icon redirties the whole window every frame, and on
                        // this fleet some rig is ~always not-quiet, so the
                        // panel burned ~1 core redrawing itself at vsync rate.
                        // A static LoadCircle reads as a pending glyph.
                        indicators.push(
                            Icon::new(IconName::LoadCircle)
                                .size(IconSize::XSmall)
                                .color(Color::Muted)
                                .into_any_element(),
                        );
                    }
                    if probe.owner_mail > 0 {
                        indicators.push(
                            Icon::new(IconName::Circle)
                                .size(IconSize::XSmall)
                                .color(Color::Accent)
                                .into_any_element(),
                        );
                    }
                }
            }
        }

        let header = h_flex()
            .id(SharedString::from(format!("rig-header-{name}")))
            .w_full()
            .px_2()
            .py_1()
            .gap_1()
            .cursor_pointer()
            .hover(|row| row.bg(cx.theme().colors().ghost_element_hover))
            .on_click(cx.listener(move |panel, _, _, cx| {
                if !panel.collapsed.remove(&toggle_name) {
                    panel.collapsed.insert(toggle_name.clone());
                }
                cx.notify();
            }))
            .child(
                Icon::new(match open {
                    true => IconName::ChevronDown,
                    false => IconName::ChevronRight,
                })
                .size(IconSize::Small)
                .color(Color::Muted),
            )
            .child(Label::new(name.to_string()).size(LabelSize::Small))
            .child(Label::new(state).size(LabelSize::XSmall).color(state_color))
            .child(
                Label::new(match no_jobs {
                    true => format!("{role} · no jobs"),
                    false => role,
                })
                .size(LabelSize::XSmall)
                .color(Color::Muted),
            )
            .when(!open, |header| header.children(indicators));

        let mut section = v_flex().w_full().child(header);
        if !open {
            if job_count > 0 {
                section = section.child(
                    div().px_2().pb_1().child(
                        Label::new(format!(
                            "{job_count} job{}",
                            if job_count == 1 { "" } else { "s" }
                        ))
                        .size(LabelSize::XSmall)
                        .color(Color::Muted),
                    ),
                );
            }
            return section.into_any_element();
        }
        let probe = match outcome {
            Ok(probe) => probe,
            Err(error) => {
                return section
                    .child(
                        h_flex()
                            .pl_6()
                            .pr_2()
                            .py_0p5()
                            .gap_1p5()
                            .child(
                                Icon::new(IconName::Close)
                                    .size(IconSize::XSmall)
                                    .color(Color::Error),
                            )
                            .child(
                                h_flex().min_w_0().child(
                                    Label::new(error.clone())
                                        .size(LabelSize::XSmall)
                                        .color(Color::Error)
                                        .truncate(),
                                ),
                            ),
                    )
                    .into_any_element();
            }
        };
        section = section.child(facts_row(probe, cx));
        if !probe.quiet {
            section = section.child(
                h_flex()
                    .pl_6()
                    .pr_2()
                    .py_0p5()
                    .gap_1p5()
                    .child(
                        Icon::new(IconName::Warning)
                            .size(IconSize::XSmall)
                            .color(Color::Warning),
                    )
                    .child(
                        Label::new(format!("not quiet: {}", probe.not_quiet_because.join(", ")))
                            .size(LabelSize::XSmall)
                            .color(Color::Warning),
                    ),
            );
        }
        for job in probe
            .running
            .iter()
            .map(|job| (job, true))
            .chain(probe.queued.iter().map(|job| (job, false)))
        {
            let (job, running) = job;
            section = section.child(self.render_job(name, job, running, cx));
        }
        let mut seen: Vec<(&str, usize)> = Vec::new();
        for contender in &probe.contenders {
            match seen
                .iter_mut()
                .find(|(seen_name, _)| *seen_name == contender.name)
            {
                Some((_, count)) => *count += 1,
                None => seen.push((&contender.name, 1)),
            }
        }
        for (contender_name, count) in seen {
            let where_ = probe
                .contenders
                .iter()
                .find(|contender| contender.name == contender_name)
                .and_then(|contender| contender.cwd.clone().or_else(|| contender.command.clone()))
                .unwrap_or_default();
            let label = match count {
                1 => contender_name.to_string(),
                count => format!("{contender_name} ×{count}"),
            };
            section = section.child(
                Row::new(
                    SharedString::from(format!("contender-{name}-{contender_name}")),
                    IconName::Flame,
                    label,
                )
                .icon_color(Color::Warning)
                .title_color(Color::Warning)
                .meta(vec![(where_, Color::Muted)])
                .tooltip(Some("Heavy process — the rig is not quiet".into()))
                .render(cx),
            );
        }
        for agent in &probe.agents {
            let waiting_for_wake = agent.wake_scheduled;
            section = section.child(
                Row::new(
                    SharedString::from(format!("agent-{}-{}", name, agent.name)),
                    if waiting_for_wake {
                        IconName::CountdownTimer
                    } else {
                        IconName::Person
                    },
                    agent.name.clone(),
                )
                .icon_color(if waiting_for_wake {
                    Color::Accent
                } else {
                    Color::Muted
                })
                .meta(vec![
                    (agent.status.clone(), Color::Muted),
                    (short_path(&agent.cwd).to_string(), Color::Muted),
                ])
                .tooltip(agent.last_paragraph.clone())
                .render(cx),
            );
        }
        for (target, count) in &probe.outbox {
            section = section.child(
                Row::new(
                    SharedString::from(format!("outbox-{name}-{target}")),
                    IconName::Send,
                    target.clone(),
                )
                .meta(vec![(format!("{count} waiting"), Color::Muted)])
                .render(cx),
            );
        }
        if probe.owner_mail > 0 {
            section = section.child(
                Row::new(
                    SharedString::from(format!("owner-mail-{name}")),
                    IconName::Envelope,
                    format!("{} escalation(s) for you", probe.owner_mail),
                )
                .icon_color(Color::Accent)
                .title_color(Color::Accent)
                .meta(vec![(
                    "agent-mail recv --as owner".to_string(),
                    Color::Muted,
                )])
                .render(cx),
            );
        }
        section.into_any_element()
    }

    /// A managed job as a thread-list row: spinner (or poison warning) with
    /// the job title, and a muted `lane · id · for target` metadata line.
    /// Hovering reveals a cancel action; clicking selects it for the log tail.
    fn render_job(
        &self,
        rig_name: &str,
        job: &JobLine,
        running: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let selected = self.selected_job.as_ref() == Some(&(rig_name.to_string(), job.id.clone()));
        let hovered = self.hovered_job.as_ref() == Some(&(rig_name.to_string(), job.id.clone()));
        let poisoned = job.poisoned;
        let (icon, icon_color, spinning) = match (running, poisoned > 0) {
            (true, false) => (IconName::LoadCircle, Color::Muted, true),
            (_, true) => (IconName::Warning, Color::Warning, false),
            (false, false) => (IconName::CountdownTimer, Color::Muted, false),
        };
        let mut meta: Vec<(String, Color)> = Vec::new();
        if let Some(position) = job.position {
            meta.push((format!("#{position}"), Color::Muted));
        }
        if job.urgent {
            meta.push(("URGENT".to_string(), Color::Warning));
        }
        if let Some(lane) = &job.lane {
            meta.push((lane.clone(), Color::Muted));
        }
        if let Some(est_secs) = job.est_secs {
            let demoted = match job.base_est_secs {
                Some(base) => format!(" (real {})", agent_mail::jobs::format_secs(base)),
                None => String::new(),
            };
            meta.push((
                format!(
                    "{} · est {}{demoted}",
                    agent_mail::jobs::job_tier(job.est_secs).as_str(),
                    agent_mail::jobs::format_secs(est_secs)
                ),
                Color::Muted,
            ));
            // Real time used vs the HONEST estimate (a low-priority demote
            // only re-tiers the queue, the work takes as long as before):
            // past it on a running job is the boss's earliest signal to
            // re-tier or cancel it.
            if running && job.overran() {
                meta.push(("over est".to_string(), Color::Warning));
            }
        } else {
            // A missing proposal is a discipline gap the boss should see and
            // fill with `rig set --est`.
            meta.push(("no est".to_string(), Color::Muted));
        }
        meta.push((short_id(&job.id).to_string(), Color::Muted));
        if let Some(notify) = &job.notify {
            meta.push((format!("for {notify}"), Color::Muted));
        }
        if poisoned > 0 {
            meta.push((format!("POISONED ×{poisoned}"), Color::Warning));
        }
        let (select_rig, select_id) = (rig_name.to_string(), job.id.clone());
        let (stop_rig, stop_id) = (rig_name.to_string(), job.id.clone());
        let (hover_rig, hover_id) = (rig_name.to_string(), job.id.clone());
        let row = Row::new(
            SharedString::from(format!("job-{rig_name}-{}", job.id)),
            icon,
            job.title.clone().unwrap_or_else(|| job.text.clone()),
        )
        .icon_color(icon_color)
        .spinning(spinning)
        .title_color(if poisoned > 0 {
            Color::Warning
        } else {
            Color::Default
        })
        .meta(meta)
        .timestamp(job.minutes.map(format_elapsed_minutes))
        .tooltip(Some(job.text.clone()))
        .selected(selected)
        .hovered(hovered)
        .action(
            h_flex()
                .child(
                    IconButton::new(
                        SharedString::from(format!("stop-{rig_name}-{}", job.id)),
                        IconName::Stop,
                    )
                    .icon_size(IconSize::Small)
                    .icon_color(Color::Muted)
                    .tooltip(Tooltip::text("Cancel this job"))
                    .on_click(cx.listener(move |panel, _, _, cx| {
                        panel.selected_job = Some((stop_rig.clone(), stop_id.clone()));
                        panel.log = None;
                        panel.confirm_cancel = true;
                        cx.notify();
                    })),
                )
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .into_any_element(),
        )
        .render(cx);
        row.cursor_pointer()
            .on_click(cx.listener(move |panel, _, _, cx| {
                panel.select_job(select_rig.clone(), select_id.clone(), cx)
            }))
            .on_hover(cx.listener(move |panel, is_hovered: &bool, _, cx| {
                let key = (hover_rig.clone(), hover_id.clone());
                match *is_hovered {
                    true => panel.hovered_job = Some(key),
                    false => {
                        if panel.hovered_job.as_ref()
                            == Some(&(hover_rig.clone(), hover_id.clone()))
                        {
                            panel.hovered_job = None;
                        }
                    }
                }
                cx.notify();
            }))
            .into_any_element()
    }

    fn render_log(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (rig_name, id) = self.selected_job.as_ref()?;
        let text = self.log.clone().unwrap_or_else(|| "loading log…".into());
        let lines: Vec<&str> = text.lines().collect();
        let tail = lines[lines.len().saturating_sub(LOG_LINES)..].to_vec();
        let header = h_flex()
            .justify_between()
            .px_2()
            .py_1()
            .child(
                h_flex()
                    .min_w_0()
                    .gap_1p5()
                    .child(
                        Icon::new(IconName::Terminal)
                            .size(IconSize::XSmall)
                            .color(Color::Muted),
                    )
                    .child(
                        Label::new(format!("log {} on {rig_name}", short_id(id)))
                            .size(LabelSize::Small),
                    ),
            )
            .child(match self.confirm_cancel {
                false => IconButton::new("cancel-job", IconName::Stop)
                    .icon_size(ui::IconSize::Small)
                    .tooltip(ui::Tooltip::text("Cancel this job"))
                    .on_click(cx.listener(|panel, _, _, cx| {
                        panel.confirm_cancel = true;
                        cx.notify();
                    }))
                    .into_any_element(),
                true => h_flex()
                    .gap_1()
                    .child(
                        Label::new("cancel?")
                            .size(LabelSize::XSmall)
                            .color(Color::Warning),
                    )
                    .child(
                        ui::Button::new("confirm-cancel", "Yes")
                            .label_size(LabelSize::XSmall)
                            .on_click(cx.listener(|panel, _, _, cx| panel.cancel_selected(cx))),
                    )
                    .child(
                        ui::Button::new("keep-job", "No")
                            .label_size(LabelSize::XSmall)
                            .on_click(cx.listener(|panel, _, _, cx| {
                                panel.confirm_cancel = false;
                                cx.notify();
                            })),
                    )
                    .into_any_element(),
            });
        Some(
            v_flex()
                .w_full()
                .border_t_1()
                .border_color(cx.theme().colors().border)
                .child(header)
                .child(
                    v_flex()
                        .px_2()
                        .pb_2()
                        .font_buffer(cx)
                        .children(tail.into_iter().map(|line| {
                            Label::new(line.to_string())
                                .size(LabelSize::XSmall)
                                .color(Color::Muted)
                        })),
                )
                .into_any_element(),
        )
    }

    fn render_mail(&self, cx: &mut Context<Self>) -> AnyElement {
        let rig_name = self
            .rigs
            .as_ref()
            .map(|rigs| rigs.self_rig.clone())
            .unwrap_or_default();
        let open = self.mail_open;
        let pending: usize = self.mail.inboxes.iter().map(|inbox| inbox.pending).sum();
        let mut section = v_flex()
            .w_full()
            .border_t_1()
            .border_color(cx.theme().colors().border)
            .child(
                h_flex()
                    .id("mail-header")
                    .w_full()
                    .px_2()
                    .py_1()
                    .gap_1()
                    .cursor_pointer()
                    .hover(|row| row.bg(cx.theme().colors().ghost_element_hover))
                    .on_click(cx.listener(|panel, _, _, cx| {
                        panel.mail_open = !panel.mail_open;
                        cx.notify();
                    }))
                    .child(
                        Icon::new(match open {
                            true => IconName::ChevronDown,
                            false => IconName::ChevronRight,
                        })
                        .size(IconSize::Small)
                        .color(Color::Muted),
                    )
                    .child(
                        Icon::new(IconName::Envelope)
                            .size(IconSize::Small)
                            .color(Color::Muted),
                    )
                    .child(Label::new("Mail").size(LabelSize::Small))
                    .child(
                        Label::new(format!("on {rig_name} · read-only"))
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    )
                    .child(div().flex_1())
                    .when(pending > 0, |row| {
                        row.child(
                            Label::new(format!("{pending} new"))
                                .size(LabelSize::XSmall)
                                .color(Color::Accent),
                        )
                    }),
            );
        if !open {
            return section.into_any_element();
        }
        let inboxes = self
            .mail
            .inboxes
            .iter()
            .filter(|inbox| inbox.pending > 0 || inbox.scheduled > 0);
        if inboxes.clone().count() == 0
            && self.mail.pending.is_empty()
            && self.mail.broadcasts.is_empty()
        {
            return section
                .child(
                    h_flex()
                        .pl_6()
                        .pr_2()
                        .py_1()
                        .gap_1p5()
                        .child(
                            Icon::new(IconName::Circle)
                                .size(IconSize::Small)
                                .color(Color::Placeholder),
                        )
                        .child(
                            Label::new("nothing pending")
                                .size(LabelSize::Small)
                                .color(Color::Placeholder),
                        ),
                )
                .into_any_element();
        }
        for inbox in inboxes {
            let name = match inbox.name.as_str() {
                agent_mail::ANY_NAME => "*",
                name => name,
            };
            let mut meta = vec![(
                format!("{} new", inbox.pending),
                if inbox.pending > 0 {
                    Color::Accent
                } else {
                    Color::Muted
                },
            )];
            if inbox.scheduled > 0 {
                meta.push((format!("{} scheduled", inbox.scheduled), Color::Muted));
            }
            let open_inbox = self.open_inbox.as_deref() == Some(inbox.name.as_str());
            let click_name = inbox.name.clone();
            let folder = Row {
                icon: if open_inbox {
                    IconName::ChevronDown
                } else {
                    IconName::ChevronRight
                },
                ..Row::new(
                    SharedString::from(format!("inbox-{}", inbox.name)),
                    IconName::Folder,
                    name,
                )
                .meta(meta)
            }
            .render(cx)
            .cursor_pointer()
            .on_click(cx.listener(move |panel, _, _, cx| {
                panel.open_inbox = match panel.open_inbox.as_deref() {
                    Some(open) if open == click_name => None,
                    _ => Some(click_name.clone()),
                };
                cx.notify();
            }));
            section = section.child(folder);
            if open_inbox {
                for envelope in &inbox.messages {
                    section = section.child(self.message_row(envelope, false, cx));
                }
            }
        }
        let messages = self
            .mail
            .pending
            .iter()
            .map(|envelope| (envelope, false))
            .chain(self.mail.broadcasts.iter().map(|envelope| (envelope, true)));
        for (envelope, broadcast) in messages {
            section = section.child(self.message_row(envelope, broadcast, cx));
        }
        section.into_any_element()
    }

    /// The Boss section (issue 091): is the fleet boss alive, what is it
    /// tracking, what did it do, and what queue it last judged. Its own
    /// watchdog's state file when this rig runs the lane; the designated
    /// rig's probe beat otherwise, so a remote boss is never mistaken for an
    /// empty one.
    fn render_boss(&self, cx: &mut Context<Self>) -> AnyElement {
        let home = boss_home(self.rigs.as_ref(), &self.fleet);
        let (state, state_color) = boss_headline(&home, self.boss.as_ref());
        let alerts = boss_alerts(&home, self.boss.as_ref(), &self.fleet);
        let open = self.boss_open;
        let mut section = v_flex()
            .w_full()
            .border_b_1()
            .border_color(cx.theme().colors().border)
            .child(
                h_flex()
                    .id("boss-header")
                    .w_full()
                    .px_2()
                    .py_1()
                    .gap_1()
                    .cursor_pointer()
                    .hover(|row| row.bg(cx.theme().colors().ghost_element_hover))
                    .on_click(cx.listener(|panel, _, _, cx| {
                        panel.boss_open = !panel.boss_open;
                        cx.notify();
                    }))
                    .child(
                        Icon::new(match open {
                            true => IconName::ChevronDown,
                            false => IconName::ChevronRight,
                        })
                        .size(IconSize::Small)
                        .color(Color::Muted),
                    )
                    .child(
                        Icon::new(IconName::Robot)
                            .size(IconSize::Small)
                            .color(Color::Muted),
                    )
                    .child(Label::new("Boss").size(LabelSize::Small))
                    .child(Label::new(state).size(LabelSize::XSmall).color(state_color))
                    .child(
                        Label::new(boss_where(
                            &home,
                            self.boss.as_ref(),
                            self.rigs.as_ref(),
                            &self.fleet,
                        ))
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    )
                    .child(div().flex_1())
                    // Folded, the worst alert still shows as an icon.
                    .when(!open, |row| {
                        row.when_some(alerts.first(), |row, alert| {
                            row.child(boss_alert_icon(alert.1))
                        })
                    }),
            );
        if !open {
            return section.into_any_element();
        }
        section = section.children(
            alerts
                .iter()
                .map(|(text, color)| boss_alert_row(text, *color)),
        );
        match &home {
            BossHome::Local => match self.boss.as_ref() {
                Some(boss) => {
                    section = section.child(facts_row_text(&boss_facts(boss), cx));
                    if let Some(snapshot) = &boss.snapshot {
                        section = section.child(open_work_row(snapshot, cx));
                    }
                    section = section.child(boss_group_header("tracking"));
                    if boss.incidents.is_empty() {
                        section =
                            section.child(boss_placeholder("nothing tracked as of the last tick"));
                    }
                    for incident in boss.incidents.iter().take(BOSS_INCIDENTS) {
                        section = section.child(incident_row(incident, cx));
                    }
                    let hidden = boss.incidents.len().saturating_sub(BOSS_INCIDENTS);
                    if hidden > 0 {
                        section =
                            section.child(boss_placeholder(&format!("+{hidden} more incident(s)")));
                    }
                    section = section.child(boss_group_header("recent actions"));
                    if boss.actions.is_empty() {
                        section = section.child(boss_placeholder(
                            "none recorded yet: wakes, escalations and moves list here",
                        ));
                    }
                    for action in boss.actions.iter().take(BOSS_ACTIONS) {
                        section = section.child(action_row(action, cx));
                    }
                }
                None => section = section.child(boss_placeholder("loading…")),
            },
            BossHome::Remote { rig, beat } => match beat {
                Some(beat) => {
                    section = section.child(facts_row_text(&beat_facts(beat), cx));
                    section = section.child(boss_placeholder(&format!(
                        "incidents and actions are kept on {rig}: open the panel there"
                    )));
                }
                None => {
                    section = section.child(boss_placeholder(&format!(
                        "no boss beat in {rig}'s probe (offline, or an older agent-mail)"
                    )))
                }
            },
        }
        section.into_any_element()
    }

    /// One mail message row: click to open/close the body (read-only).
    fn message_row(
        &self,
        envelope: &Envelope,
        broadcast: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let open_message = self.open_message.as_deref() == Some(envelope.id.as_str());
        let first = envelope.body.lines().next().unwrap_or("").to_string();
        let mut meta: Vec<(String, Color)> = Vec::new();
        if broadcast {
            meta.push(("broadcast".to_string(), Color::Accent));
        }
        meta.push((format!("{} → {}", envelope.from, envelope.to), Color::Muted));
        let click_id = envelope.id.clone();
        let mut row = Row::new(
            SharedString::from(format!("mail-{}", envelope.id)),
            if broadcast {
                IconName::Send
            } else {
                IconName::Envelope
            },
            first,
        )
        .icon_color(Color::Muted)
        .meta(meta)
        .timestamp(Some(envelope.sent_at.get(11..16).unwrap_or("").to_string()))
        .selected(open_message)
        .render(cx)
        .cursor_pointer()
        .on_click(cx.listener(move |panel, _, _, cx| {
            panel.open_message = match panel.open_message.as_deref() == Some(click_id.as_str()) {
                true => None,
                false => Some(click_id.clone()),
            };
            cx.notify();
        }));
        if open_message {
            row = row.child(
                div()
                    .mx_1p5()
                    .mb_1()
                    .px_2()
                    .py_1p5()
                    .rounded_sm()
                    .bg(cx.theme().colors().element_background)
                    .child(
                        Label::new(envelope.body.clone())
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    ),
            );
        }
        row.into_any_element()
    }
}

impl Focusable for RigPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for RigPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let refreshed = match self.fleet_at {
            Some(at) => format!("refreshed {} s ago", at.elapsed().as_secs()),
            None => "loading…".into(),
        };
        let header = h_flex()
            .justify_between()
            .px_2()
            .py_1()
            .border_b_1()
            .border_color(cx.theme().colors().border)
            .child(Label::new("Rigs").size(LabelSize::Small))
            .child(
                Label::new(refreshed)
                    .size(LabelSize::XSmall)
                    .color(Color::Muted),
            );
        let fleet = self.fleet.clone();
        let mut body = v_flex()
            .id("rig-panel-body")
            .size_full()
            .overflow_y_scroll();
        if let Some(error) = &self.error {
            body = body.child(
                div().px_2().py_1().child(
                    Label::new(error.clone())
                        .size(LabelSize::XSmall)
                        .color(Color::Error),
                ),
            );
        }
        body = body.child(self.render_boss(cx));
        for (name, outcome) in &fleet {
            body = body.child(self.render_rig(name, outcome, cx));
        }
        if let Some(log) = self.render_log(cx) {
            body = body.child(log);
        }
        body = body.child(self.render_mail(cx));
        v_flex()
            .key_context("RigPanel")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(cx.theme().colors().panel_background)
            .child(header)
            .child(body)
    }
}

impl Panel for RigPanel {
    fn persistent_name() -> &'static str {
        RIG_PANEL_KEY
    }

    fn panel_key() -> &'static str {
        RIG_PANEL_KEY
    }

    fn position(&self, _window: &Window, _cx: &App) -> DockPosition {
        DockPosition::Right
    }

    fn position_is_valid(&self, position: DockPosition) -> bool {
        matches!(position, DockPosition::Left | DockPosition::Right)
    }

    fn set_position(
        &mut self,
        _position: DockPosition,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
    }

    fn default_size(&self, _window: &Window, _cx: &App) -> gpui::Pixels {
        px(360.)
    }

    fn icon(&self, _window: &Window, _cx: &App) -> Option<IconName> {
        Some(IconName::Server)
    }

    fn icon_tooltip(&self, _window: &Window, _cx: &App) -> Option<&'static str> {
        Some("Rigs")
    }

    fn toggle_action(&self) -> Box<dyn Action> {
        Toggle.boxed_clone()
    }

    fn activation_priority(&self) -> u32 {
        11
    }

    /// Poll only while visible: every open view costs SSH to every rig.
    fn set_active(&mut self, active: bool, _window: &mut Window, cx: &mut Context<Self>) {
        match active {
            true => self.start_polling(cx),
            false => self.poll = None,
        }
    }
}

/// Status-bar summary: busy rigs, running jobs, escalations waiting.
pub struct RigBadge {
    text: Option<String>,
    _poll: Task<()>,
}

impl RigBadge {
    fn new(mailroom: Arc<Mailroom>, cx: &mut Context<Self>) -> Self {
        let poll = cx.spawn(async move |this, cx| {
            loop {
                let text = fetch_fleet(mailroom.clone(), cx)
                    .await
                    .ok()
                    .map(|fleet| badge_text(&fleet));
                if this
                    .update(cx, |badge, cx| {
                        badge.text = text;
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
                cx.background_executor().timer(BADGE_EVERY).await;
            }
        });
        Self {
            text: None,
            _poll: poll,
        }
    }
}

/// "2 busy · 1 job · 1 for you", or `None`-like empty when all is quiet.
pub fn badge_text(fleet: &Fleet) -> String {
    let busy = fleet
        .iter()
        .filter(|(_, outcome)| outcome.as_ref().is_ok_and(|probe| !probe.quiet))
        .count();
    let offline = fleet.iter().filter(|(_, outcome)| outcome.is_err()).count();
    let jobs: usize = fleet
        .iter()
        .filter_map(|(_, outcome)| outcome.as_ref().ok())
        .map(|probe| probe.running.len())
        .sum();
    let escalations: usize = fleet
        .iter()
        .filter_map(|(_, outcome)| outcome.as_ref().ok())
        .map(|probe| probe.owner_mail)
        .sum();
    let mut parts = vec![format!("{busy} busy")];
    if offline > 0 {
        parts.push(format!("{offline} offline"));
    }
    if jobs > 0 {
        parts.push(format!("{jobs} job{}", if jobs == 1 { "" } else { "s" }));
    }
    if escalations > 0 {
        parts.push(format!("{escalations} for you"));
    }
    parts.join(" · ")
}

impl Render for RigBadge {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let Some(text) = self.text.clone() else {
            return div().into_any_element();
        };
        ui::Button::new("rig-badge", text)
            .label_size(LabelSize::Small)
            .start_icon(ui::Icon::new(IconName::Server).size(ui::IconSize::XSmall))
            .tooltip(ui::Tooltip::text("Rigs: open the panel"))
            .on_click(|_, window, cx| window.dispatch_action(Toggle.boxed_clone(), cx))
            .into_any_element()
    }
}

impl StatusItemView for RigBadge {
    fn set_active_pane_item(
        &mut self,
        _active_pane_item: Option<&dyn workspace::ItemHandle>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
    }

    /// Only present where agent-mail is set up, which is the user-facing switch.
    fn hide_setting(&self, _cx: &App) -> Option<workspace::HideStatusItem> {
        None
    }
}

/// One list row in the thread-history grammar: a title line (status icon,
/// truncated title, hover-only action) over a muted, dot-separated metadata
/// line. Visual twin of `ui::ThreadItem` without the thread-specific slots.
struct Row {
    id: SharedString,
    icon: IconName,
    icon_color: Color,
    spinning: bool,
    title: String,
    title_color: Color,
    meta: Vec<(String, Color)>,
    timestamp: Option<String>,
    tooltip: Option<String>,
    selected: bool,
    hovered: bool,
    action: Option<AnyElement>,
}

impl Row {
    fn new(id: impl Into<SharedString>, icon: IconName, title: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            icon,
            icon_color: Color::Muted,
            spinning: false,
            title: title.into(),
            title_color: Color::Default,
            meta: Vec::new(),
            timestamp: None,
            tooltip: None,
            selected: false,
            hovered: false,
            action: None,
        }
    }

    fn icon_color(mut self, color: Color) -> Self {
        self.icon_color = color;
        self
    }

    fn spinning(mut self, spinning: bool) -> Self {
        self.spinning = spinning;
        self
    }

    fn title_color(mut self, color: Color) -> Self {
        self.title_color = color;
        self
    }

    fn meta(mut self, meta: Vec<(String, Color)>) -> Self {
        self.meta = meta;
        self
    }

    fn timestamp(mut self, timestamp: Option<String>) -> Self {
        self.timestamp = timestamp;
        self
    }

    fn tooltip(mut self, tooltip: Option<String>) -> Self {
        self.tooltip = tooltip;
        self
    }

    fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    fn hovered(mut self, hovered: bool) -> Self {
        self.hovered = hovered;
        self
    }

    fn action(mut self, action: AnyElement) -> Self {
        self.action = Some(action);
        self
    }

    fn render(self, cx: &App) -> Stateful<Div> {
        let colors = cx.theme().colors();
        // Issue 140: the running-job spinner used `with_rotate_animation`,
        // which redirties the whole window every animation frame — with a
        // job ~always running somewhere on the fleet, the panel (and its
        // expensive mail list) redrew at vsync rate forever, ~1 core. The
        // static LoadCircle + the RUNNING meta already carry the state.
        let icon = Icon::new(if self.spinning {
            IconName::LoadCircle
        } else {
            self.icon
        })
        .size(IconSize::Small)
        .color(self.icon_color)
        .into_any_element();
        let meta_elements = meta_elements(self.meta, self.timestamp, cx);
        let title_line = h_flex()
            .min_w_0()
            .w_full()
            .h_6()
            .gap_1p5()
            .justify_between()
            .child(
                h_flex()
                    .min_w_0()
                    .flex_1()
                    .gap_1p5()
                    .child(icon)
                    .child(Label::new(self.title).color(self.title_color).truncate()),
            )
            .when(self.hovered, |line| {
                line.when_some(self.action, |line, action| {
                    line.child(
                        h_flex()
                            .pr_1()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .child(action),
                    )
                })
            });
        // `pl_6` matches every other child line (facts, warnings): items sit
        // under the section title, not flush with its chevron.
        v_flex()
            .id(self.id)
            .w_full()
            .pl_6()
            .pr_1p5()
            .py_1()
            .overflow_hidden()
            .when(self.selected, |row| row.bg(colors.ghost_element_selected))
            .hover(|row| row.bg(colors.ghost_element_hover))
            .child(title_line)
            .when(!meta_elements.is_empty(), |row| {
                row.child(
                    h_flex()
                        .min_w_0()
                        .gap_1p5()
                        .child(div().size_4().flex_none())
                        .children(meta_elements),
                )
            })
            .when_some(self.tooltip, |row, tooltip| {
                row.tooltip(Tooltip::text(tooltip))
            })
    }
}

/// Muted, dot-separated metadata labels as they appear under a thread-list
/// title, with an optional trailing timestamp.
fn meta_elements(
    pieces: Vec<(String, Color)>,
    timestamp: Option<String>,
    cx: &App,
) -> Vec<AnyElement> {
    let separator_color = Color::Custom(cx.theme().colors().text_muted.opacity(0.4));
    let mut elements: Vec<AnyElement> = Vec::new();
    for (index, (text, color)) in pieces.into_iter().enumerate() {
        if index > 0 {
            elements.push(
                Label::new("•")
                    .size(LabelSize::Small)
                    .color(separator_color)
                    .into_any_element(),
            );
        }
        elements.push(
            Label::new(text)
                .size(LabelSize::Small)
                .color(color)
                .truncate()
                .into_any_element(),
        );
    }
    if let Some(timestamp) = timestamp {
        if !elements.is_empty() {
            elements.push(
                Label::new("•")
                    .size(LabelSize::Small)
                    .color(separator_color)
                    .into_any_element(),
            );
        }
        elements.push(
            Label::new(timestamp)
                .size(LabelSize::Small)
                .color(Color::Muted)
                .into_any_element(),
        );
    }
    elements
}

/// A job's elapsed time in the largest units that keep it short: `45m`,
/// `1h20m`, `2h`, `1d3h`. Negative input (clock skew) reads as `0m`.
fn format_elapsed_minutes(minutes: i64) -> String {
    let minutes = minutes.max(0);
    let (days, hours, minutes) = (minutes / 1440, minutes / 60 % 24, minutes % 60);
    match (days, hours, minutes) {
        (0, 0, minutes) => format!("{minutes}m"),
        (0, hours, 0) => format!("{hours}h"),
        (0, hours, minutes) => format!("{hours}h{minutes}m"),
        (days, 0, _) => format!("{days}d"),
        (days, hours, _) => format!("{days}d{hours}h"),
    }
}

fn facts_row(probe: &RigProbe, cx: &App) -> AnyElement {
    let pieces = facts(probe)
        .into_iter()
        .map(|fact| (fact, Color::Muted))
        .collect();
    h_flex()
        .pl_6()
        .pr_2()
        .py_0p5()
        .min_w_0()
        .children(meta_elements(pieces, None, cx))
        .into_any_element()
}

fn facts(probe: &RigProbe) -> Vec<String> {
    let mut facts = vec![match probe.load1 {
        Some(load) => format!("load {load:.1}/{}", probe.cores),
        None => format!("{} cores", probe.cores),
    }];
    if let (Some(free), Some(total)) = (probe.mem_free_gb, probe.mem_total_gb) {
        facts.push(format!("mem {free:.0}/{total:.0} GB"));
    }
    if let Some(disk) = probe.disk_free_gb {
        facts.push(format!("disk {disk:.0} GB"));
    }
    if let Some(power) = &probe.power {
        facts.push(power.clone());
    }
    for gpu in &probe.gpus {
        facts.push(format!(
            "GPU {:.0}% {:.1}/{:.0} GB",
            gpu.util_pct, gpu.mem_used_gb, gpu.mem_total_gb
        ));
    }
    facts
}

fn short_id(id: &str) -> &str {
    id.get(id.len().saturating_sub(8)..).unwrap_or(id)
}

fn short_path(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

/// Where the boss lane lives from this panel's point of view (issue 091).
#[derive(Debug, Clone, PartialEq)]
enum BossHome {
    /// This rig is the designated orchestrator, or none is designated: the
    /// local watchdog state file is the truth.
    Local,
    /// Another rig is designated. Its probe beat stands in for the state file
    /// only that rig can read; `None` when it is offline or runs an
    /// agent-mail too old to report one.
    Remote { rig: String, beat: Option<BossBeat> },
}

fn boss_home(rigs: Option<&Rigs>, fleet: &Fleet) -> BossHome {
    let Some(rigs) = rigs else {
        return BossHome::Local;
    };
    match rigs.orchestrator.as_deref() {
        Some(orchestrator) if orchestrator != rigs.self_rig => BossHome::Remote {
            rig: orchestrator.to_string(),
            beat: fleet
                .iter()
                .find(|(name, _)| name == orchestrator)
                .and_then(|(_, outcome)| outcome.as_ref().ok())
                .and_then(|probe| probe.boss.clone()),
        },
        _ => BossHome::Local,
    }
}

/// The header pill: `ALIVE · 3m ago`, `STALE · last tick 47m ago`, `NEVER RAN`,
/// `OFF`, or `UNVERIFIED` when the designated rig's beat never arrived.
fn boss_headline(home: &BossHome, status: Option<&BossStatus>) -> (String, Color) {
    let beat = match home {
        BossHome::Local => {
            return match status {
                Some(status) if !status.enabled => ("OFF".into(), Color::Muted),
                Some(status) => heartbeat_label(&status.heartbeat),
                None => ("loading…".into(), Color::Muted),
            };
        }
        BossHome::Remote { beat, .. } => beat.as_ref(),
    };
    match beat {
        Some(beat) if !beat.enabled => ("OFF".into(), Color::Muted),
        Some(beat) => heartbeat_label(&beat.heartbeat),
        None => ("UNVERIFIED".into(), Color::Error),
    }
}

fn heartbeat_label(heartbeat: &Heartbeat) -> (String, Color) {
    match *heartbeat {
        Heartbeat::Alive { age_min } => (
            format!("ALIVE · tick {} ago", format_elapsed_minutes(age_min)),
            Color::Success,
        ),
        Heartbeat::Stale { age_min } => (
            format!("STALE · last tick {} ago", format_elapsed_minutes(age_min)),
            Color::Error,
        ),
        Heartbeat::NeverRan => ("NEVER RAN".into(), Color::Error),
    }
}

/// `on amo · every 10 min · 512 ticks`, pluralized on both nouns; on a
/// failover it names the rig actually acting (`· bmo acting`, issue 151).
fn boss_where(
    home: &BossHome,
    status: Option<&BossStatus>,
    rigs: Option<&Rigs>,
    fleet: &Fleet,
) -> String {
    let cadence = |rig: &str, interval_minutes: u64, ticks: u64| {
        format!("lane on {rig} · every {interval_minutes} min · {ticks} ticks")
    };
    let mut where_is_it = match home {
        BossHome::Local => {
            let self_rig = rigs
                .map(|rigs| rigs.self_rig.as_str())
                .unwrap_or("this rig");
            match status {
                Some(status) => cadence(self_rig, status.interval_minutes, status.ticks),
                None => format!("lane on {self_rig}"),
            }
        }
        BossHome::Remote { rig, beat } => match beat {
            Some(beat) => cadence(rig, beat.interval_minutes, beat.ticks),
            None => format!("lane on {rig}"),
        },
    };
    // Who acts now: the designated lane and the acting boss diverge on a
    // failover, so the header names the stand-in. A split or an empty
    // election stays unnamed — the alerts below carry those.
    let (claims, _, _) = boss_runners(fleet);
    let home_rig = match home {
        BossHome::Local => rigs.map(|rigs| rigs.self_rig.as_str()),
        BossHome::Remote { rig, .. } => Some(rig.as_str()),
    };
    if let [acting] = claims.as_slice()
        && Some(acting.as_str()) != home_rig
    {
        where_is_it.push_str(&format!(" · {acting} acting"));
    }
    where_is_it
}

/// The boss lane's runners as their own last ticks report them (issue 151):
/// every enabled, alive beat names who that rig's election picked. One
/// self-claim is the fleet converged on one boss; several are several bosses
/// firing; none with runners alive is a promotion window or a fleet too old
/// to verify. Returns `(self-claims, runners not reporting a leader, runners)`.
fn boss_runners(fleet: &Fleet) -> (Vec<String>, Vec<String>, Vec<String>) {
    let mut claims = Vec::new();
    let mut unreported = Vec::new();
    let mut runners = Vec::new();
    for (name, outcome) in fleet {
        let Ok(probe) = outcome else {
            continue;
        };
        let Some(beat) = &probe.boss else {
            continue;
        };
        if !beat.enabled || !matches!(beat.heartbeat, Heartbeat::Alive { .. }) {
            continue;
        }
        runners.push(name.clone());
        match beat.leader.as_deref() {
            Some(leader) if leader == name => claims.push(name.clone()),
            Some(_) => {}
            None => unreported.push(name.clone()),
        }
    }
    claims.sort();
    unreported.sort();
    runners.sort();
    (claims, unreported, runners)
}

/// `", a and b"` → `"a and b"`, a single name bare.
fn join_names(mut names: Vec<String>) -> String {
    let last = names.pop().unwrap_or_default();
    match names.is_empty() {
        true => last,
        false => format!("{} and {last}", names.join(", ")),
    }
}

/// Full-width rows under the header: everything that makes the boss unverified
/// or misbehaving. Empty when exactly one lane ticks, it is fresh, and the
/// election (issue 151) agrees on one acting boss.
fn boss_alerts(
    home: &BossHome,
    status: Option<&BossStatus>,
    fleet: &Fleet,
) -> Vec<(String, Color)> {
    let mut alerts = Vec::new();
    let stopped = |rig: &str, heartbeat: &Heartbeat| match heartbeat {
        Heartbeat::Stale { .. } => Some((
            format!(
                "the watchdog on {rig} stopped ({heartbeat}) — re-fires, escalations and moves \
                 are not happening; check `launchctl list | grep dev.agent-mail.watch` there"
            ),
            Color::Error,
        )),
        Heartbeat::NeverRan => Some((
            format!(
                "the watchdog on {rig} has never ticked — is its launchd job loaded? \
                 (`agent-mail rig watch --install`)"
            ),
            Color::Error,
        )),
        Heartbeat::Alive { .. } => None,
    };
    match home {
        BossHome::Local => {
            if let Some(status) = status
                && status.enabled
                && let Some(alert) = stopped("this rig", &status.heartbeat)
            {
                alerts.push(alert);
            }
        }
        BossHome::Remote { rig, beat } => match beat {
            Some(beat) if beat.enabled => alerts.extend(stopped(rig, &beat.heartbeat)),
            Some(_) => {}
            None => alerts.push((
                format!(
                    "the boss lane on {rig} cannot be verified from here: no beat in its probe \
                     (offline, or an agent-mail too old to report one)"
                ),
                Color::Error,
            )),
        },
    }
    let (claims, unreported, runners) = boss_runners(fleet);
    let unreported_count = unreported.len();
    let runner_count = runners.len();
    if claims.len() > 1 {
        alerts.push((
            format!(
                "{} bosses are firing the fleet — {} all claim the boss lane (a split election: \
                 check the clocks and rigs.json on those rigs)",
                claims.len(),
                join_names(claims)
            ),
            Color::Error,
        ));
    } else if claims.len() == 1 && unreported_count > 0 {
        alerts.push((
            format!(
                "{} also run{} the boss lane without reporting who leads — an agent-mail too old \
                 to elect; update it there to verify a single boss",
                join_names(unreported),
                if unreported_count == 1 { "s" } else { "" },
            ),
            Color::Warning,
        ));
    } else if claims.is_empty() && unreported_count == runner_count && runner_count > 1 {
        // One legacy runner stays silent: a lone boss is the old good state.
        alerts.push((
            format!(
                "no beat reports who leads the boss lane — {} all run it and their agent-mail is \
                 too old to verify a single boss",
                join_names(runners)
            ),
            Color::Warning,
        ));
    } else if claims.is_empty() && unreported_count != runner_count && runner_count > 0 {
        alerts.push((
            format!(
                "nobody is acting on the boss lane — {} run{} it but none claims leadership yet (a \
                 successor promotes within one tick of the old leader's beat going stale)",
                join_names(runners),
                if runner_count == 1 { "s" } else { "" },
            ),
            Color::Error,
        ));
    }
    alerts
}

/// `43 open items in 5 repos`, pluralized on both nouns.
fn queue_fact(open_work: &BTreeMap<String, usize>) -> String {
    let total: usize = open_work.values().sum();
    format!(
        "{total} open item{} in {} repo{}",
        if total == 1 { "" } else { "s" },
        open_work.len(),
        if open_work.len() == 1 { "" } else { "s" }
    )
}

/// The local lane's numbers: when it last ticked, and the queue it judged
/// there. `None` per fact when the state file has no answer.
fn boss_facts(status: &BossStatus) -> Vec<String> {
    let mut facts = Vec::new();
    if !status.last_tick.is_empty() {
        facts.push(format!("judged at {}", clock_of(&status.last_tick)));
    }
    match &status.snapshot {
        Some(snapshot) => {
            facts.push(queue_fact(&snapshot.open_work));
            facts.push(format!(
                "{} stale inbox{} · {} msg{}",
                snapshot.stale_mail_inboxes,
                if snapshot.stale_mail_inboxes == 1 {
                    ""
                } else {
                    "es"
                },
                snapshot.stale_mail_messages,
                if snapshot.stale_mail_messages == 1 {
                    ""
                } else {
                    "s"
                }
            ));
            facts.push(format!(
                "{} thread end{}",
                snapshot.thread_ends,
                if snapshot.thread_ends == 1 { "" } else { "s" }
            ));
        }
        None => facts.push("queue not judged yet".into()),
    }
    facts
}

/// A remote lane's numbers, from its probe beat.
fn beat_facts(beat: &BossBeat) -> Vec<String> {
    let mut facts = vec![beat.heartbeat.to_string()];
    match &beat.snapshot {
        Some(snapshot) => {
            facts.push(queue_fact(&snapshot.open_work));
            facts.push(format!(
                "{} stale inbox{}",
                snapshot.stale_mail_inboxes,
                if snapshot.stale_mail_inboxes == 1 {
                    ""
                } else {
                    "es"
                }
            ));
        }
        None => facts.push("queue not judged yet".into()),
    }
    facts
}

/// The queue as the boss last judged it: total in the title, the largest repos
/// inline, every repo in the tooltip.
fn open_work_row(snapshot: &WorkSnapshot, cx: &App) -> AnyElement {
    let mut repos: Vec<(&String, &usize)> = snapshot.open_work.iter().collect();
    repos.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
    let total = snapshot.open_work_total();
    let inline: Vec<(String, Color)> = repos
        .iter()
        .take(4)
        .map(|(repo, count)| (format!("{repo} {count}"), Color::Muted))
        .collect();
    let tooltip = repos
        .iter()
        .map(|(repo, count)| format!("{repo}: {count}"))
        .collect::<Vec<_>>()
        .join("\n");
    Row::new(
        SharedString::from("boss-open-work"),
        IconName::ListTodo,
        format!("{total} open item{}", if total == 1 { "" } else { "s" }),
    )
    .icon_color(Color::Muted)
    .meta(inline)
    .tooltip(Some(if tooltip.is_empty() {
        "no actionable item in any tracked repo".into()
    } else {
        tooltip
    }))
    .render(cx)
    .into_any_element()
}

/// `wake in 35m`, `escalate next tick`, `wait · evidence 4/6`, or
/// `wait · capped (escalated)`: what the boss will do about an incident, and
/// when. Previewed on the rig that ticks; it assumes the incident is still
/// there with an unchanged work set.
fn next_action_label(next: &NextAction) -> (String, Color) {
    match *next {
        NextAction::Wake { in_min } => (
            match in_min {
                0 => "wake next tick".into(),
                minutes => format!("wake in {}", format_elapsed_minutes(minutes)),
            },
            Color::Accent,
        ),
        NextAction::Escalate { in_min } => (
            match in_min {
                0 => "escalate next tick".into(),
                minutes => format!("escalate in {}", format_elapsed_minutes(minutes)),
            },
            Color::Warning,
        ),
        NextAction::Wait { reason } => (
            match reason {
                WaitReason::BuildingEvidence { ticks, needed } => {
                    format!("wait · evidence {ticks}/{needed}")
                }
                WaitReason::Capped => "wait · capped (escalated)".into(),
            },
            Color::Muted,
        ),
    }
}

fn kind_icon(kind: ActionKind) -> IconName {
    match kind {
        ActionKind::Sync => IconName::RotateCw,
        ActionKind::BranchCheck => IconName::GitBranch,
        ActionKind::Move => IconName::ArrowRightLeft,
        ActionKind::Digest => IconName::Sparkle,
        ActionKind::Wake => IconName::Bell,
        ActionKind::Escalate => IconName::UserArrowUp,
    }
}

fn incident_row(incident: &TrackedIncident, cx: &App) -> AnyElement {
    let (next, next_color) = next_action_label(&incident.next);
    let icon = match incident.next {
        NextAction::Wake { .. } => IconName::Bell,
        NextAction::Escalate { .. } => IconName::UserArrowUp,
        NextAction::Wait { .. } => IconName::Clock,
    };
    let mut meta = vec![(
        format!("since {}", clock_of(&incident.first_seen)),
        Color::Muted,
    )];
    if let Some(items) = incident.open_work_items {
        meta.push((
            format!("{items} item{}", if items == 1 { "" } else { "s" }),
            Color::Muted,
        ));
    }
    meta.push((
        format!("ticks {} · rounds {}", incident.ticks, incident.rounds),
        Color::Muted,
    ));
    meta.push((next, next_color));
    Row::new(
        SharedString::from(format!("boss-incident-{}", incident.fingerprint)),
        icon,
        agent_mail::watch::short_fingerprint(&incident.fingerprint),
    )
    .icon_color(next_color)
    .meta(meta)
    .tooltip(Some(incident.detail.clone()))
    .render(cx)
    .into_any_element()
}

fn action_row(action: &BossAction, cx: &App) -> AnyElement {
    let at = clock_of(&agent_mail::watch::local_clock(action.at_ms)).to_string();
    let color = match action.kind {
        ActionKind::Escalate => Color::Warning,
        ActionKind::Wake => Color::Accent,
        _ => Color::Muted,
    };
    let names = action.incident_names();
    let mut meta = vec![(at, Color::Muted)];
    for name in names.iter().take(3) {
        meta.push((name.clone(), Color::Muted));
    }
    if names.len() > 3 {
        meta.push((format!("+{} more", names.len() - 3), Color::Muted));
    }
    Row::new(
        SharedString::from(format!("boss-action-{}-{}", action.at_ms, action.target)),
        kind_icon(action.kind),
        action.title(),
    )
    .icon_color(color)
    .title_color(match action.kind {
        ActionKind::Escalate => Color::Warning,
        ActionKind::Wake => Color::Accent,
        _ => Color::Default,
    })
    .meta(meta)
    .render(cx)
    .into_any_element()
}

fn boss_placeholder(text: &str) -> AnyElement {
    h_flex()
        .pl_6()
        .pr_2()
        .py_1()
        .gap_1p5()
        .child(
            Icon::new(IconName::Circle)
                .size(IconSize::Small)
                .color(Color::Placeholder),
        )
        .child(
            Label::new(text.to_string())
                .size(LabelSize::Small)
                .color(Color::Placeholder),
        )
        .into_any_element()
}

fn boss_alert_row(text: &str, color: Color) -> AnyElement {
    h_flex()
        .pl_6()
        .pr_2()
        .py_0p5()
        .gap_1p5()
        .child(
            Icon::new(IconName::Warning)
                .size(IconSize::XSmall)
                .color(color),
        )
        .child(
            Label::new(text.to_string())
                .size(LabelSize::XSmall)
                .color(color),
        )
        .into_any_element()
}

/// A list caption inside the Boss section (`tracking`, `recent actions`).
fn boss_group_header(title: &str) -> AnyElement {
    h_flex()
        .pl_6()
        .pr_2()
        .pt_1()
        .pb_0p5()
        .child(
            Label::new(title.to_string())
                .size(LabelSize::XSmall)
                .color(Color::Muted),
        )
        .into_any_element()
}

fn boss_alert_icon(color: Color) -> AnyElement {
    Icon::new(IconName::Warning)
        .size(IconSize::XSmall)
        .color(color)
        .into_any_element()
}

fn facts_row_text(pieces: &[String], cx: &App) -> AnyElement {
    let pieces = pieces
        .iter()
        .map(|piece| (piece.clone(), Color::Muted))
        .collect();
    h_flex()
        .pl_6()
        .pr_2()
        .py_0p5()
        .min_w_0()
        .children(meta_elements(pieces, None, cx))
        .into_any_element()
}

/// `19:12` from an RFC 3339 timestamp, the way the Mail rows show `sent_at`.
fn clock_of(timestamp: &str) -> &str {
    timestamp.get(11..16).unwrap_or("?")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn probe(json: &str) -> RigProbe {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn badge_counts_busy_offline_jobs_and_escalations() {
        let fleet: Fleet = vec![
            (
                "bmo".into(),
                Ok(probe(
                    r#"{"rig":"bmo","os":"macos","at":"","cores":30,"quiet":false,
                        "running":[{"id":"a","text":"x"},{"id":"b","text":"y"}]}"#,
                )),
            ),
            (
                "amo".into(),
                Ok(probe(
                    r#"{"rig":"amo","os":"macos","at":"","cores":30,"quiet":true,"owner_mail":1}"#,
                )),
            ),
            ("4090".into(), Err("offline".into())),
        ];
        assert_eq!(
            badge_text(&fleet),
            "1 busy · 1 offline · 2 jobs · 1 for you"
        );
        let quiet: Fleet = vec![(
            "amo".into(),
            Ok(probe(
                r#"{"rig":"amo","os":"macos","at":"","cores":30,"quiet":true}"#,
            )),
        )];
        assert_eq!(badge_text(&quiet), "0 busy");
    }

    #[test]
    fn elapsed_minutes_read_as_hours_and_minutes() {
        assert_eq!(format_elapsed_minutes(-3), "0m");
        assert_eq!(format_elapsed_minutes(45), "45m");
        assert_eq!(format_elapsed_minutes(80), "1h20m");
        assert_eq!(format_elapsed_minutes(120), "2h");
        assert_eq!(format_elapsed_minutes(1440), "1d");
        assert_eq!(format_elapsed_minutes(1440 + 180 + 7), "1d3h");
    }

    #[test]
    fn ids_and_paths_are_shortened() {
        assert_eq!(short_id("01a19485-eeff-702f-8abd-fab50e6ffdbe"), "0e6ffdbe");
        assert_eq!(short_path("/Users/kat/git/riir-ai"), "riir-ai");
    }

    // ── Issue 091: the Boss section's model ──────────────────────────

    fn rigs(json: &str) -> Rigs {
        serde_json::from_str(json).unwrap()
    }

    const ORCHESTRATOR_HERE: &str =
        r#"{"self":"amo","orchestrator":"amo","rigs":{"amo":{"ssh":[]},"bmo":{"ssh":[]}}}"#;
    const ORCHESTRATOR_ELSEWHERE: &str =
        r#"{"self":"bmo","orchestrator":"amo","rigs":{"amo":{"ssh":[]},"bmo":{"ssh":[]}}}"#;

    /// A probe carrying a boss beat.
    fn beat_probe(rig: &str, boss: Option<&BossBeat>) -> (String, Result<RigProbe, String>) {
        let mut probe = probe(&format!(
            r#"{{"rig":"{rig}","os":"macos","at":"","cores":8,"quiet":true}}"#
        ));
        probe.boss = boss.cloned();
        (rig.to_string(), Ok(probe))
    }

    fn beat(enabled: bool, heartbeat: Heartbeat) -> BossBeat {
        BossBeat {
            enabled,
            interval_minutes: 10,
            heartbeat,
            ticks: 512,
            snapshot: None,
            leader: None,
        }
    }

    /// A beat reporting who its rig's last election picked (issue 151).
    fn leading_beat(leader: &str, heartbeat: Heartbeat) -> BossBeat {
        BossBeat {
            leader: Some(leader.into()),
            ..beat(true, heartbeat)
        }
    }

    fn status(heartbeat: Heartbeat) -> BossStatus {
        BossStatus {
            enabled: true,
            interval_minutes: 10,
            heartbeat,
            last_tick: "2026-12-03T19:12:00.123456+07:00".into(),
            ticks: 512,
            incidents: Vec::new(),
            actions: Vec::new(),
            snapshot: None,
            leader: None,
        }
    }

    #[test]
    fn boss_home_follows_the_designated_orchestrator() {
        let fleet: Fleet = vec![beat_probe(
            "amo",
            Some(&beat(true, Heartbeat::Alive { age_min: 3 })),
        )];
        assert_eq!(
            boss_home(Some(&rigs(ORCHESTRATOR_HERE)), &fleet),
            BossHome::Local,
            "the orchestrator's own panel reads its state file"
        );
        assert_eq!(boss_home(None, &fleet), BossHome::Local);
        assert_eq!(
            boss_home(
                Some(&rigs(
                    r#"{"self":"amo","rigs":{"amo":{"ssh":[]},"bmo":{"ssh":[]}}}"#
                )),
                &fleet
            ),
            BossHome::Local,
            "no designated orchestrator: this rig is all the panel can vouch for"
        );
        assert_eq!(
            boss_home(Some(&rigs(ORCHESTRATOR_ELSEWHERE)), &fleet),
            BossHome::Remote {
                rig: "amo".into(),
                beat: Some(beat(true, Heartbeat::Alive { age_min: 3 })),
            },
            "a peer renders the designated rig's probe beat"
        );
        assert_eq!(
            boss_home(Some(&rigs(ORCHESTRATOR_ELSEWHERE)), &Vec::new()),
            BossHome::Remote {
                rig: "amo".into(),
                beat: None,
            },
            "designated but offline: no beat, which is not the same as off"
        );
    }

    #[test]
    fn boss_headline_names_the_state_and_colors_it_by_urgency() {
        assert_eq!(
            boss_headline(&BossHome::Local, None),
            ("loading…".to_string(), Color::Muted)
        );
        let alive = heartbeat_label(&Heartbeat::Alive { age_min: 3 });
        assert_eq!(alive, ("ALIVE · tick 3m ago".to_string(), Color::Success));
        assert_eq!(
            heartbeat_label(&Heartbeat::Alive { age_min: 95 }),
            ("ALIVE · tick 1h35m ago".to_string(), Color::Success)
        );
        assert_eq!(
            heartbeat_label(&Heartbeat::Stale { age_min: 47 }),
            ("STALE · last tick 47m ago".to_string(), Color::Error)
        );
        assert_eq!(
            heartbeat_label(&Heartbeat::NeverRan),
            ("NEVER RAN".to_string(), Color::Error)
        );

        let mut off = status(Heartbeat::NeverRan);
        off.enabled = false;
        assert_eq!(
            boss_headline(&BossHome::Local, Some(&off)),
            ("OFF".to_string(), Color::Muted),
            "a switched-off lane is not a dead one"
        );
        assert_eq!(
            boss_headline(
                &BossHome::Remote {
                    rig: "amo".into(),
                    beat: Some(beat(false, Heartbeat::NeverRan)),
                },
                None,
            ),
            ("OFF".to_string(), Color::Muted)
        );
        assert_eq!(
            boss_headline(
                &BossHome::Remote {
                    rig: "amo".into(),
                    beat: None,
                },
                Some(&status(Heartbeat::Alive { age_min: 1 })),
            ),
            ("UNVERIFIED".to_string(), Color::Error),
            "a remote boss with no beat is unverified, never borrowed from the local state"
        );
    }

    #[test]
    fn boss_where_names_the_lane_s_rig_and_cadence() {
        let here = rigs(ORCHESTRATOR_HERE);
        let status = status(Heartbeat::Alive { age_min: 3 });
        let solo: Fleet = vec![beat_probe(
            "amo",
            Some(&leading_beat("amo", Heartbeat::Alive { age_min: 3 })),
        )];
        assert_eq!(
            boss_where(&BossHome::Local, Some(&status), Some(&here), &solo),
            "lane on amo · every 10 min · 512 ticks"
        );
        assert_eq!(
            boss_where(&BossHome::Local, None, Some(&here), &solo),
            "lane on amo",
            "no state yet: whose lane it is is still known"
        );
        assert_eq!(
            boss_where(
                &BossHome::Remote {
                    rig: "amo".into(),
                    beat: Some(beat(true, Heartbeat::NeverRan)),
                },
                None,
                None,
                &Vec::new(),
            ),
            "lane on amo · every 10 min · 512 ticks"
        );
        assert_eq!(
            boss_where(
                &BossHome::Remote {
                    rig: "amo".into(),
                    beat: None,
                },
                None,
                None,
                &Vec::new(),
            ),
            "lane on amo"
        );
    }

    #[test]
    fn boss_where_names_the_acting_rig_on_a_failover() {
        let here = rigs(ORCHESTRATOR_HERE);
        let stale_status = status(Heartbeat::Stale { age_min: 47 });
        let fleet: Fleet = vec![
            beat_probe("amo", Some(&beat(true, Heartbeat::Stale { age_min: 47 }))),
            beat_probe(
                "bmo",
                Some(&leading_beat("bmo", Heartbeat::Alive { age_min: 2 })),
            ),
        ];
        assert_eq!(
            boss_where(
                &BossHome::Local,
                Some(&stale_status),
                Some(&here),
                &fleet
            ),
            "lane on amo · every 10 min · 512 ticks · bmo acting",
            "the designated lane is dead but the header says who took over"
        );
        let converged: Fleet = vec![
            beat_probe(
                "amo",
                Some(&leading_beat("amo", Heartbeat::Alive { age_min: 3 })),
            ),
            beat_probe(
                "bmo",
                Some(&leading_beat("amo", Heartbeat::Alive { age_min: 8 })),
            ),
        ];
        assert_eq!(
            boss_where(
                &BossHome::Local,
                Some(&status(Heartbeat::Alive { age_min: 3 })),
                Some(&here),
                &converged,
            ),
            "lane on amo · every 10 min · 512 ticks",
            "the acting rig is the designated one: no suffix"
        );
    }

    #[test]
    fn the_boss_lane_is_verified_by_one_self_claim_and_loud_otherwise() {
        let converged: Fleet = vec![
            beat_probe(
                "amo",
                Some(&leading_beat("amo", Heartbeat::Alive { age_min: 3 })),
            ),
            beat_probe(
                "bmo",
                Some(&leading_beat("amo", Heartbeat::Alive { age_min: 8 })),
            ),
            beat_probe(
                "m3",
                Some(&leading_beat("amo", Heartbeat::Alive { age_min: 1 })),
            ),
        ];
        assert!(
            boss_alerts(
                &BossHome::Local,
                Some(&status(Heartbeat::Alive { age_min: 3 })),
                &converged,
            )
            .is_empty(),
            "one self-claim among fresh beats: the fleet has exactly one boss"
        );

        let split: Fleet = vec![
            beat_probe(
                "amo",
                Some(&leading_beat("amo", Heartbeat::Alive { age_min: 3 })),
            ),
            beat_probe(
                "bmo",
                Some(&leading_beat("bmo", Heartbeat::Alive { age_min: 8 })),
            ),
        ];
        let alerts = boss_alerts(
            &BossHome::Local,
            Some(&status(Heartbeat::Alive { age_min: 3 })),
            &split,
        );
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].1, Color::Error);
        assert!(
            alerts[0].0.contains("2 bosses are firing the fleet"),
            "{}",
            alerts[0].0
        );
        assert!(alerts[0].0.contains("amo and bmo"), "{}", alerts[0].0);

        // The migration window: the designated boss elected, a peer still
        // runs an agent-mail too old to report a leader — loud until that
        // peer updates, then silent.
        let legacy: Fleet = vec![
            beat_probe(
                "amo",
                Some(&leading_beat("amo", Heartbeat::Alive { age_min: 3 })),
            ),
            beat_probe("bmo", Some(&beat(true, Heartbeat::Alive { age_min: 8 }))),
        ];
        let alerts = boss_alerts(
            &BossHome::Local,
            Some(&status(Heartbeat::Alive { age_min: 3 })),
            &legacy,
        );
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].1, Color::Warning);
        assert!(
            alerts[0].0.contains("bmo also runs the boss lane"),
            "{}",
            alerts[0].0
        );

        let nobody: Fleet = vec![
            beat_probe("amo", Some(&beat(true, Heartbeat::Stale { age_min: 47 }))),
            beat_probe(
                "bmo",
                Some(&leading_beat("amo", Heartbeat::Alive { age_min: 2 })),
            ),
        ];
        let alerts = boss_alerts(
            &BossHome::Local,
            Some(&status(Heartbeat::Stale { age_min: 47 })),
            &nobody,
        );
        assert_eq!(
            alerts.len(),
            2,
            "the dead lane and the empty claim both speak"
        );
        assert_eq!(alerts[1].1, Color::Error);
        assert!(
            alerts[1].0.contains("nobody is acting on the boss lane"),
            "{}",
            alerts[1].0
        );

        let quiet: Fleet = vec![
            beat_probe(
                "amo",
                Some(&leading_beat("amo", Heartbeat::Alive { age_min: 1 })),
            ),
            beat_probe("bmo", Some(&beat(true, Heartbeat::Stale { age_min: 90 }))),
            beat_probe("m3", Some(&beat(false, Heartbeat::Alive { age_min: 1 }))),
            beat_probe("4090", None),
            ("dark".to_string(), Err("offline".into())),
        ];
        assert!(
            boss_alerts(
                &BossHome::Local,
                Some(&status(Heartbeat::Alive { age_min: 1 })),
                &quiet,
            )
            .is_empty(),
            "stale, switched-off, unreported and offline rigs are not running the lane"
        );

        // A fleet of legacy runners cannot be verified: loud until they update.
        let all_legacy: Fleet = vec![
            beat_probe("amo", Some(&beat(true, Heartbeat::Alive { age_min: 3 }))),
            beat_probe("bmo", Some(&beat(true, Heartbeat::Alive { age_min: 8 }))),
        ];
        let alerts = boss_alerts(
            &BossHome::Local,
            Some(&status(Heartbeat::Alive { age_min: 3 })),
            &all_legacy,
        );
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].1, Color::Warning);
        assert!(
            alerts[0].0.contains("too old to verify a single boss"),
            "{}",
            alerts[0].0
        );

        // A lone legacy runner is the old good state: silent.
        let lone: Fleet = vec![beat_probe(
            "amo",
            Some(&beat(true, Heartbeat::Alive { age_min: 3 })),
        )];
        assert!(
            boss_alerts(
                &BossHome::Local,
                Some(&status(Heartbeat::Alive { age_min: 3 })),
                &lone,
            )
            .is_empty(),
            "one boss that predates the election is still one boss"
        );
    }

    #[test]
    fn boss_alerts_are_loud_for_a_stopped_or_unverified_boss_and_silent_when_verified() {
        let fleet: Fleet = vec![beat_probe(
            "amo",
            Some(&beat(true, Heartbeat::Alive { age_min: 3 })),
        )];
        assert!(
            boss_alerts(
                &BossHome::Local,
                Some(&status(Heartbeat::Alive { age_min: 3 })),
                &fleet,
            )
            .is_empty(),
            "one fresh lane: nothing to shout about"
        );
        let stale = boss_alerts(
            &BossHome::Local,
            Some(&status(Heartbeat::Stale { age_min: 47 })),
            &fleet,
        );
        assert_eq!(stale.len(), 1);
        assert_eq!(stale[0].1, Color::Error);
        assert!(
            stale[0].0.contains("watchdog on this rig stopped"),
            "{}",
            stale[0].0
        );
        assert!(stale[0].0.contains("47 min ago"), "{}", stale[0].0);
        let never = boss_alerts(
            &BossHome::Local,
            Some(&status(Heartbeat::NeverRan)),
            &fleet,
        );
        assert_eq!(never.len(), 1);
        assert!(never[0].0.contains("never ticked"), "{}", never[0].0);

        let mut off = status(Heartbeat::NeverRan);
        off.enabled = false;
        assert!(
            boss_alerts(&BossHome::Local, Some(&off), &fleet).is_empty(),
            "a switched-off lane that never ran is the owner's choice, not a death"
        );

        let unverified = boss_alerts(
            &BossHome::Remote {
                rig: "amo".into(),
                beat: None,
            },
            None,
            &Vec::new(),
        );
        assert_eq!(unverified.len(), 1);
        assert!(
            unverified[0].0.contains("cannot be verified from here"),
            "{}",
            unverified[0].0
        );
        let remote_dead = boss_alerts(
            &BossHome::Remote {
                rig: "amo".into(),
                beat: Some(beat(true, Heartbeat::Stale { age_min: 61 })),
            },
            None,
            &Vec::new(),
        );
        assert_eq!(remote_dead.len(), 1);
        assert!(
            remote_dead[0].0.contains("watchdog on amo stopped"),
            "{}",
            remote_dead[0].0
        );

        // Two fresh beats, one self-claim and one follower: verified, silent.
        let two: Fleet = vec![
            beat_probe(
                "amo",
                Some(&leading_beat("amo", Heartbeat::Alive { age_min: 3 })),
            ),
            beat_probe(
                "bmo",
                Some(&leading_beat("amo", Heartbeat::Alive { age_min: 8 })),
            ),
        ];
        assert!(
            boss_alerts(
                &BossHome::Local,
                Some(&status(Heartbeat::Alive { age_min: 3 })),
                &two,
            )
            .is_empty(),
            "the election converged: one boss, nothing to shout about"
        );
    }

    #[test]
    fn boss_facts_state_the_queue_the_boss_judged() {
        let mut status = status(Heartbeat::Alive { age_min: 3 });
        assert_eq!(
            boss_facts(&status),
            vec![
                "judged at 19:12".to_string(),
                "queue not judged yet".to_string()
            ]
        );
        status.snapshot = Some(WorkSnapshot {
            open_work: BTreeMap::from([
                ("riir-train".to_string(), 177),
                ("riir-infer".to_string(), 21),
                ("riir-refine".to_string(), 19),
                ("riir-auth".to_string(), 1),
            ]),
            stale_mail_inboxes: 2,
            stale_mail_messages: 9,
            thread_ends: 1,
            continuation_census: None,
            continuation_lanes: None,
        });
        assert_eq!(
            boss_facts(&status),
            vec![
                "judged at 19:12".to_string(),
                "218 open items in 4 repos".to_string(),
                "2 stale inboxes · 9 msgs".to_string(),
                "1 thread end".to_string(),
            ]
        );
        let single = queue_fact(&BTreeMap::from([("katgpt-rs".to_string(), 1)]));
        assert_eq!(single, "1 open item in 1 repo");
        assert_eq!(queue_fact(&BTreeMap::new()), "0 open items in 0 repos");

        let mut remote = beat(true, Heartbeat::Stale { age_min: 47 });
        assert_eq!(
            beat_facts(&remote),
            vec![
                "STALE: last tick 47 min ago".to_string(),
                "queue not judged yet".to_string(),
            ]
        );
        remote.snapshot = Some(WorkSnapshot {
            open_work: BTreeMap::from([("riir-ai".to_string(), 12)]),
            stale_mail_inboxes: 1,
            stale_mail_messages: 3,
            thread_ends: 0,
            continuation_census: None,
            continuation_lanes: None,
        });
        assert_eq!(
            beat_facts(&remote),
            vec![
                "STALE: last tick 47 min ago".to_string(),
                "12 open items in 1 repo".to_string(),
                "1 stale inbox".to_string(),
            ]
        );
        assert_eq!(clock_of("2026-12-03T19:12:00.123456+07:00"), "19:12");
        assert_eq!(clock_of(""), "?");
    }

    #[test]
    fn next_action_labels_say_wait_wake_or_escalate_and_when() {
        assert_eq!(
            next_action_label(&NextAction::Wake { in_min: 0 }),
            ("wake next tick".to_string(), Color::Accent)
        );
        assert_eq!(
            next_action_label(&NextAction::Wake { in_min: 35 }),
            ("wake in 35m".to_string(), Color::Accent)
        );
        assert_eq!(
            next_action_label(&NextAction::Escalate { in_min: 0 }),
            ("escalate next tick".to_string(), Color::Warning)
        );
        assert_eq!(
            next_action_label(&NextAction::Escalate { in_min: 60 }),
            ("escalate in 1h".to_string(), Color::Warning)
        );
        assert_eq!(
            next_action_label(&NextAction::Wait {
                reason: WaitReason::BuildingEvidence {
                    ticks: 4,
                    needed: 6,
                },
            }),
            ("wait · evidence 4/6".to_string(), Color::Muted)
        );
        assert_eq!(
            next_action_label(&NextAction::Wait {
                reason: WaitReason::Capped,
            }),
            ("wait · capped (escalated)".to_string(), Color::Muted)
        );
        assert_eq!(kind_icon(ActionKind::Wake), IconName::Bell);
        assert_eq!(kind_icon(ActionKind::Escalate), IconName::UserArrowUp);
        assert_eq!(kind_icon(ActionKind::Move), IconName::ArrowRightLeft);
        assert_eq!(kind_icon(ActionKind::Sync), IconName::RotateCw);
        assert_eq!(kind_icon(ActionKind::BranchCheck), IconName::GitBranch);
        assert_eq!(kind_icon(ActionKind::Digest), IconName::Sparkle);
    }

    #[test]
    fn action_rows_carry_the_incidents_they_answered() {
        let action = BossAction {
            at_ms: 1_800_000_000_000,
            kind: ActionKind::Wake,
            target: "bmo".into(),
            incidents: vec![
                "boss:queue:riir-ai".into(),
                "boss:unread-mail".into(),
                "idle-rig:4090:01a23bce-3824-76d2-a5f7-98d961202c53".into(),
                "drift".into(),
            ],
        };
        assert_eq!(action.title(), "woke bmo");
        assert_eq!(
            action.incident_names(),
            vec![
                "boss:queue:riir-ai".to_string(),
                "boss:unread-mail".to_string(),
                "idle-rig:4090:61202c53".to_string(),
                "drift".to_string(),
            ]
        );
        assert!(!agent_mail::watch::local_clock(action.at_ms).is_empty());
    }
}
