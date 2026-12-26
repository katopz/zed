//! Dead-session relaunch (issue 096 A(ii), Claude verdict 2026-12-03): a
//! self-addressed `deliver_at` wake carries its session's own checkpoint, so
//! when the session that armed it is dead nobody else can act on it. Each
//! `zed-wake` tick runs [`pass`] — separately from the Zed launch, which
//! returns early whenever a Zed is live — and resumes such a session headless
//! through the rig-run job queue. The race guard is the dead-claimer probe
//! ([`ClaimerProbe`]): a session with any live claimer is never relaunched.

use crate::jobs::{JobSpec, KeyClaim, KeyOutcome, Lane, Needs};
use crate::session_record::{ClaimerProbe, SessionRecord, SessionStore};
use crate::{ALL_NAME, ANY_NAME, Address, Envelope, HOOK_NO_WAIT_ENV, MailMode, Mailroom};
use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// A wake younger than this past its `deliver_at` is left to a live hook
/// waiter, which claims it within a poll (500 ms).
pub const RELAUNCH_GRACE: Duration = Duration::from_secs(2 * 60);
/// One relaunch per session this often: the job's own timeout, so a second
/// wake for the same session waits for the first resume to end.
pub const SESSION_COOLDOWN: Duration = Duration::from_secs(30 * 60);
pub const MAX_LAUNCHES_PER_TICK: usize = 2;
pub const RELAUNCH_TIMEOUT: Duration = Duration::from_secs(30 * 60);
pub const RELAUNCH_EST: Duration = Duration::from_secs(10 * 60);
/// sprint!326 T13 / issue 098 T-c — the bounce-noise ceiling: a due
/// self-addressed wake that is STILL unmapped or unresumable this long
/// after its due time is dead-lettered once, instead of being re-delivered
/// forever (the 30-unmapped-wake wave re-delivered bounce noise for hours).
pub const WAKE_EXPIRE: Duration = Duration::from_secs(24 * 60 * 60);
/// Inbox-name prefix the Zed mail bridge derives for native threads
/// (`native_thread_mail_name` in crates/agent). The bridge owns those
/// inboxes' delivery — it resumes saved threads by name and parks
/// unresolvable ones itself — so the relaunch pass neither relaunches nor
/// raises no-record incidents for them; only the T-c ceiling applies.
pub(crate) const ZED_INBOX_PREFIX: &str = "zed-";
/// Overrides the `claude` binary the relaunch job runs.
pub const CLAUDE_BIN_ENV: &str = "AGENT_MAIL_CLAUDE_BIN";
/// Attempt rows outlive the session records they point at.
const ATTEMPT_RETENTION: Duration = Duration::from_secs(14 * 24 * 60 * 60);
/// The same incident is re-mailed to the boss at most this often.
const INCIDENT_REMAIL: Duration = Duration::from_secs(24 * 60 * 60);
const INCIDENTS_KEPT: usize = 50;
const BOSS_INBOX: &str = "boss";
const SENDER: &str = "relaunch";

