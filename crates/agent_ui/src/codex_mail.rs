//! Issue 132: agent-mail for Zed-hosted Codex threads. Native threads get
//! their mail from the native agent's poller and Claude Code sessions from
//! their own hooks; codex-acp has neither, so the thread view delivers it.
//!
//! The Codex process learns its address without Zed: Codex exports
//! `CODEX_THREAD_ID` to every command it runs, codex-acp uses that thread id
//! as the ACP session id, and `agent-mail whoami` (the `rig run --notify`
//! default) derives `codex-<id tail>` from it. Zed binds the same name to the
//! session in the shared session records, which is what makes the EndTurn job
//! wait (`session_record::awaited_jobs`) and the CLI's delivery-only check see
//! it.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use acp_thread::{AcpThread, ThreadStatus};
use agent_mail::{Envelope, MailMode, Mailroom, session_record};
use gpui::{App, AppContext as _, Context, Entity, Global, Task, Window};
use util::ResultExt as _;

use crate::conversation_view::ThreadView;

const MAIL_POLL_INTERVAL: Duration = Duration::from_secs(1);
/// Liveness refresh cadence in poll ticks, inside `agent_mail::LIVE_REFRESH`.
const LIVE_REFRESH_TICKS: u32 = 5;

/// The inbox a root Codex thread answers as; `None` for every other thread.
pub(crate) fn thread_inbox(thread: &AcpThread) -> Option<String> {
    if thread.parent_session_id().is_some()
        || thread.connection().agent_id().0.as_ref() != agent_servers::CODEX_ID
    {
        return None;
    }
    session_record::codex_thread_inbox(&thread.session_id().0)
}

/// Lets tests point the Codex mail watch and the job-wait gate at a
/// temporary mailroom; production reads `~/.agent-mail`, and tests without
/// one never touch it.
pub(crate) struct MailroomOverride(pub Arc<Mailroom>);

impl Global for MailroomOverride {}

pub(crate) fn mailroom(cx: &App) -> Option<Arc<Mailroom>> {
    if let Some(mailroom) = cx.try_global::<MailroomOverride>() {
        return Some(mailroom.0.clone());
    }
    if cfg!(any(test, feature = "test-support")) {
        return None;
    }
    Mailroom::from_env().log_err().map(Arc::new)
}

/// Binds `thread`'s Codex inbox to its session and starts delivering the mail
/// that lands there. The task lives in the thread view, so closing the view
/// stops delivery and the mail waits in the inbox for the next view.
pub(crate) fn start_mail_watch(
    thread: &Entity<AcpThread>,
    window: &mut Window,
    cx: &mut Context<ThreadView>,
) -> Option<Task<()>> {
    let inbox = thread_inbox(thread.read(cx))?;
    let mailroom = mailroom(cx)?;
    let session_id = thread.read(cx).session_id().to_string();
    let cwd = thread
        .read(cx)
        .work_dirs()
        .and_then(|dirs| dirs.paths().first().cloned())
        .map(|dir| dir.to_string_lossy().into_owned())
        .unwrap_or_default();
    bind(&mailroom, &session_id, &inbox, &cwd, cx);
    let mut watch = MailWatch {
        mailroom,
        inbox,
        session_id,
        cwd,
        delivered_jobs: HashSet::default(),
        idle_since: Instant::now(),
        was_idle: true,
    };
    Some(cx.spawn_in(window, async move |this, cx| {
        let mut ticks: u32 = 0;
        loop {
            cx.background_executor().timer(MAIL_POLL_INTERVAL).await;
            ticks = ticks.wrapping_add(1);
            if ticks % LIVE_REFRESH_TICKS == 1 {
                let Ok(status) = this.update(cx, |view, cx| live_status(view, cx)) else {
                    return;
                };
                let mailroom = watch.mailroom.clone();
                let inbox = watch.inbox.clone();
                cx.background_spawn(async move {
                    match status {
                        Some(status) => mailroom.write_live_entry(
                            &inbox,
                            status,
                            "thread",
                            agent_mail::census::Provider::Codex,
                        ),
                        None => mailroom.remove_live_entry(&inbox),
                    }
                })
                .detach();
            }
            let Ok(ready) = this.update(cx, |view, cx| watch.ready_to_deliver(view, cx)) else {
                return;
            };
            if !ready {
                continue;
            }
            let has_waking_mail = cx
                .background_executor()
                .spawn({
                    let mailroom = watch.mailroom.clone();
                    let names = vec![watch.inbox.clone()];
                    async move {
                        mailroom
                            .peek(&names)
                            .iter()
                            .any(|envelope| envelope.mode != MailMode::Fyi)
                    }
                })
                .await;
            if !has_waking_mail {
                continue;
            }
            if this
                .update_in(cx, |view, window, cx| watch.deliver(view, window, cx))
                .is_err()
            {
                return;
            }
        }
    }))
}

/// Issue 143: the liveness status that makes this Codex thread a `*@rig`
/// candidate in the Codex lane, or `None` while it cannot take untargeted
/// mail (auto prompt off: delivery would wait for a human).
fn live_status(view: &ThreadView, cx: &App) -> Option<&'static str> {
    if !view.fork.auto_prompt_enabled {
        return None;
    }
    Some(match view.thread.read(cx).status() {
        ThreadStatus::Idle => "idle",
        _ => "generating",
    })
}

fn bind(mailroom: &Arc<Mailroom>, session_id: &str, inbox: &str, cwd: &str, cx: &App) {
    let mailroom = mailroom.clone();
    let session_id = session_id.to_string();
    let inbox = inbox.to_string();
    let cwd = cwd.to_string();
    cx.background_spawn(async move {
        session_record::bind_hosted_session(
            &mailroom,
            &session_id,
            &inbox,
            &cwd,
            session_record::SessionEvent::Start,
        )
        .log_err();
    })
    .detach();
}

struct MailWatch {
    mailroom: Arc<Mailroom>,
    inbox: String,
    session_id: String,
    cwd: String,
    /// Terminal job notices already delivered from this inbox, by job id: a
    /// re-sent end notice must not resume the thread a second time.
    delivered_jobs: HashSet<String>,
    /// When the thread last went idle: a user stop recorded since then means
    /// the user ended this work, so job mail waits instead of resuming it.
    idle_since: Instant,
    was_idle: bool,
}

impl MailWatch {
    /// Whether mail may start a turn now. A streaming thread defers it (the
    /// mail stays unclaimed until the turn ends), and so does a thread whose
    /// auto-prompt is off or whose work the user stopped since it went idle.
    fn ready_to_deliver(&mut self, view: &mut ThreadView, cx: &mut Context<ThreadView>) -> bool {
        let idle = view.thread.read(cx).status() == ThreadStatus::Idle;
        if idle && !self.was_idle {
            self.idle_since = Instant::now();
        }
        self.was_idle = idle;
        if !idle {
            // A turn of any origin answers the wait the job-wait gate showed;
            // the next EndTurn re-reads what is still pending.
            if view.thread.read(cx).is_waiting_for_mail() {
                view.thread
                    .update(cx, |thread, cx| thread.set_waiting_for_mail(false, cx));
            }
            return false;
        }
        let session_id = view.thread.read(cx).session_id().clone();
        view.fork.auto_prompt_enabled
            && !crate::auto_prompt::chain_stopped_since(&session_id, self.idle_since, cx)
    }

    /// Claims the inbox and starts one turn with it. The idle re-check and
    /// the claim run in this one update, so no turn can start between them.
    fn deliver(
        &mut self,
        view: &mut ThreadView,
        window: &mut Window,
        cx: &mut Context<ThreadView>,
    ) {
        if !self.ready_to_deliver(view, cx) {
            return;
        }
        let claimed = match self.mailroom.claim(std::slice::from_ref(&self.inbox)) {
            Ok(claimed) => claimed,
            Err(error) => {
                log::error!(
                    "agent-mail: [codex] claiming {} failed: {error:#}",
                    self.inbox
                );
                return;
            }
        };
        let mail = dedupe_job_notices(claimed, &self.inbox, &mut self.delivered_jobs);
        if !mail.iter().any(|envelope| envelope.mode != MailMode::Fyi) {
            return;
        }
        log::info!(
            "agent-mail: [codex] {} envelope(s) from {} start a turn on session {}",
            mail.len(),
            self.inbox,
            self.session_id
        );
        let prompt = agent::external_mail_prompt(mail);
        view.thread.update(cx, |thread, cx| {
            thread.set_waiting_for_mail(false, cx);
            thread.mark_next_submission_mail();
        });
        view.send_content(
            Task::ready(Ok(Some((vec![prompt.into()], Vec::new())))),
            false,
            window,
            cx,
        );
        bind(&self.mailroom, &self.session_id, &self.inbox, &self.cwd, cx);
    }
}