pub fn relaunch_key(session_id: &str) -> String {
    format!("relaunch-{session_id}")
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RelaunchIncident {
    pub fingerprint: String,
    pub detail: String,
    pub at: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Attempt {
    session_id: String,
    at: String,
    outcome: String,
}

impl Attempt {
    /// A wake still pending this long after its one attempt was never claimed
    /// by the resumed session: the job died, or never started. Measured from
    /// the attempt, not the due time, so a relaunch of an already-old wake
    /// gets the full window to run.
    fn is_spent(&self, now: chrono::DateTime<chrono::Utc>) -> bool {
        parse_stamp(&self.at).is_some_and(|at| {
            chrono::Duration::from_std(WAKE_EXPIRE).is_ok_and(|expire| now - at >= expire)
        })
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct RelaunchState {
    /// Keyed by mail id: one launch attempt per wake, ever.
    #[serde(default)]
    attempts: BTreeMap<String, Attempt>,
    #[serde(default)]
    session_last_launch: BTreeMap<String, String>,
    /// Fingerprint -> when the boss was last mailed about it.
    #[serde(default)]
    reported: BTreeMap<String, String>,
    #[serde(default)]
    incidents: VecDeque<RelaunchIncident>,
}

impl RelaunchState {
    fn prune(&mut self, now: chrono::DateTime<chrono::Utc>) {
        let keep = |stamp: &str, window: Duration| {
            parse_stamp(stamp).is_some_and(|at| {
                chrono::Duration::from_std(window).is_ok_and(|window| now - at < window)
            })
        };
        self.attempts
            .retain(|_, attempt| keep(&attempt.at, ATTEMPT_RETENTION));
        self.session_last_launch
            .retain(|_, at| keep(at, SESSION_COOLDOWN));
        self.reported.retain(|_, at| keep(at, INCIDENT_REMAIL));
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchOutcome {
    Queued,
    /// The `relaunch-<session_id>` key already names a running job: one
    /// writer per transcript (contract item 6).
    Duplicate {
        rig: String,
        id: String,
    },
}

/// Where a relaunch job goes. The production [`QueueLauncher`] claims the
/// key and enqueues on this rig; tests capture the spec instead.
pub trait JobLauncher {
    fn launch(&self, spec: &JobSpec) -> Result<LaunchOutcome>;
}

/// The `rig run --shared --key ...` submit path, in-process on this rig: the
/// session's cwd and transcript live here.
pub struct QueueLauncher<'a> {
    pub mailroom: &'a Mailroom,
}

impl JobLauncher for QueueLauncher<'_> {
    fn launch(&self, spec: &JobSpec) -> Result<LaunchOutcome> {
        let rigs = self.mailroom.rigs()?;
        let referee_key = spec.referee_key();
        if let Some(key) = &referee_key {
            let claim = KeyClaim {
                key: key.clone(),
                rig: rigs.self_rig,
                id: spec.id.clone(),
                notify: spec.notify.clone(),
                tenant: None,
            };
            match self.mailroom.claim_key_remote(&claim) {
                Ok(KeyOutcome::Duplicate { rig, id }) => {
                    return Ok(LaunchOutcome::Duplicate { rig, id });
                }
                Ok(KeyOutcome::CrossTenant { owner, .. }) => bail!(
                    "key `{key}` belongs to tenant {}",
                    owner.as_deref().unwrap_or("(first-party)")
                ),
                Ok(KeyOutcome::Claimed) => {}
                Err(error) => eprintln!(
                    "relaunch: DEDUP-DEGRADED (orchestrator unreachable, key not checked): {error:#}"
                ),
            }
        }
        if let Err(error) = self.mailroom.enqueue_job(spec) {
            if let Some(key) = &referee_key {
                self.mailroom.release_key_after_failed_enqueue(key);
            }
            return Err(error);
        }
        Ok(LaunchOutcome::Queued)
    }
}

pub struct RelaunchContext<'a> {
    pub store: SessionStore,
    pub probe: ClaimerProbe<'a>,
    pub claude_bin: String,
    pub launcher: &'a dyn JobLauncher,
    pub max_per_tick: usize,
}

impl<'a> RelaunchContext<'a> {
    pub fn from_env(mailroom: &Mailroom, launcher: &'a dyn JobLauncher) -> Result<Self> {
        Ok(Self {
            store: SessionStore::for_mailroom(mailroom),
            probe: ClaimerProbe::from_env(mailroom)?,
            claude_bin: default_claude_bin(),
            launcher,
            max_per_tick: MAX_LAUNCHES_PER_TICK,
        })
    }
}

/// `$AGENT_MAIL_CLAUDE_BIN`, else the installer's usual locations (a job's
/// PATH may not include `~/.local/bin`), else `claude` from PATH.
fn default_claude_bin() -> String {
    if let Ok(bin) = std::env::var(CLAUDE_BIN_ENV)
        && !bin.trim().is_empty()
    {
        return bin;
    }
    crate::home_dir()
        .ok()
        .into_iter()
        .flat_map(|home| {
            [
                home.join(".local/bin/claude"),
                home.join(".claude/local/claude"),
            ]
        })
        .find(|path| path.is_file())
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| "claude".to_string())
}

/// Whether the relaunch job's program would actually spawn: a recorded path
/// must exist as a file, a bare name must resolve on `path_var`. The pass
/// pre-flights this instead of queueing a job that dies `could not start:
/// No such file or directory` with a thin log — a rig without the provider
/// binary (amo has no `claude` CLI; katgpt-rs issue 1284) refuses up front
/// with the remedy named, and the wake keeps its T-c ceiling.
fn claude_bin_resolves(claude_bin: &str, path_var: Option<&std::ffi::OsStr>) -> bool {
    if claude_bin.contains('/') || claude_bin.contains('\\') {
        return std::path::Path::new(claude_bin).is_file();
    }
    path_var.is_some_and(|path_var| {
        crate::rig::executable_in(path_var, claude_bin, std::env::consts::EXE_SUFFIX)
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launched {
    pub session_id: String,
    pub mail_id: String,
    pub job_id: String,
    pub outcome: LaunchOutcome,
}

#[derive(Debug, Default, PartialEq)]
pub struct RelaunchReport {
    pub launched: Vec<Launched>,
    /// Mail ids whose session still has a live claimer — or, since issue
    /// 098 T-b, whose INBOX shows a fresh live-registry entry or a live
    /// waiter lock (the sweep that replaced the no-record refusal for
    /// idle-but-alive lanes).
    pub skipped_live: Vec<String>,
    /// Mail ids left to the Zed mail bridge (issue 098 T-b): a `zed-`-named
    /// inbox the bridge resolves itself (resume a saved thread, park an
    /// unresolvable one). Never an incident on the relaunch side.
    pub skipped_zed: Vec<String>,
    /// Mail ids dead-lettered by the T-c ceiling: unmapped or unresumable
    /// past [`WAKE_EXPIRE`], moved to the inbox's `dead/` once.
    pub expired: Vec<String>,
    /// Mail ids held back by the session cooldown or the per-tick cap.
    pub deferred: Vec<String>,
    pub incidents: Vec<RelaunchIncident>,
}

fn parse_stamp(stamp: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    chrono::DateTime::parse_from_rfc3339(stamp)
        .ok()
        .map(|stamp| stamp.with_timezone(&chrono::Utc))
}

fn short(text: &str) -> String {
    text.chars().take(8).collect()
}

/// When `envelope` is a non-fyi self-addressed wake sitting in its own
/// `inbox`, due at least [`RELAUNCH_GRACE`] ago: its `deliver_at`.
fn due_self_wake(
    envelope: &Envelope,
    inbox: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<chrono::DateTime<chrono::Utc>> {
    if envelope.mode == MailMode::Fyi || envelope.from != envelope.to {
        return None;
    }
    if Address::parse(&envelope.to).ok()?.name != inbox {
        return None;
    }
    let due = parse_stamp(envelope.deliver_at.as_deref()?)?;
    let grace = chrono::Duration::from_std(RELAUNCH_GRACE).ok()?;
    (now - due >= grace).then_some(due)
}

/// Only Claude Code sessions resume with `claude --resume`: the record
/// carries an entrypoint exactly when the hook found the session's
/// `~/.claude/sessions` entry.
fn is_relaunchable(record: &SessionRecord) -> bool {
    record
        .entrypoint
        .as_deref()
        .is_some_and(|entrypoint| !entrypoint.trim().is_empty())
}

fn relaunch_prompt(envelope: &Envelope, inbox: &str) -> String {
    format!(
        "agent-mail relaunch (issue 096): your scheduled wake {} fired after this session \
         had exited, so it was resumed headless to act on it. The wake follows; the mail \
         hooks may inject it again.\n\n{}",
        envelope.id,
        crate::render(std::slice::from_ref(envelope), Some(inbox))
    )
}

/// The exact job a relaunch queues: `env AGENT_MAIL_HOOK_NO_WAIT=1 claude
/// --resume <id> -p <wake>` in the recorded cwd, shared lane, keyed per
/// session, bounded by the timeout, pinned to this rig.
pub fn relaunch_spec(
    record: &SessionRecord,
    envelope: &Envelope,
    inbox: &str,
    claude_bin: &str,
    self_rig: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> JobSpec {
    JobSpec {
        id: uuid::Uuid::now_v7().to_string(),
        lane: Lane::Shared,
        isolated: Some(false),
        title: format!(
            "relaunch {inbox} ({}) for wake {}",
            short(&record.session_id),
            short(&envelope.id)
        ),
        argv: vec![
            claude_bin.to_string(),
            "--resume".to_string(),
            record.session_id.clone(),
            "-p".to_string(),
            relaunch_prompt(envelope, inbox),
        ],
        base_est_secs: None,
        payload_declared: Vec::new(),
        cwd: Some(record.cwd.clone()),
        needs: Needs {
            cores: 1.0,
            mem_gb: 1.0,
            ..Needs::default()
        },
        key: Some(relaunch_key(&record.session_id)),
        notify: Some(format!("{inbox}@{self_rig}")),
        notify_mode: MailMode::Fyi,
        timeout_secs: Some(RELAUNCH_TIMEOUT.as_secs()),
        worktree: None,
        mirror: None,
        verify: None,
        result_path: None,
        est_secs: Some(RELAUNCH_EST.as_secs()),
        urgent: false,
        movable: false,
        moved_from: None,
        tenant: None,
        load_invariant: false,
        gpu_serial: false,
        no_cap: false,
        env: std::collections::BTreeMap::from([(HOOK_NO_WAIT_ENV.to_string(), "1".to_string())]),
        submitted_at: now.to_rfc3339(),
    }
}

fn state_path(mailroom: &Mailroom) -> PathBuf {
    mailroom.home().join("watch").join("relaunch.json")
}

fn write_state(path: &Path, state: &RelaunchState) -> Result<()> {
    fs::create_dir_all(path.parent().context("relaunch state dir")?)?;
    let staged = path.with_extension("tmp");
    fs::write(&staged, serde_json::to_vec_pretty(state)?)?;
    fs::rename(&staged, path)?;
    Ok(())
}

/// One relaunch pass over this rig's pending mail.
pub fn pass(
    mailroom: &Mailroom,
    context: &RelaunchContext<'_>,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<RelaunchReport> {
    let rigs = mailroom.rigs()?;
    let path = state_path(mailroom);
    let mut state: RelaunchState = fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    state.prune(now);
    let stamp = now.to_rfc3339();
    let mut report = RelaunchReport::default();
    let incident = |report: &mut RelaunchReport, fingerprint: String, detail: String| {
        report.incidents.push(RelaunchIncident {
            fingerprint,
            detail,
            at: stamp.clone(),
        });
    };
    let mut launches = 0;
    let mut cap_reported = false;
    // sprint!326 T13 / issue 098 T-c: past this age a still-unroutable
    // self-wake is dead-lettered once instead of bouncing forever.
    let expire = |report: &mut RelaunchReport,
                  state: &mut RelaunchState,
                  envelope: &Envelope,
                  inbox: &str,
                  why: &str| {
        match mailroom.dead_letter(inbox, &envelope.id) {
            Ok(()) => {
                state.attempts.insert(
                    envelope.id.clone(),
                    Attempt {
                        // No session ever claimed this wake; the inbox is the
                        // forensic pointer.
                        session_id: inbox.to_string(),
                        at: stamp.clone(),
                        outcome: format!("expired ({why})"),
                    },
                );
                report.expired.push(envelope.id.clone());
                incident(
                    report,
                    format!("relaunch:expired:{}", envelope.id),
                    format!(
                        "wake {} in {inbox} expired: still {why} more than {:.0} h past due — \
                         moved to {inbox}/dead/ (issue 098 T-c bounce-noise ceiling)",
                        envelope.id,
                        WAKE_EXPIRE.as_secs_f64() / 3600.0
                    ),
                );
            }
            Err(error) => incident(
                report,
                format!("relaunch:expire-failed:{}", envelope.id),
                format!(
                    "wake {} in {inbox} earned expiry ({why}) but dead-lettering failed: {error:#}",
                    envelope.id
                ),
            ),
        }
    };
    for inbox in mailroom.pending_names() {
        if inbox == ANY_NAME || inbox == ALL_NAME || crate::boss::is_system_inbox(&inbox) {
            continue;
        }
        for envelope in mailroom.peek(std::slice::from_ref(&inbox)) {
            let Some(due) = due_self_wake(&envelope, &inbox, now) else {
                continue;
            };
            // Zed issue 154: an attempt row blocks a second launch, never the
            // T-c ceiling — skipping outright kept a failed launch's wake
            // pending until the row was pruned, which then relaunched it.
            let spent_attempt = match state.attempts.get(&envelope.id) {
                Some(attempt) if !attempt.is_spent(now) => continue,
                Some(attempt) => Some(format!(
                    "unclaimed after its relaunch ({})",
                    attempt.outcome
                )),
                None => None,
            };
            let past_expire =
                chrono::Duration::from_std(WAKE_EXPIRE).is_ok_and(|expire| now - due >= expire);
            // Issue 098 T-b: a `zed-`-named inbox is the mail bridge's to
            // resolve (it resumes the saved thread by name, or parks it); a
            // refusal here would bounce the wake the bridge may still
            // deliver. Skip it — silently while young, dead-lettered at the
            // T-c ceiling (the bridge's own park is not a delivery).
            if inbox.starts_with(ZED_INBOX_PREFIX) {
                if past_expire {
                    expire(
                        &mut report,
                        &mut state,
                        &envelope,
                        &inbox,
                        "unresolved by the mail bridge",
                    );
                } else {
                    report.skipped_zed.push(envelope.id.clone());
                }
                continue;
            }
            // A live owner of the inbox claims the wake itself, whether or not
            // a record names the inbox: a fresh liveness entry (a live Zed
            // session — possibly the successor of the recorded dead one, zed
            // issue 154) or a live waiter lock (an external Claude session is
            // mid-wait, issue 098 T-b).
            let live_here = mailroom
                .live_agents()
                .iter()
                .any(|agent| agent.name == inbox);
            if live_here || context.probe.live_waiter(&inbox, now) {
                report.skipped_live.push(envelope.id.clone());
                continue;
            }
            let Some(record) = context.store.find_by_inbox(&inbox) else {
                // The T-c ceiling: unmapped this long = dead-letter once.
                if past_expire {
                    expire(
                        &mut report,
                        &mut state,
                        &envelope,
                        &inbox,
                        "with no session record naming its inbox",
                    );
                } else {
                    incident(
                        &mut report,
                        format!("relaunch:no-record:{}", envelope.id),
                        format!(
                            "self-addressed wake {} in {inbox} fired at {} but no session record \
                             names the inbox — its session cannot be judged dead or resumed",
                            envelope.id,
                            due.to_rfc3339()
                        ),
                    );
                }
                continue;
            };
            if context.probe.live_claimer(&record, now).is_some() {
                report.skipped_live.push(envelope.id.clone());
                continue;
            }
            if let Some(why) = spent_attempt {
                expire(&mut report, &mut state, &envelope, &inbox, &why);
                continue;
            }
            if !is_relaunchable(&record) {
                // The T-c ceiling applies here too: a record with no Claude
                // entrypoint can never resume, so past the ceiling the wake
                // stops bouncing.
                if past_expire {
                    expire(
                        &mut report,
                        &mut state,
                        &envelope,
                        &inbox,
                        "with a record that has no Claude entrypoint",
                    );
                } else {
                    incident(
                        &mut report,
                        format!("relaunch:not-claude:{}", envelope.id),
                        format!(
                            "wake {} in {inbox}: session {} is dead but its record has no Claude \
                             entrypoint, so `claude --resume` cannot pick it up",
                            envelope.id, record.session_id
                        ),
                    );
                }
                continue;
            }
            if !Path::new(&record.cwd).is_dir() {
                if past_expire {
                    expire(
                        &mut report,
                        &mut state,
                        &envelope,
                        &inbox,
                        "with its recorded cwd gone",
                    );
                } else {
                    incident(
                        &mut report,
                        format!("relaunch:no-cwd:{}", envelope.id),
                        format!(
                            "wake {} in {inbox}: session {} is dead but its recorded cwd {} is gone",
                            envelope.id, record.session_id, record.cwd
                        ),
                    );
                }
                continue;
            }
            if !claude_bin_resolves(&context.claude_bin, std::env::var_os("PATH").as_deref()) {
                if past_expire {
                    expire(
                        &mut report,
                        &mut state,
                        &envelope,
                        &inbox,
                        "with no resumable provider binary on this rig",
                    );
                } else {
                    incident(
                        &mut report,
                        format!("relaunch:no-claude-bin:{}", envelope.id),
                        format!(
                            "wake {} in {inbox}: session {} is dead but its relaunch program \
                             '{}' resolves to no file on this rig (recorded path or PATH lookup) \
                             — set {CLAUDE_BIN_ENV} or install Claude Code; the wake waits",
                            envelope.id, record.session_id, context.claude_bin
                        ),
                    );
                }
                continue;
            }
            if state.session_last_launch.contains_key(&record.session_id) {
                report.deferred.push(envelope.id.clone());
                continue;
            }
            if launches >= context.max_per_tick {
                report.deferred.push(envelope.id.clone());
                if !cap_reported {
                    cap_reported = true;
                    incident(
                        &mut report,
                        "relaunch:cap".to_string(),
                        format!(
                            "relaunch cap hit: {} dead-session wake(s) launched this tick; the \
                             rest wait for the next tick",
                            context.max_per_tick
                        ),
                    );
                }
                continue;
            }
            launches += 1;
            let spec = relaunch_spec(
                &record,
                &envelope,
                &inbox,
                &context.claude_bin,
                &rigs.self_rig,
                now,
            );
            let outcome = context.launcher.launch(&spec);
            state.attempts.insert(
                envelope.id.clone(),
                Attempt {
                    session_id: record.session_id.clone(),
                    at: stamp.clone(),
                    outcome: match &outcome {
                        Ok(LaunchOutcome::Queued) => format!("queued {}", spec.id),
                        Ok(LaunchOutcome::Duplicate { rig, id }) => {
                            format!("duplicate of {id} on {rig}")
                        }
                        Err(error) => format!("failed: {error:#}"),
                    },
                },
            );
            state
                .session_last_launch
                .insert(record.session_id.clone(), stamp.clone());
            match outcome {
                Ok(outcome) => report.launched.push(Launched {
                    session_id: record.session_id.clone(),
                    mail_id: envelope.id.clone(),
                    job_id: spec.id.clone(),
                    outcome,
                }),
                Err(error) => incident(
                    &mut report,
                    format!("relaunch:failed:{}", envelope.id),
                    format!(
                        "wake {} in {inbox}: relaunching dead session {} failed: {error:#}",
                        envelope.id, record.session_id
                    ),
                ),
            }
        }
    }
    let boss = rigs.orchestrator.as_deref().unwrap_or(&rigs.self_rig);
    for raised in &report.incidents {
        if state.reported.contains_key(&raised.fingerprint) {
            continue;
        }
        state
            .reported
            .insert(raised.fingerprint.clone(), stamp.clone());
        state.incidents.push_back(raised.clone());
        while state.incidents.len() > INCIDENTS_KEPT {
            state.incidents.pop_front();
        }
        eprintln!(
            "relaunch: incident {}: {}",
            raised.fingerprint, raised.detail
        );
        let sent = Address::parse(&format!("{BOSS_INBOX}@{boss}"))
            .and_then(|to| {
                mailroom.compose(
                    &to,
                    SENDER,
                    format!("[relaunch incident] {}", raised.detail),
                    None,
                )
            })
            .and_then(|envelope| mailroom.send(&envelope));
        if let Err(error) = sent {
            eprintln!("relaunch: mailing the boss failed: {error:#}");
        }
    }
    write_state(&path, &state)?;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_record::{SessionEvent, SessionSighting};
    use std::cell::RefCell;

    struct CapturingLauncher {
        specs: RefCell<Vec<JobSpec>>,
        fail: bool,
    }

    impl CapturingLauncher {
        fn new(fail: bool) -> Self {
            Self {
                specs: RefCell::new(Vec::new()),
                fail,
            }
        }
    }

    impl JobLauncher for CapturingLauncher {
        fn launch(&self, spec: &JobSpec) -> Result<LaunchOutcome> {
            self.specs.borrow_mut().push(spec.clone());
            match self.fail {
                true => bail!("injected launch failure"),
                false => Ok(LaunchOutcome::Queued),
            }
        }
    }

    const DEAD_PID: u32 = 11;
    const LIVE_PID: u32 = 22;

    fn alive(pid: u32) -> bool {
        pid == LIVE_PID
    }

    struct Fixture {
        dir: tempfile::TempDir,
        room: Mailroom,
        cwd: PathBuf,
        /// A real file: the provider-binary pre-flight (issue 1284) resolves
        /// the recorded path like the executor's spawn would.
        claude_bin: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let room = Mailroom::new(dir.path().join("mail"));
            room.init("m3").unwrap();
            let cwd = dir.path().join("work");
            fs::create_dir_all(&cwd).unwrap();
            let claude_bin = dir.path().join("bin/claude");
            fs::create_dir_all(claude_bin.parent().unwrap()).unwrap();
            fs::write(&claude_bin, "#!/bin/sh\n").unwrap();
            Self {
                dir,
                room,
                cwd,
                claude_bin,
            }
        }

        fn context<'a>(&self, launcher: &'a dyn JobLauncher) -> RelaunchContext<'a> {
            RelaunchContext {
                store: SessionStore::for_mailroom(&self.room),
                probe: ClaimerProbe {
                    claude_sessions_dir: self.dir.path().join("claude").join("sessions"),
                    waiters_dir: self.room.home().join("waiters"),
                    process_alive: &alive,
                },
                claude_bin: self.claude_bin.display().to_string(),
                launcher,
                max_per_tick: MAX_LAUNCHES_PER_TICK,
            }
        }

        fn record_session(&self, session_id: &str, name: &str, pid: u32, entrypoint: Option<&str>) {
            let names = vec![name.to_string()];
            let cwd = self.cwd.display().to_string();
            SessionStore::for_mailroom(&self.room)
                .record(
                    &SessionSighting {
                        session_id,
                        names: &names,
                        cwd: &cwd,
                        entrypoint,
                        pid: Some(pid),
                        event: SessionEvent::Stop,
                    },
                    chrono::Utc::now(),
                )
                .unwrap();
        }

        /// A self-addressed wake for `name`, already due `due_minutes_ago`.
        fn wake(&self, name: &str, due_minutes_ago: i64, mode: MailMode) -> Envelope {
            let to = Address::parse(&format!("{name}@m3")).unwrap();
            let mut envelope = self
                .room
                .compose(
                    &to,
                    &format!("{name}@m3"),
                    "resume the checkpoint".into(),
                    None,
                )
                .unwrap();
            envelope.deliver_at = Some(
                (chrono::Utc::now() - chrono::Duration::minutes(due_minutes_ago)).to_rfc3339(),
            );
            envelope.mode = mode;
            self.room.send(&envelope).unwrap();
            envelope
        }

        fn boss_mail(&self) -> Vec<Envelope> {
            self.room.peek(&[BOSS_INBOX.to_string()])
        }
    }

    #[test]
    fn launches_the_exact_rig_run_job_for_a_dead_session() {
        let fixture = Fixture::new();
        fixture.record_session("sid-dead", "mbx-dead", DEAD_PID, Some("cli"));
        let wake = fixture.wake("mbx-dead", 5, MailMode::Queued);
        let launcher = CapturingLauncher::new(false);
        let now = chrono::Utc::now();
        let report = pass(&fixture.room, &fixture.context(&launcher), now).unwrap();
        let specs = launcher.specs.borrow();
        assert_eq!(specs.len(), 1, "{report:?}");
        let spec = &specs[0];
        assert_eq!(spec.key.as_deref(), Some("relaunch-sid-dead"));
        assert_eq!(spec.timeout_secs, Some(30 * 60));
        assert_eq!(spec.est_secs, Some(10 * 60));
        assert_eq!(spec.lane, Lane::Shared);
        assert!(!spec.movable, "the transcript lives on this rig");
        assert_eq!(spec.cwd.as_deref(), Some(fixture.cwd.to_str().unwrap()));
        assert_eq!(spec.notify.as_deref(), Some("mbx-dead@m3"));
        assert_eq!(spec.notify_mode, MailMode::Fyi);
        assert_eq!(
            spec.argv[..4],
            [
                fixture.claude_bin.to_str().unwrap().to_string(),
                "--resume".to_string(),
                "sid-dead".to_string(),
                "-p".to_string()
            ]
        );
        assert_eq!(spec.argv.len(), 5);
        assert!(spec.argv[4].contains(&wake.id) && spec.argv[4].contains("resume the checkpoint"));
        assert_eq!(
            spec.env.get(HOOK_NO_WAIT_ENV).map(String::as_str),
            Some("1"),
            "the no-wait flag rides the spec's env, not an `env` argv prefix"
        );
        assert_eq!(report.launched.len(), 1);
        assert_eq!(report.launched[0].mail_id, wake.id);
        assert!(report.incidents.is_empty());
        assert_eq!(
            fixture.room.peek(&["mbx-dead".to_string()]).len(),
            1,
            "never claimed"
        );
    }

    #[test]
    fn a_live_session_is_never_relaunched() {
        let fixture = Fixture::new();
        let launcher = CapturingLauncher::new(false);
        // Each live-claimer arm on its own: recorded pid, a ~/.claude/sessions
        // entry, a live waiter lock.
        fixture.record_session("sid-pid", "mbx-pid", LIVE_PID, Some("cli"));
        fixture.wake("mbx-pid", 10, MailMode::Queued);
        fixture.record_session("sid-file", "mbx-file", DEAD_PID, Some("cli"));
        fixture.wake("mbx-file", 10, MailMode::Queued);
        let sessions = fixture.dir.path().join("claude").join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        fs::write(
            sessions.join("5.json"),
            r#"{"pid":5,"sessionId":"sid-file"}"#,
        )
        .unwrap();
        fixture.record_session("sid-lock", "mbx-lock", DEAD_PID, Some("cli"));
        fixture.wake("mbx-lock", 10, MailMode::Queued);
        let waiters = fixture.room.home().join("waiters");
        fs::create_dir_all(&waiters).unwrap();
        fs::write(waiters.join("mbx-lock.lock"), format!("token {LIVE_PID}")).unwrap();

        let report = pass(
            &fixture.room,
            &fixture.context(&launcher),
            chrono::Utc::now(),
        )
        .unwrap();
        assert!(launcher.specs.borrow().is_empty(), "{report:?}");
        assert_eq!(report.skipped_live.len(), 3);
        assert!(report.incidents.is_empty());
    }

    #[test]
    fn grace_fyi_and_peer_mail_are_skipped() {
        let fixture = Fixture::new();
        fixture.record_session("sid-dead", "mbx-dead", DEAD_PID, Some("cli"));
        fixture.wake("mbx-dead", 1, MailMode::Queued);
        fixture.wake("mbx-dead", 10, MailMode::Fyi);
        let to = Address::parse("mbx-dead@m3").unwrap();
        let mut peer = fixture
            .room
            .compose(&to, "peer@m3", "a reply".into(), None)
            .unwrap();
        peer.deliver_at = Some((chrono::Utc::now() - chrono::Duration::hours(1)).to_rfc3339());
        fixture.room.send(&peer).unwrap();
        let launcher = CapturingLauncher::new(false);
        let report = pass(
            &fixture.room,
            &fixture.context(&launcher),
            chrono::Utc::now(),
        )
        .unwrap();
        assert!(launcher.specs.borrow().is_empty(), "{report:?}");
        assert!(report.incidents.is_empty());
        // Past the grace the queued wake qualifies.
        let later = chrono::Utc::now() + chrono::Duration::minutes(2);
        let report = pass(&fixture.room, &fixture.context(&launcher), later).unwrap();
        assert_eq!(launcher.specs.borrow().len(), 1, "{report:?}");
    }

    #[test]
    fn one_attempt_per_mail_cooldown_per_session_and_cap_per_tick() {
        let fixture = Fixture::new();
        let launcher = CapturingLauncher::new(false);
        fixture.record_session("sid-a", "mbx-a", DEAD_PID, Some("cli"));
        let first = fixture.wake("mbx-a", 10, MailMode::Queued);
        let now = chrono::Utc::now();
        pass(&fixture.room, &fixture.context(&launcher), now).unwrap();
        pass(&fixture.room, &fixture.context(&launcher), now).unwrap();
        assert_eq!(launcher.specs.borrow().len(), 1, "one attempt per mail id");

        let second = fixture.wake("mbx-a", 5, MailMode::Queued);
        let report = pass(&fixture.room, &fixture.context(&launcher), now).unwrap();
        assert_eq!(
            launcher.specs.borrow().len(),
            1,
            "inside the session cooldown"
        );
        assert_eq!(report.deferred, vec![second.id.clone()]);
        let after = now + chrono::Duration::minutes(31);
        let report = pass(&fixture.room, &fixture.context(&launcher), after).unwrap();
        assert_eq!(launcher.specs.borrow().len(), 2, "{report:?}");
        assert_eq!(report.launched[0].mail_id, second.id);
        assert_ne!(first.id, second.id);

        for (session, name) in [("sid-b", "mbx-b"), ("sid-c", "mbx-c"), ("sid-d", "mbx-d")] {
            fixture.record_session(session, name, DEAD_PID, Some("cli"));
            fixture.wake(name, 10, MailMode::Queued);
        }
        let report = pass(&fixture.room, &fixture.context(&launcher), after).unwrap();
        assert_eq!(report.launched.len(), MAX_LAUNCHES_PER_TICK);
        assert_eq!(report.deferred.len(), 1);
        assert_eq!(
            report
                .incidents
                .iter()
                .map(|incident| incident.fingerprint.as_str())
                .collect::<Vec<_>>(),
            vec!["relaunch:cap"]
        );
        let report = pass(&fixture.room, &fixture.context(&launcher), after).unwrap();
        assert_eq!(report.launched.len(), 1, "the capped wake goes next tick");
        assert_eq!(launcher.specs.borrow().len(), 5);
    }

    #[test]
    fn missing_record_failed_launch_and_ineligible_sessions_raise_boss_incidents() {
        let fixture = Fixture::new();
        let failing = CapturingLauncher::new(true);
        fixture.wake("mbx-ghost", 10, MailMode::Queued);
        fixture.record_session("sid-fail", "mbx-fail", DEAD_PID, Some("cli"));
        fixture.wake("mbx-fail", 10, MailMode::Queued);
        fixture.record_session("sid-other", "mbx-other", DEAD_PID, None);
        fixture.wake("mbx-other", 10, MailMode::Queued);
        let now = chrono::Utc::now();
        let report = pass(&fixture.room, &fixture.context(&failing), now).unwrap();
        let mut fingerprints: Vec<&str> = report
            .incidents
            .iter()
            .map(|incident| incident.fingerprint.split(':').nth(1).unwrap_or_default())
            .collect();
        fingerprints.sort_unstable();
        assert_eq!(fingerprints, vec!["failed", "no-record", "not-claude"]);
        assert_eq!(
            failing.specs.borrow().len(),
            1,
            "only the eligible session launched"
        );
        assert_eq!(fixture.boss_mail().len(), 3, "each incident mails the boss");

        // The failed launch is not retried for the same mail, and the
        // standing incidents are not re-mailed inside the remail window.
        let report = pass(&fixture.room, &fixture.context(&failing), now).unwrap();
        assert_eq!(failing.specs.borrow().len(), 1);
        assert_eq!(
            report.incidents.len(),
            2,
            "no-record and not-claude still stand"
        );
        assert_eq!(fixture.boss_mail().len(), 3);
    }

    // ── sprint!326 T13 / issue 098: the wake→session registry survives restarts ──

    #[test]
    fn an_unmapped_inbox_with_a_live_entry_or_waiter_skips_instead_of_refusing() {
        // Issue 098 T-b: the 30-wake wave hit IDLE-but-alive lanes — the
        // relaunch pass refused them "cannot judge dead or resumed" because
        // no session record named the inbox. The live sweep judges them: a
        // fresh liveness entry (a live Zed session owns the inbox) or a live
        // waiter lock (an external Claude session is mid-wait) means the
        // wake stays for its owner — skipped, no incident, no boss mail.
        let fixture = Fixture::new();
        let launcher = CapturingLauncher::new(false);
        // Non-zed names on purpose: the `zed-` prefix belongs to the mail
        // bridge (its own arm), and this test pins the live sweep.
        fixture.wake("live-inbox", 10, MailMode::Queued);
        fixture.wake("wait-inbox", 10, MailMode::Queued);
        let waiters = fixture.room.home().join("waiters");
        fs::create_dir_all(&waiters).unwrap();
        fs::write(waiters.join("wait-inbox.lock"), format!("token {LIVE_PID}")).unwrap();
        // A fresh liveness entry for the first inbox (the poller's shape).
        fixture
            .room
            .write_live_entry("live-inbox", "idle", "native", crate::census::Provider::Glm);
        let now = chrono::Utc::now();
        let report = pass(&fixture.room, &fixture.context(&launcher), now).unwrap();
        assert!(launcher.specs.borrow().is_empty(), "{report:?}");
        assert_eq!(report.skipped_live.len(), 2, "{report:?}");
        assert!(
            report.incidents.is_empty(),
            "no refusal incidents: {report:?}"
        );
        assert_eq!(fixture.boss_mail().len(), 0);
        // Both wakes stay in their inboxes for their owners.
        assert_eq!(
            fixture
                .room
                .peek(&["live-inbox".to_string(), "wait-inbox".to_string()])
                .len(),
            2
        );
    }

    #[test]
    fn a_young_zed_named_wake_is_left_to_the_bridge_without_an_incident() {
        // Issue 098 T-b: `zed-<id>` inboxes are the mail bridge's to resolve
        // (it resumes the saved thread by name). The relaunch pass neither
        // relaunches nor raises no-record incidents for them while young.
        let fixture = Fixture::new();
        let launcher = CapturingLauncher::new(false);
        let wake = fixture.wake("zed-ab12cd34", 10, MailMode::Queued);
        let now = chrono::Utc::now();
        let report = pass(&fixture.room, &fixture.context(&launcher), now).unwrap();
        assert!(launcher.specs.borrow().is_empty());
        assert_eq!(report.skipped_zed, vec![wake.id]);
        assert!(report.incidents.is_empty(), "{report:?}");
        assert_eq!(fixture.boss_mail().len(), 0);
    }

    #[test]
    fn an_unmapped_wake_past_the_ceiling_is_dead_lettered_once() {
        // Issue 098 T-c: the bounce-noise ceiling. Unmapped (no record, no
        // live entry, no waiter) past WAKE_EXPIRE: moved to `dead/` once —
        // out of every scan — with one incident, never re-delivered.
        let fixture = Fixture::new();
        let launcher = CapturingLauncher::new(false);
        let ancient = fixture.wake("mbx-ancient", 25 * 60, MailMode::Queued);
        fixture.wake("mbx-young", 10, MailMode::Queued);
        let now = chrono::Utc::now();
        let report = pass(&fixture.room, &fixture.context(&launcher), now).unwrap();
        assert_eq!(report.expired, vec![ancient.id], "{report:?}");
        // The dead-lettered wake left `new/` for good; the young one stays.
        assert!(
            fixture
                .room
                .home()
                .join("inbox")
                .join("mbx-ancient")
                .join("dead")
                .is_dir()
        );
        assert_eq!(fixture.room.peek(&["mbx-ancient".to_string()]).len(), 0);
        assert_eq!(fixture.room.peek(&["mbx-young".to_string()]).len(), 1);
        // One attempt row: the expiry is once-per-mail, and a second pass
        // neither re-expires (nothing left to see) nor re-mails (fingerprint).
        // The young wake still raises its no-record incident (pre-ceiling
        // behavior), so the boss saw two mails: expired + no-record.
        let report = pass(&fixture.room, &fixture.context(&launcher), now).unwrap();
        assert!(report.expired.is_empty());
        assert_eq!(
            fixture.boss_mail().len(),
            2,
            "expired mails once; the young no-record mails once"
        );
    }

    #[test]
    fn an_unresumable_record_past_the_ceiling_is_dead_lettered_too() {
        // not-claude (no entrypoint) is a permanent refusal — past the
        // ceiling it expires exactly like an unmapped inbox.
        let fixture = Fixture::new();
        let launcher = CapturingLauncher::new(false);
        fixture.record_session("sid-ancient", "mbx-entryless", DEAD_PID, None);
        fixture.wake("mbx-entryless", 25 * 60, MailMode::Queued);
        let now = chrono::Utc::now();
        let report = pass(&fixture.room, &fixture.context(&launcher), now).unwrap();
        assert_eq!(report.expired.len(), 1, "{report:?}");
        assert!(
            report
                .incidents
                .iter()
                .any(|incident| incident.fingerprint.starts_with("relaunch:expired:"))
        );
        assert!(
            fixture
                .room
                .home()
                .join("inbox")
                .join("mbx-entryless")
                .join("dead")
                .is_dir()
        );
    }

    #[test]
    fn a_missing_provider_bin_refuses_instead_of_queueing_a_doomed_job() {
        // Issue 1284: the relaunch pass used to queue `claude --resume` on a
        // rig with no `claude` binary — the job died `could not start: No
        // such file or directory` with a thin log and the wake stayed in
        // limbo. The pass now refuses up front with the remedy named.
        let fixture = Fixture::new();
        fixture.record_session("sid-dead", "mbx-bin", DEAD_PID, Some("cli"));
        let wake = fixture.wake("mbx-bin", 5, MailMode::Queued);
        let launcher = CapturingLauncher::new(false);
        let mut context = fixture.context(&launcher);
        context.claude_bin = fixture.dir.path().join("bin/gone").display().to_string();
        let report = pass(&fixture.room, &context, chrono::Utc::now()).unwrap();
        assert!(
            launcher.specs.borrow().is_empty(),
            "no doomed job is queued: {report:?}"
        );
        assert!(report.launched.is_empty());
        assert_eq!(
            report
                .incidents
                .iter()
                .map(|incident| incident.fingerprint.as_str())
                .collect::<Vec<_>>(),
            vec![format!("relaunch:no-claude-bin:{}", wake.id)],
            "{report:?}"
        );
        assert_eq!(
            fixture.room.peek(&["mbx-bin".to_string()]).len(),
            1,
            "the wake waits for its rig fix"
        );
    }

    #[test]
    fn a_missing_provider_bin_dead_letters_the_wake_past_the_ceiling() {
        // A rig without the binary is a permanent refusal — past the T-c
        // ceiling it expires exactly like a not-claude record.
        let fixture = Fixture::new();
        fixture.record_session("sid-dead", "mbx-binold", DEAD_PID, Some("cli"));
        let wake = fixture.wake("mbx-binold", 25 * 60, MailMode::Queued);
        let launcher = CapturingLauncher::new(false);
        let mut context = fixture.context(&launcher);
        context.claude_bin = fixture.dir.path().join("bin/gone").display().to_string();
        let report = pass(&fixture.room, &context, chrono::Utc::now()).unwrap();
        assert!(launcher.specs.borrow().is_empty());
        assert_eq!(report.expired, vec![wake.id], "{report:?}");
        assert!(
            report
                .incidents
                .iter()
                .any(|incident| incident.fingerprint.starts_with("relaunch:expired:")),
            "the expiry fingerprints, not the refusal: {report:?}"
        );
        assert!(
            fixture
                .room
                .home()
                .join("inbox")
                .join("mbx-binold")
                .join("dead")
                .is_dir()
        );
    }

    #[test]
    fn a_wake_whose_relaunch_never_claimed_it_expires_a_day_later() {
        // Zed issue 154: the attempt row hid the ceiling, so the wake of a
        // doomed launch stayed pending until the row was pruned at 14 days
        // and was then launched again.
        let fixture = Fixture::new();
        fixture.record_session("sid-dead", "mbx-doomed", DEAD_PID, Some("cli"));
        // Already past the ceiling when first seen (the rig was off).
        let wake = fixture.wake("mbx-doomed", 25 * 60, MailMode::Queued);
        let launcher = CapturingLauncher::new(false);
        let now = chrono::Utc::now();
        let report = pass(&fixture.room, &fixture.context(&launcher), now).unwrap();
        assert_eq!(report.launched.len(), 1, "{report:?}");

        let soon = now + chrono::Duration::hours(1);
        let report = pass(&fixture.room, &fixture.context(&launcher), soon).unwrap();
        assert!(
            report.expired.is_empty(),
            "the job may still run: {report:?}"
        );

        let next_day = now + chrono::Duration::hours(25);
        let report = pass(&fixture.room, &fixture.context(&launcher), next_day).unwrap();
        assert_eq!(report.expired, vec![wake.id], "{report:?}");
        assert!(report.incidents[0].detail.contains("queued"), "{report:?}");

        let pruned = now + chrono::Duration::days(40);
        pass(&fixture.room, &fixture.context(&launcher), pruned).unwrap();
        assert_eq!(launcher.specs.borrow().len(), 1, "launched once, ever");
    }

    #[test]
    fn a_live_successor_on_the_inbox_stops_the_relaunch_of_its_dead_predecessor() {
        let fixture = Fixture::new();
        fixture.record_session("sid-dead", "mbx-heir", DEAD_PID, Some("cli"));
        let wake = fixture.wake("mbx-heir", 10, MailMode::Queued);
        fixture
            .room
            .write_live_entry("mbx-heir", "idle", "native", crate::census::Provider::Glm);
        let launcher = CapturingLauncher::new(false);
        let report = pass(
            &fixture.room,
            &fixture.context(&launcher),
            chrono::Utc::now(),
        )
        .unwrap();
        assert!(launcher.specs.borrow().is_empty(), "{report:?}");
        assert_eq!(report.skipped_live, vec![wake.id]);
    }

    #[test]
    fn the_bin_resolver_checks_the_recorded_path_then_path_lookup() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir
            .path()
            .join(format!("claude{}", std::env::consts::EXE_SUFFIX));
        fs::write(&real, "bin").unwrap();
        assert!(
            claude_bin_resolves(&real.display().to_string(), None),
            "an existing recorded path needs no PATH"
        );
        assert!(
            !claude_bin_resolves(&dir.path().join("gone").display().to_string(), None),
            "a missing recorded path refuses"
        );
        let path_var = std::env::join_paths([dir.path()]).unwrap();
        assert!(
            claude_bin_resolves("claude", Some(&path_var)),
            "a bare name resolves on the provided PATH"
        );
        let empty = std::env::join_paths(std::iter::empty::<&std::path::Path>()).unwrap();
        assert!(
            !claude_bin_resolves("claude", Some(&empty)),
            "a bare name with no matching dir refuses"
        );
        assert!(!claude_bin_resolves("claude", None));
    }
}