/// Drops a terminal notice for a job whose end was already delivered from
/// `inbox`, keyed by job and recipient; every other envelope passes.
fn dedupe_job_notices(
    mail: Vec<Envelope>,
    inbox: &str,
    delivered: &mut HashSet<String>,
) -> Vec<Envelope> {
    mail.into_iter()
        .filter(|envelope| {
            let Some(job) = agent_mail::awaited_jobs::terminal_notice_short_id(&envelope.body)
            else {
                return true;
            };
            let fresh = delivered.insert(format!("{job}@{inbox}"));
            if !fresh {
                log::info!(
                    "agent-mail: [codex] dropping a repeated end notice for job {job} in {inbox}"
                );
            }
            fresh
        })
        .collect()
}

/// "2 rig jobs pending on bmo" for the job-wait clock (issue 132).
pub(crate) fn awaited_jobs_detail(jobs: &[agent_mail::awaited_jobs::AwaitedJob]) -> String {
    let mut rigs: Vec<&str> = jobs.iter().map(|job| job.rig.as_str()).collect();
    rigs.sort_unstable();
    rigs.dedup();
    let noun = if jobs.len() == 1 { "job" } else { "jobs" };
    format!("{} rig {noun} pending on {}", jobs.len(), rigs.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn notice(id: &str, body: &str) -> Envelope {
        Envelope {
            id: id.to_string(),
            from: "jobs@bmo".to_string(),
            to: "codex-b64c6a60cb96@amo".to_string(),
            sent_at: "2026-12-15T00:00:00Z".to_string(),
            reply_to: None,
            deliver_at: None,
            mode: MailMode::Queued,
            via_boss: false,
            provider: None,
            delivered_late_secs: None,
            body: body.to_string(),
        }
    }

    #[test]
    fn a_repeated_end_notice_is_delivered_once_per_job_and_recipient() {
        let mut delivered = HashSet::default();
        let first = dedupe_job_notices(
            vec![
                notice("a", "job 16c93ed4 DONE on bmo (exit 0): gate"),
                notice("b", "please look at the gate"),
            ],
            "codex-b64c6a60cb96",
            &mut delivered,
        );
        assert_eq!(first.len(), 2);
        let repeat = dedupe_job_notices(
            vec![
                notice("c", "job 16c93ed4 DONE on bmo (exit 0): gate"),
                notice("d", "job 2a2a2a2a FAILED on bmo (exit 1): bench"),
            ],
            "codex-b64c6a60cb96",
            &mut delivered,
        );
        assert_eq!(
            repeat
                .iter()
                .map(|envelope| envelope.id.as_str())
                .collect::<Vec<_>>(),
            vec!["d"]
        );
        let other_recipient = dedupe_job_notices(
            vec![notice("e", "job 16c93ed4 DONE on bmo (exit 0): gate")],
            "codex-000000000000",
            &mut delivered,
        );
        assert_eq!(other_recipient.len(), 1);
    }

    #[test]
    fn job_wait_detail_names_count_and_rigs() {
        let now = chrono::Utc::now();
        let job = |id: &str, rig: &str| agent_mail::awaited_jobs::AwaitedJob {
            id: id.to_string(),
            rig: rig.to_string(),
            title: "gate".to_string(),
            submitted_at: now,
            deadline: now,
        };
        assert_eq!(
            awaited_jobs_detail(&[job("a", "bmo")]),
            "1 rig job pending on bmo"
        );
        assert_eq!(
            awaited_jobs_detail(&[job("a", "bmo"), job("b", "amo"), job("c", "bmo")]),
            "3 rig jobs pending on amo, bmo"
        );
    }
}
