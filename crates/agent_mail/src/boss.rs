//! The boss (plan 056): the watchdog's hourly housekeeping lane.
//!
//! The watchdog's stalled rule deliberately skips a chain that ended with a
//! finished summary, and its idle rule compares rigs against queued jobs, not
//! repo queues — so "ordinary queue unclaimed while the rig is quiet" and
//! "a managed chain stopped over exactly such a queue" are nobody's job. The
//! boss adds those two rules plus stale-mail pickup, reusing the watchdog's
//! incident machinery (fingerprints, `min_ticks`, cooldown, owner escalation).
//! Everything is deterministic and 0-token: the action is a direct
//! `*@rig` mail with a bounded housekeeping contract, not an LLM digest.

use crate::rig::{OWNER_INBOX, RigProbe};
use crate::session_record::{SessionLiveness, WakeOwner};
use crate::watch::{Incident, open_item};
use crate::{MailMode, Mailroom, validate_name};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// Boss incidents must persist this many watchdog ticks (10 min each, ~1 h)
/// before the boss acts, so a queue being drained right now never fires.
pub const BOSS_MIN_TICKS: u32 = 6;
/// A thread-end marker is hard evidence of the stop, so few ticks are needed
/// — but a marker is only kept for [`THREAD_END_WINDOW`], and 6 ticks
/// (~55 min) would often outlive it.
pub const BOSS_STOP_TICKS: u32 = 2;
/// Mail rots faster than queues: fewer ticks for the unread-mail rule.
pub const BOSS_MAIL_TICKS: u32 = 3;
/// Thread-end markers older than this no longer count as false stops.
pub const THREAD_END_WINDOW: Duration = Duration::from_secs(60 * 60);
/// Mail pending past this grace is stale: delivery and the delivery-time
/// thread resume have both had their chance.
pub const MAIL_GRACE: Duration = Duration::from_secs(30 * 60);
/// Extra grace for fyi-mode mail. fyi is sent with "no reply expected; read
/// at the next natural turn boundary", so a sleeping lane is normal for
/// hours — the incident only fires when the boundary is genuinely never
/// coming (dead session). 6× the actionable grace ≈ 3 hours.
pub const FYI_MAIL_EXTRA_GRACE: Duration = Duration::from_secs(30 * 60 * 6);
/// The housekeeping run's budget: at most this many checklist units, then a
/// normal summary. Housekeeping is endless; runs are not.
pub const BOSS_BUDGET_UNITS: usize = 5;
/// Marker files older than this are pruned on the next scan.
const THREAD_END_RETENTION: Duration = Duration::from_secs(2 * 60 * 60);
/// The orchestrator sink inbox is the designated dead-letter office (issue
/// 062): replies to boss wakes die there by design and no reader claims
/// them, so archived wake replies age out instead of accumulating forever.
const ORCHESTRATOR_INBOX_RETENTION: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// Inbox names one unread-mail incident lists before "(+N more)".
const STALE_MAIL_NAMES_SHOWN: usize = 5;

/// `stop_keyword_outcome` classified the stop as a plan-031 terminal
/// (all-deferred) stop — the class that can hide an ordinary queue.
pub const END_TERMINAL: &str = "stop-keyword-terminal";
/// A plain keyword stop after its one housekeeping pass — legitimate.
pub const END_FINAL: &str = "stop-keyword";
/// The keyword stop honored after its corrective round — legitimate.
pub const END_REPEATED: &str = "stop-keyword-repeated";
/// An armed wake parked the turn and its Summary was terminal — the thread
/// is waiting on its wake with nothing else open.
pub const END_WAKE_TERMINAL: &str = "wake-armed-terminal";
/// An armed wake parked a turn that ended without a Summary.
pub const END_WAKE_UNSUMMARIZED: &str = "wake-armed-no-summary";
/// The box was at its continuation cap (issue 124), so an automatic stop
/// parked instead of continuing. Its open work is re-queued to the boss,
/// which re-fires it once the census drops under the cap.
pub const END_FLEET_CAP: &str = "fleet-at-continuation-cap";
/// The stop came back without a `## Summary` even after its one re-prompt
/// (issue 117): nothing to resume from, so the boss re-fires the open work.
pub const END_NO_SUMMARY: &str = "stopped-without-summary";

/// How a managed chain stopped, recorded by auto_prompt for false-stop
/// forensics.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThreadEnd {
    pub session: String,
    pub rig: String,
    #[serde(default)]
    pub cwd: String,
    pub ended_by: String,
    pub had_summary: bool,
    /// Unix millis.
    pub at: i64,
}

fn thread_ends_dir(mailroom: &Mailroom) -> PathBuf {
    mailroom.home().join("watch").join("thread_ends")
}

/// Records how a managed chain stopped so the boss can detect false stops.
/// Telemetry on the decide path: resolves the mailroom from the environment
/// and never fails the caller. Tests use [`record_stop`] with an explicit
/// mailroom instead.
pub fn note_stop(session_id: &str, cwd: Option<&str>, ended_by: &str, had_summary: bool) {
    if let Ok(mailroom) = Mailroom::from_env() {
        record_stop(&mailroom, session_id, cwd, ended_by, had_summary);
        prune_orchestrator_inbox(&mailroom);
    }
}

/// [`note_stop`] with an explicit mailroom, so tests need no env mutation.
pub fn record_stop(
    mailroom: &Mailroom,
    session_id: &str,
    cwd: Option<&str>,
    ended_by: &str,
    had_summary: bool,
) {
    let Ok(session) = validate_name(session_id) else {
        return;
    };
    let end = ThreadEnd {
        session: session.to_string(),
        rig: mailroom
            .rigs()
            .map(|rigs| rigs.self_rig)
            .unwrap_or_default(),
        cwd: cwd.unwrap_or_default().to_string(),
        ended_by: ended_by.to_string(),
        had_summary,
        at: chrono::Utc::now().timestamp_millis(),
    };
    let dir = thread_ends_dir(mailroom);
    if fs::create_dir_all(&dir).is_ok()
        && let Ok(bytes) = serde_json::to_vec(&end)
    {
        fs::write(dir.join(format!("{session}.json")), bytes).ok();
    }
    prune_thread_ends(mailroom);
}

fn prune_thread_ends(mailroom: &Mailroom) {
    let cutoff = chrono::Utc::now().timestamp_millis()
        - chrono::Duration::from_std(THREAD_END_RETENTION)
            .unwrap_or_default()
            .num_milliseconds();
    let Ok(entries) = fs::read_dir(thread_ends_dir(mailroom)) else {
        return;
    };
    for entry in entries.flatten() {
        let fresh = fs::read(entry.path())
            .ok()
            .and_then(|bytes| serde_json::from_slice::<ThreadEnd>(&bytes).ok())
            .is_some_and(|end| end.at >= cutoff);
        if !fresh {
            fs::remove_file(entry.path()).ok();
        }
    }
}

/// TTL-prune the orchestrator sink inbox (issue 062): envelopes older than
/// [`ORCHESTRATOR_INBOX_RETENTION`] are deleted from `new/` (the sink has no
/// reader, so nothing there is ever claimed). Only the sink inbox is
/// touched — every other inbox is somebody's correspondence.
fn prune_orchestrator_inbox(mailroom: &Mailroom) {
    let inbox = mailroom.inbox(crate::watch::ORCHESTRATOR_INBOX).join("new");
    let cutoff = chrono::Utc::now()
        - chrono::Duration::from_std(ORCHESTRATOR_INBOX_RETENTION).unwrap_or_default();
    let Ok(entries) = fs::read_dir(&inbox) else {
        return;
    };
    for entry in entries.flatten() {
        let stale = fs::read(entry.path())
            .ok()
            .and_then(|bytes| serde_json::from_slice::<crate::Envelope>(&bytes).ok())
            .map(|envelope| envelope.deliver_at.unwrap_or(envelope.sent_at))
            .and_then(|at| chrono::DateTime::parse_from_rfc3339(&at).ok())
            .is_none_or(|readable| readable.with_timezone(&chrono::Utc) < cutoff);
        if stale {
            fs::remove_file(entry.path()).ok();
        }
    }
}

/// Fresh thread-end markers, newest first.
pub fn recent_thread_ends(
    mailroom: &Mailroom,
    now: chrono::DateTime<chrono::Utc>,
    window: Duration,
) -> Vec<ThreadEnd> {
    let cutoff = now.timestamp_millis()
        - chrono::Duration::from_std(window)
            .unwrap_or_default()
            .num_milliseconds();
    let Ok(entries) = fs::read_dir(thread_ends_dir(mailroom)) else {
        return Vec::new();
    };
    let mut ends: Vec<ThreadEnd> = entries
        .flatten()
        .filter_map(|entry| {
            fs::read(entry.path())
                .ok()
                .and_then(|bytes| serde_json::from_slice::<ThreadEnd>(&bytes).ok())
        })
        .filter(|end| end.at >= cutoff)
        .collect();
    ends.sort_by_key(|end| std::cmp::Reverse(end.at));
    ends
}

/// Only the terminal/all-deferred stop hides work from the worker by design;
/// the final and repeated stops ran (or had) their housekeeping pass. A
/// cap-parked stop left its work open on purpose and needs the re-fire, and
/// a stop without a Summary left no record of what remains.
pub fn is_false_stop(end: &ThreadEnd) -> bool {
    end.ended_by == END_TERMINAL || end.ended_by == END_FLEET_CAP || end.ended_by == END_NO_SUMMARY
}

/// The fleet's queue repos (`~/git/<repo>` everywhere, `E:\git` on Windows).
pub fn tracked_repo(name: &str) -> bool {
    name.starts_with("riir-") || name.starts_with("seal-") || name == "katgpt-rs"
}

/// The tracked repo a workspace root points into: its last component.
fn cwd_repo_name(cwd: &str) -> Option<String> {
    let normalized = cwd.replace('\\', "/");
    let name = normalized.trim_end_matches('/').rsplit('/').next()?;
    tracked_repo(name).then(|| name.to_string())
}

/// One open, unclaimed `- [ ]` item from a repo's `.plans`/`.issues`.
#[derive(Debug, Clone)]
pub struct OpenWork {
    pub repo: String,
    /// The `.plans`/`.issues` folder the item came from.
    pub folder: String,
    pub file: String,
    pub item: String,
    pub modified: std::time::SystemTime,
}

/// sprint!326 T12: how often the scanner refreshes a repo's origin view.
/// The watchdog tick is ~10 min, so a per-repo throttle at the same cadence
/// costs nothing on the boss lane and caps any hotter caller.
const ORIGIN_REFRESH_EVERY: Duration = Duration::from_secs(600);
/// One repo's fetch may stall this long before it is KILLED and the scan
/// proceeds without it (the scanner then reads whatever the last fetch left
/// — never blind). Issue 111: the old 10 s bound only abandoned the waiter,
/// so the fetch ran on; a killed fetch never completes, hence the wider
/// bound for slow links.
const ORIGIN_FETCH_TIMEOUT: Duration = Duration::from_secs(30);
/// One `git show origin/develop:<file>` may take this long. Issue 111: a
/// 1,647-pack clone answered each read in ~18 s and a tick of dozens of reads
/// crawled for 17+ minutes; a read past this marks the repo slow and the rest
/// of its reads fall back to the working tree until [`ORIGIN_REFRESH_EVERY`].
const ORIGIN_READ_TIMEOUT: Duration = Duration::from_secs(5);

/// Repos whose origin reads timed out, and when (see [`ORIGIN_READ_TIMEOUT`]).
static ORIGIN_SLOW_SINCE: OnceLock<std::sync::Mutex<BTreeMap<std::path::PathBuf, Instant>>> =
    OnceLock::new();

/// Per-repo last-refresh stamps for [`refresh_origins`] (process-lifetime;
/// the scanner is the only writer and a lost stamp only costs a re-fetch).
static ORIGIN_REFRESHED_AT: OnceLock<std::sync::Mutex<BTreeMap<String, Instant>>> = OnceLock::new();

/// sprint!326 T12, fetch-before-read: the tick scan re-fired items that
/// origin had already closed (katgpt-rs i1210 ×25, riir-infer bench nudges,
/// seal-remake 216, sprint!075 — all closed on origin while the LOCAL clones
/// the scanner read still carried them open). Refresh each repo's
/// `origin/develop` before the scan reads it. Best-effort and bounded: all
/// repos fetch in parallel, each bounded by [`ORIGIN_FETCH_TIMEOUT`], and a
/// failed or stalled fetch leaves the local state readable — the scan
/// degrades to the pre-T12 behavior, never blind. Recent refreshes are
/// reused ([`ORIGIN_REFRESH_EVERY`]).
fn refresh_origins(repos: &[PathBuf]) {
    // Unit tests must stay hermetic: no network, no 26-repo fetch round.
    // [`origin_texts`] skips its read in tests too, so fixtures read the
    // working tree.
    if cfg!(test) {
        return;
    }
    let stamps = ORIGIN_REFRESHED_AT.get_or_init(|| std::sync::Mutex::new(BTreeMap::new()));
    let due: Vec<PathBuf> = {
        let stamps = stamps
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        repos
            .iter()
            .filter(|path| {
                stamps
                    .get(&path.to_string_lossy().into_owned())
                    .is_none_or(|at| at.elapsed() >= ORIGIN_REFRESH_EVERY)
                    && !fetched_recently(path)
            })
            .cloned()
            .collect()
    };
    if due.is_empty() {
        return;
    }
    // Each fetch is killed (with its helpers) at the deadline: an abandoned
    // fetch outlives the tick and piles up (issue 111).
    std::thread::scope(|scope| {
        for path in &due {
            scope.spawn(move || {
                if let Err(error) = crate::bounded::git(
                    path,
                    &["fetch", "--quiet", "origin", "develop"],
                    ORIGIN_FETCH_TIMEOUT,
                ) {
                    eprintln!("[boss] origin refresh: {error:#}");
                }
            });
        }
    });
    stamps
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .extend(
            due.iter()
                .map(|path| (path.to_string_lossy().into_owned(), Instant::now())),
        );
}

/// Whether any fetch (this process, another CLI run, an agent's `git fetch`)
/// touched `FETCH_HEAD` within [`ORIGIN_REFRESH_EVERY`]. The in-process
/// stamps alone made every short-lived `agent-mail rig status` refetch all
/// tracked repos (issue 126).
fn fetched_recently(repo_path: &Path) -> bool {
    fs::metadata(repo_path.join(".git").join("FETCH_HEAD"))
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|age| age < ORIGIN_REFRESH_EVERY)
}

/// sprint!326 T12: the `.plans`/`.issues` files' text as ORIGIN carries it —
/// a stale working tree must not read as truth. One `git cat-file --batch`
/// per repo answers every file (issue 126: a `git show` per file made the
/// fleet-cache scan take ~90 s across the tracked repos). A file missing from
/// the map (local-only file, no origin ref, a fixture without git, a slow
/// repo) falls back to the working tree at the call site: the pre-T12
/// behavior, so the scan never goes blind.
fn origin_texts(repo_path: &Path, relatives: &[String]) -> BTreeMap<String, String> {
    // A fixture (no .git) and a test process both skip the git machinery:
    // a fixture has nothing to read from origin anyway.
    if cfg!(test) || relatives.is_empty() || !repo_path.join(".git").exists() {
        return BTreeMap::new();
    }
    let slow = ORIGIN_SLOW_SINCE.get_or_init(|| std::sync::Mutex::new(BTreeMap::new()));
    let is_slow = slow
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(repo_path)
        .is_some_and(|since| since.elapsed() < ORIGIN_REFRESH_EVERY);
    if is_slow {
        return BTreeMap::new();
    }
    let input: String = relatives
        .iter()
        .map(|relative| format!("origin/develop:{relative}\n"))
        .collect();
    let output = crate::bounded::output_with_input(
        crate::command("git")
            .arg("-C")
            .arg(repo_path)
            .args(["cat-file", "--batch"]),
        input.into_bytes(),
        ORIGIN_READ_TIMEOUT,
    );
    match output {
        Ok(output) if output.status.success() => parse_cat_file_batch(&output.stdout, relatives),
        Ok(_) => BTreeMap::new(),
        Err(error) => {
            eprintln!(
                "[boss] origin read in {} gave up ({error}); its reads use the working tree for {} min",
                repo_path.display(),
                ORIGIN_REFRESH_EVERY.as_secs() / 60
            );
            slow.lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(repo_path.to_path_buf(), Instant::now());
            BTreeMap::new()
        }
    }
}

/// Splits `git cat-file --batch` output — per input line either
/// `<oid> <type> <size>\n<size bytes>\n` or `<object> missing\n` (or
/// `ambiguous`) — into `relative → text`, in input order. Malformed output
/// stops the parse; whatever parsed so far is kept.
fn parse_cat_file_batch(stdout: &[u8], relatives: &[String]) -> BTreeMap<String, String> {
    let mut texts = BTreeMap::new();
    let mut rest = stdout;
    for relative in relatives {
        let Some(newline) = rest.iter().position(|byte| *byte == b'\n') else {
            break;
        };
        let header = String::from_utf8_lossy(&rest[..newline]);
        rest = &rest[newline + 1..];
        let mut fields = header.split(' ');
        let (Some(_oid), Some(kind), Some(size)) = (fields.next(), fields.next(), fields.next())
        else {
            // `<object> missing` / `<object> ambiguous`: no body follows.
            continue;
        };
        let Ok(size) = size.parse::<usize>() else {
            break;
        };
        let Some(body) = rest.get(..size) else {
            break;
        };
        if kind == "blob" {
            texts.insert(relative.clone(), String::from_utf8_lossy(body).into_owned());
        }
        rest = rest.get(size + 1..).unwrap_or_default();
    }
    texts
}

/// Open, unclaimed work across the fleet's repos, newest file first. No cap —
/// `backlog` and the boss rules each consume this at their own width.
///
/// sprint!326 T12: the text of every file is read as ORIGIN carries it
/// ([`refresh_origins`] + [`origin_texts`]) — the tick scan must not
/// re-fire what origin already closed because a local clone is stale.
pub fn scan_open_work(
    roots: &[PathBuf],
    now: chrono::DateTime<chrono::Utc>,
    exclude_repos: &BTreeSet<String>,
) -> Vec<OpenWork> {
    let mut found: Vec<OpenWork> = Vec::new();
    for root in roots {
        let Ok(repos) = fs::read_dir(root) else {
            continue;
        };
        let mut scanned: Vec<(String, PathBuf)> = Vec::new();
        for repo in repos.flatten() {
            let Some(repo_name) = repo.file_name().to_str().map(str::to_string) else {
                continue;
            };
            if !tracked_repo(&repo_name) || exclude_repos.contains(&repo_name) {
                continue;
            }
            // A workspace root carries non-repo FILES that share the tracked
            // name prefix (`E:\git\riir-train-sync.cmd`, stray `*.db`): a
            // fetch spawned into a file's path fails loud every tick, and the
            // 4090's roots grew several (issue 111 probe noise). Fixtures
            // (test repos without `.git`) stay directories, so a dir check
            // only — never a `.git` requirement here.
            if !repo.path().is_dir() {
                continue;
            }
            scanned.push((repo_name, repo.path()));
        }
        refresh_origins(
            &scanned
                .iter()
                .map(|(_, path)| path.clone())
                .collect::<Vec<_>>(),
        );
        for (repo_name, repo_path) in scanned {
            let mut files: Vec<(&'static str, fs::DirEntry, String)> = Vec::new();
            for folder in [".plans", ".issues"] {
                let Ok(entries) = fs::read_dir(repo_path.join(folder)) else {
                    continue;
                };
                for file in entries.flatten() {
                    if file
                        .path()
                        .extension()
                        .is_none_or(|extension| extension != "md")
                    {
                        continue;
                    }
                    let relative = format!("{folder}/{}", file.file_name().to_string_lossy());
                    files.push((folder, file, relative));
                }
            }
            let relatives: Vec<String> = files
                .iter()
                .map(|(_, _, relative)| relative.clone())
                .collect();
            let mut origin = origin_texts(&repo_path, &relatives);
            for (folder, file, relative) in files {
                let Some(text) = origin
                    .remove(&relative)
                    .or_else(|| fs::read_to_string(file.path()).ok())
                else {
                    continue;
                };
                let Some(item) = open_item(&text, now) else {
                    continue;
                };
                let modified = file
                    .metadata()
                    .and_then(|metadata| metadata.modified())
                    .unwrap_or(std::time::UNIX_EPOCH);
                found.push(OpenWork {
                    repo: repo_name.clone(),
                    folder: folder.to_string(),
                    file: file.file_name().to_string_lossy().into_owned(),
                    item,
                    modified,
                });
            }
        }
    }
    found.sort_by_key(|work| std::cmp::Reverse(work.modified));
    found
}

/// Actionable item count per repo, for the fleet cache that feeds worker
/// context. The boss rules consume the full [`OpenWork`] list instead.
pub fn actionable_issue_counts(
    roots: &[PathBuf],
    now: chrono::DateTime<chrono::Utc>,
    exclude_repos: &BTreeSet<String>,
) -> BTreeMap<String, usize> {
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for work in scan_open_work(roots, now, exclude_repos) {
        *counts.entry(work.repo).or_default() += 1;
    }
    counts
}

/// An inbox holding pending mail whose addressee is not live anywhere.
#[derive(Debug, Clone, PartialEq)]
pub struct StaleMail {
    pub inbox: String,
    pub pending: usize,
    /// Age of the oldest pending message, in minutes.
    pub oldest_age_min: i64,
}

/// Inboxes the boss never re-routes: the wildcard/watering holes, the
/// managed-job mailbox, and the Claude-waiter `watch-*` inboxes (hundreds on
/// a long-lived rig, stale by design).
pub fn is_system_inbox(name: &str) -> bool {
    name.starts_with('_') || name == "jobs" || name.starts_with("watch-")
}

/// Pending mail past `grace` in inboxes whose addressee is not live on any
/// rig: the poller only claims live sessions and the delivery-time thread
/// resume already ran, so this mail is stuck. Excluded: system inboxes, the
/// owner's inbox, the local OS user's inbox, configured no-go inboxes
/// (reply sinks and misaddressed placeholders), every live agent's
/// inbox, and self-addressed scheduled wake mail (an inbox's own alarm
/// clocks — after they fire, "the owner hasn't woken yet" is a normal state
/// for hours, and draining one destroys the checkpoint it carries) — unless
/// `wake_sessions` shows the session that owns the inbox is dead (issue 096
/// A(ii) item 7): then nobody will ever read the alarm, and it ages like any
/// other mail. A live owner or no session record keeps the exclusion (the
/// relaunch pass reports a missing record). Scheduled mail ages from
/// `deliver_at` — it was not readable before then. Newest-oldest first.
pub fn stale_mail(
    mailroom: &Mailroom,
    now: chrono::DateTime<chrono::Utc>,
    grace: Duration,
    live_names: &BTreeSet<String>,
    exclude_inboxes: &BTreeSet<String>,
    wake_sessions: Option<&SessionLiveness<'_>>,
) -> Vec<StaleMail> {
    let local_user = std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_default();
    let mut found = Vec::new();
    for name in mailroom.pending_names() {
        if is_system_inbox(&name)
            || name == OWNER_INBOX
            || name == local_user
            || exclude_inboxes.contains(&name)
            || live_names.contains(&name)
        {
            continue;
        }
        let envelopes = mailroom.peek(std::slice::from_ref(&name));
        let owner_dead = std::cell::OnceCell::new();
        let oldest = envelopes
            .iter()
            // A self-addressed scheduled mail is the inbox owner's own alarm
            // clock, not incoming correspondence: never age it into an
            // incident while its owner can still wake to it.
            .filter(|envelope| {
                !(envelope.from == envelope.to && envelope.deliver_at.is_some())
                    || *owner_dead.get_or_init(|| {
                        wake_sessions.is_some_and(|sessions| {
                            matches!(sessions.wake_owner(&name, now), WakeOwner::Dead(_))
                        })
                    })
            })
            // fyi mail is sent with "no reply expected; read at the next
            // natural turn boundary" — a sleeping lane is normal for hours,
            // so it gets a longer grace than actionable mail.
            .filter(|envelope| {
                let age_grace = if envelope.mode == MailMode::Fyi {
                    grace + FYI_MAIL_EXTRA_GRACE
                } else {
                    grace
                };
                let readable = chrono::DateTime::parse_from_rfc3339(
                    envelope.deliver_at.as_deref().unwrap_or(&envelope.sent_at),
                );
                match readable {
                    Ok(readable) => {
                        let age = now.signed_duration_since(readable.with_timezone(&chrono::Utc));
                        age.num_seconds() >= age_grace.as_secs() as i64
                    }
                    Err(_) => true,
                }
            })
            .filter_map(|envelope| {
                chrono::DateTime::parse_from_rfc3339(
                    envelope.deliver_at.as_deref().unwrap_or(&envelope.sent_at),
                )
                .ok()
            })
            .map(|readable| now.signed_duration_since(readable.with_timezone(&chrono::Utc)))
            .max();
        let Some(age) = oldest else {
            continue;
        };
        if age.num_seconds() < grace.as_secs() as i64 {
            continue;
        }
        found.push(StaleMail {
            inbox: name,
            pending: envelopes.len(),
            oldest_age_min: age.num_minutes(),
        });
    }
    found.sort_by_key(|mail| std::cmp::Reverse(mail.oldest_age_min));
    found
}

/// Where the boss can act today: a QUIET rig that accepts jobs (m3 takes none)
/// and has a live agent. Without the last condition an agentless rig that is
/// always quiet wins every time and its `*@rig` wakes are never claimed.
/// Lowest name wins, so the choice is deterministic.
pub(crate) fn wake_target<'a>(
    probes: impl Iterator<Item = (&'a str, &'a RigProbe)>,
    rigs: &crate::Rigs,
) -> Option<String> {
    probes
        .filter(|(name, probe)| {
            probe.quiet
                && probe.live_agent.unwrap_or(!probe.agents.is_empty())
                && rigs.rigs.get(*name).is_none_or(|rig| rig.accepts_jobs)
        })
        .map(|(name, _)| name.to_string())
        .min()
}

/// The boss rules (plan 056). Pure over the fleet snapshot, the open-work
/// scan, the thread-end markers and the stale-mail scan, so every rule is
/// unit-testable without a fleet.
pub fn detect<'a>(
    online: &[(&'a str, &'a RigProbe)],
    rigs: &crate::Rigs,
    open_work: &[OpenWork],
    thread_ends: &[ThreadEnd],
    stale_mail: &[StaleMail],
    now: chrono::DateTime<chrono::Utc>,
    local_live_agents: bool,
) -> Vec<Incident> {
    let mut incidents = Vec::new();
    let quiet_target = wake_target(online.iter().copied(), rigs);

    let mut by_repo: BTreeMap<&str, Vec<&OpenWork>> = BTreeMap::new();
    for work in open_work {
        by_repo.entry(work.repo.as_str()).or_default().push(work);
    }

    // Claim-scoped occupancy (issue 064, verdict-approved): a live agent or
    // busy contender suppresses only the files under its own LIVE lease, and
    // those are already excluded by `open_item` — so presence in the repo
    // silences nothing here. The old repo-granular rule let one lane working
    // leases on two files mute the whole repo while sibling files sat
    // expired or unclaimed (the 2026-11-14 riir-ai zombie-claim incident).
    // Double-booking is covered by the push-first claim law in both
    // housekeeping contracts; a just-expired lease gets a 60-min renewal
    // grace in `open_item`.

    if let Some(target) = quiet_target.as_deref() {
        // A false stop is the more specific evidence for its repo; the plain
        // queue rule must not double-fire for the same work.
        let window_ms = chrono::Duration::from_std(THREAD_END_WINDOW)
            .unwrap_or_default()
            .num_milliseconds();
        let mut false_stops: Vec<Incident> = Vec::new();
        let mut false_stopped_repos: BTreeSet<String> = BTreeSet::new();
        for end in thread_ends {
            if !is_false_stop(end) || now.timestamp_millis() - end.at > window_ms {
                continue;
            }
            let Some(repo) = cwd_repo_name(&end.cwd) else {
                continue;
            };
            let Some(works) = by_repo.get(repo.as_str()) else {
                continue;
            };
            false_stopped_repos.insert(repo.clone());
            false_stops.push(Incident {
                fingerprint: format!("boss:false-stop:{}", end.session),
                detail: format!(
                    "session {} on {} ended `{}` while {repo} still holds {} actionable item(s) — \
                     the terminal stop hid the ordinary queue; wake a free agent with the boss \
                     housekeeping contract",
                    end.session,
                    end.rig,
                    end.ended_by,
                    works.len(),
                ),
                min_ticks: BOSS_STOP_TICKS,
                reset_key: None,
            });
        }

        for (repo, works) in &by_repo {
            if false_stopped_repos.contains(*repo) {
                continue;
            }
            let examples = works
                .iter()
                .take(3)
                .map(|work| format!("{}/{}/{}", work.repo, work.folder, work.file))
                .collect::<Vec<_>>()
                .join(", ");
            incidents.push(Incident {
                fingerprint: format!("boss:queue:{repo}"),
                detail: format!(
                    "{repo} holds {} actionable item(s) ({examples}); \
                     wake a free agent on {target} with the boss housekeeping contract",
                    works.len(),
                ),
                min_ticks: BOSS_MIN_TICKS,
                reset_key: Some(work_set_key(works)),
            });
        }
        incidents.extend(false_stops);
    }

    // Issue 109: a starved queue (nothing managed running, the rig not quiet,
    // jobs above the backfill cap waiting on contenders) persisting past the
    // boss window. A housekeeping agent on that rig cannot move foreign
    // contenders; the submitters can wait, move or resubmit — so the
    // delivery mails each starved job's `notify` address, not `*@rig`.
    for (rig, probe) in online {
        let Some(reason) = probe.starvation.as_deref() else {
            continue;
        };
        if probe.quiet || !probe.running.is_empty() {
            continue;
        }
        let starved = starved_jobs(probe);
        if starved.is_empty() {
            continue;
        }
        let contenders = probe
            .contenders
            .iter()
            .take(STARVED_CONTENDERS_SHOWN)
            .map(|contender| match contender.cwd.as_deref() {
                Some(cwd) => format!("{} ({cwd})", contender.name),
                None => contender.name.clone(),
            })
            .collect::<Vec<_>>()
            .join(", ");
        let jobs = starved
            .iter()
            .map(|job| format!("{} \"{}\"", job.id, job.title.as_deref().unwrap_or("?")))
            .collect::<Vec<_>>()
            .join(", ");
        let mut ids: Vec<&str> = starved.iter().map(|job| job.id.as_str()).collect();
        ids.sort_unstable();
        incidents.push(Incident {
            fingerprint: format!("boss:starved:{rig}"),
            detail: format!(
                "{rig} queue starved: {reason}; contenders: {}; starved jobs: {jobs}. \
                 Options: wait for the contenders to leave, `agent-mail rig move {rig} <id> <quiet rig>` \
                 (or `auto`), or cancel and resubmit with a ≤{}m estimate if the work allows",
                if contenders.is_empty() { "(none named)".to_string() } else { contenders },
                crate::jobs::BACKFILL_MAX_EST_SECS / 60,
            ),
            min_ticks: BOSS_MIN_TICKS,
            reset_key: Some(format!("{}:{}", ids.len(), ids.join(","))),
        });
    }

    // Owner decree 2026-12-09: a queued job estimated above two hours is
    // low priority — the boss re-tiers it to the days tier (`rig set --est
    // 24h`, in place, never cancel) so sub-two-hour work always precedes it.
    // Running jobs are never touched (forward-only); urgent jobs carry a
    // human-approved tier jump and keep it.
    for (rig, probe) in online {
        let low = low_priority_jobs(probe);
        if low.is_empty() {
            continue;
        }
        let listed = low
            .iter()
            .take(BOSS_LOW_PRIORITY_SHOWN)
            .map(|job| {
                format!(
                    "{} \"{}\" (est {}h)",
                    job.id,
                    job.title.as_deref().unwrap_or("?"),
                    job.est_secs.unwrap_or(0) / 3600,
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        let hidden = low.len().saturating_sub(BOSS_LOW_PRIORITY_SHOWN);
        let more = if hidden > 0 {
            format!(" (+{hidden} more — the incident refires for them)")
        } else {
            String::new()
        };
        let commands = low
            .iter()
            .take(BOSS_LOW_PRIORITY_SHOWN)
            .map(|job| format!("agent-mail rig set {rig} {} --est 24h", job.id))
            .collect::<Vec<_>>()
            .join(" ; ");
        let mut ids: Vec<&str> = low.iter().map(|job| job.id.as_str()).collect();
        ids.sort_unstable();
        incidents.push(Incident {
            fingerprint: format!("boss:low-priority:{rig}"),
            detail: format!(
                "{rig} queue holds {} queued job(s) estimated above {}h: {listed}{more}. \
                 Owner decree — >2h is low priority; re-tier IN PLACE (never cancel, running \
                 jobs untouched) by running exactly: {commands}",
                low.len(),
                BOSS_LOW_PRIORITY_EST_SECS / 3600,
            ),
            min_ticks: BOSS_LOW_PRIORITY_TICKS,
            reset_key: Some(format!("{}:{}", ids.len(), ids.join(","))),
        });
    }

    // 2026-12-18 bmo: an isolated seat ran 53 min past its REAL 4h estimate
    // (labelled "3d" by the low-priority demote) at ~0% CPU — every leg had
    // failed at start — while two jobs waited behind the frozen box. The
    // seat's timeout is the backstop; this is the earlier, judged signal:
    // a woken agent reads the log and cancels only on dead-run evidence.
    for (rig, probe) in online {
        let overrun = overrun_isolated_jobs(probe);
        if overrun.is_empty() {
            continue;
        }
        let listed = overrun
            .iter()
            .map(|job| {
                format!(
                    "{} \"{}\" ({} min, real est {}, for {})",
                    job.id,
                    job.title.as_deref().unwrap_or("?"),
                    job.minutes.unwrap_or(0),
                    job.honest_est_secs()
                        .map(crate::jobs::format_secs)
                        .unwrap_or_else(|| "-".into()),
                    job.notify.as_deref().unwrap_or("-"),
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        let mut ids: Vec<&str> = overrun.iter().map(|job| job.id.as_str()).collect();
        ids.sort_unstable();
        incidents.push(Incident {
            fingerprint: format!("boss:overrun:{rig}"),
            detail: format!(
                "{rig} is frozen by isolated seat(s) past their real estimate with {} job(s) \
                 queued behind: {listed}. Read `agent-mail rig log {rig} <id>`: if the run \
                 is dead (failed legs, no progress, waiting on a peer nobody booked), cancel \
                 with `agent-mail rig cancel {rig} <id> --as boss` and mail the owner the \
                 evidence; if it is progressing, mail the owner to `rig set --est` honestly",
                probe.queued.len(),
            ),
            min_ticks: BOSS_MIN_TICKS,
            reset_key: Some(format!("{}:{}", ids.len(), ids.join(","))),
        });
    }

    // Stale mail with a live Zed somewhere is the boss's to handle; with no
    // Zed at all, the rig's `zed-wake` job owns it.
    if local_live_agents && !stale_mail.is_empty() {
        let shown = stale_mail
            .iter()
            .take(STALE_MAIL_NAMES_SHOWN)
            .map(|mail| {
                format!(
                    "{} ×{} ({} min)",
                    mail.inbox, mail.pending, mail.oldest_age_min
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        let hidden = stale_mail.len().saturating_sub(STALE_MAIL_NAMES_SHOWN);
        incidents.push(Incident {
            fingerprint: "boss:unread-mail".into(),
            detail: format!(
                "{} inbox(es) hold pending mail past the grace with no live addressee: \
                 {shown}{}; wake a free agent to read, answer or re-route it",
                stale_mail.len(),
                if hidden > 0 {
                    format!(" (+{hidden} more)")
                } else {
                    String::new()
                },
            ),
            min_ticks: BOSS_MAIL_TICKS,
            reset_key: None,
        });
    }

    incidents
}

/// Identity of the open-item set: when items resolve or new ones land, the
/// changed key starts a fresh wake cycle instead of waiting out the cooldown.
fn work_set_key(works: &[&OpenWork]) -> String {
    let mut names: Vec<&str> = works.iter().map(|work| work.file.as_str()).collect();
    names.sort_unstable();
    format!("{}:{}", works.len(), names.join(","))
}

/// Contenders named in a `boss:starved:` detail; the rest are noise.
const STARVED_CONTENDERS_SHOWN: usize = 3;

/// The queued jobs a not-quiet, managed-idle rig cannot start (issue 109).
/// Post-isolation-flip, only an isolated exclusive (or a shared job queued
/// behind one — the drain) starves; the walk state mirrors
/// `starvation_reason`.
pub fn starved_jobs(probe: &RigProbe) -> Vec<&crate::jobs::JobLine> {
    let mut isolated_ahead = false;
    probe
        .queued
        .iter()
        .filter(|job| {
            if job.lane.as_deref() == Some("Exclusive") && job.isolated == Some(true) {
                isolated_ahead = true;
            }
            crate::jobs::starves_while_not_quiet(job, isolated_ahead)
        })
        .collect()
}

/// Running ISOLATED seats past their honest estimate while work queues
/// behind them — an isolated seat freezes the whole box, so its overrun
/// costs every queued job. Lending seats and an empty queue never fire.
pub fn overrun_isolated_jobs(probe: &RigProbe) -> Vec<&crate::jobs::JobLine> {
    if probe.queued.is_empty() {
        return Vec::new();
    }
    probe
        .running
        .iter()
        .filter(|job| {
            job.lane.as_deref() == Some("Exclusive") && job.isolated == Some(true) && job.overran()
        })
        .collect()
}

/// Owner decree 2026-12-09 (fleet queue law): any QUEUED job estimated above
/// two hours is LOW PRIORITY — the boss re-tiers it to the days tier in place
/// so sub-two-hour work always runs first. `rig set` rewrites the estimate
/// without cancelling, so ids, keys and notify targets survive; urgent jobs
/// (human-approved tier jumps) and already-days-tier jobs are not touched.
/// Running jobs are past admission and out of reach by design.
pub const BOSS_LOW_PRIORITY_EST_SECS: u64 = 2 * 60 * 60;
/// The re-tier target estimate: exactly [`crate::jobs::TIER_DAYS_SECS`], so
/// the job lands in the days tier (the bottom) and leaves this rule's
/// candidate set — one re-tier per job, not a recurring one.
pub const BOSS_LOW_PRIORITY_TARGET_EST_SECS: u64 = crate::jobs::TIER_DAYS_SECS;
/// Mechanical, reversible action — two ticks (~20 min) is enough.
pub const BOSS_LOW_PRIORITY_TICKS: u32 = 2;
/// Jobs (and commands) named per incident before the "+N more" suffix.
const BOSS_LOW_PRIORITY_SHOWN: usize = 5;

/// The queued hours-tier jobs the low-priority decree demotes (owner decree
/// 2026-12-09): not urgent, estimated strictly above
/// [`BOSS_LOW_PRIORITY_EST_SECS`], not already days-tier.
pub fn low_priority_jobs(probe: &RigProbe) -> Vec<&crate::jobs::JobLine> {
    probe
        .queued
        .iter()
        .filter(|job| {
            !job.urgent
                && job.est_secs.is_some_and(|secs| {
                    secs > BOSS_LOW_PRIORITY_EST_SECS && secs < BOSS_LOW_PRIORITY_TARGET_EST_SECS
                })
        })
        .collect()
}

/// The bounded contract a boss-woken agent runs. Bounded because housekeeping
/// is endless: after `budget` checklist units the agent ends with a normal
/// summary, and its own all-deferred stop is then the correct ending.
pub fn housekeeping_prompt(detail: &str, rig: &str, budget: usize) -> String {
    format!(
        "You are the boss-run housekeeping agent on {rig}. One bounded run: at most {budget} \
         checklist units, then end the turn with a normal ## Summary (facts only). The summary \
         is the report — never mail a copy to the boss or a sink (`boss@*`, `orchestrator@*`); \
         no reply to this wake is expected. Claim each \
         item you take with a `**Claimed:** <name>, <unix-seconds>, expires <RFC3339 +48h>` line in \
         the doc you touch, so the fleet sees the lease.\n\
         \n\
         Boss incident(s):\n\
         {detail}\n\
         \n\
         Checklist, in priority order — skip anything genuinely gated, never invent work:\n\
         1. Git hygiene: the watchdog already queues `agent-mail rig sync` on every Unix job rig \
         every 30 min (fast-forwards, stale `Cargo.lock` restores, off-branch returns); act only on \
         its residue — `rig sync --dry-run` lists DIRTY/UNPUSHED/IN-USE/FAILED clones (bmo via \
         `agent-mail rig run bmo --shared -- agent-mail rig sync --dry-run`; `E:/git` on Windows \
         keeps its gitsync task). Prune merged branches, worktrees not in use as any process cwd, \
         and stale `/tmp/<plan>` build dirs. Never drop stashes — report them.\n\
         2. Boundary check-up: run the boundary-guard check for each repo you touch; fix or file \
         drift.\n\
         3. Repo queues: the incident repo first, then every non-zero count in \
         `~/.agent-mail/fleet-cache.json` — grep each repo's `.issues`/`.plans` for \
         `**Claimed:**` + expiry; a missing or expired lease = claimable (check \
         `agent-mail rig status` for a live claimer session in that repo first), so \
         COMMIT AND PUSH a fresh `**Claimed:**` lease line before working — if the \
         push loses the race, take the next item — then resume or resolve until \
         done or genuinely gated; update status lines as you go.\n\
         4. Mail: drain the stale inbox this incident names — inspect with `agent-mail peek --as \
         <inbox>`, consume with `agent-mail recv --as <inbox>`, oldest first in batches; what \
         you consume is gone, and the incident refires only for what is left. Triage each item: \
         lane status/run reports are read-and-archive with no reply; a real request is answered \
         by acting on it — route it to the owning lane with a mail or claim it here, then tell \
         the sender what happened. Never reply into a sink (`boss@*`, `orchestrator@*`). Flag \
         claim collisions to the other agent.\n\
         5. Benchmarks: if a repo you touched is dirty or has a perf-relevant change, run its \
         benchmark routine and record the numbers; never defer a benchmark task.\n\
         6. Compaction: collapse long-gone issue narratives in history .md, AGENTS.md and code \
         comments — keep the fact and the critical note, drop the story (token cost).\n\
         7. `cargo refine fix` tiers on fresh clippy findings in the repos you touched.\n\
         8. Research, only within leftover budget: one perf/sec or corpus improvement, filed as \
         an issue.\n\
         9. Leftover sweep (owner addendum, issue 061): inventory `~/scratch` grids and stray \
         `/tmp` lane dirs (`/tmp/<plan>`-shaped build targets) — for each, a LIVE lane process with \
         that cwd keeps it; a dead one is listed for deletion (delete only when no owning lane is \
         alive). Plus a REPORT-ONLY disk audit: `df` on `/` and the data volumes, listed even when \
         nothing is low.\n\
         \n\
         Gated decisions: ask Claude for the verdict and record it — the only owner gate is a \
         credential/secret touch to deploy. Then stop cleanly: a lone `<stop>` after the summary."
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Address;
    use std::path::Path;

    /// The low-priority decree's decision table (owner decree 2026-12-09):
    /// queued + not urgent + estimated strictly above 2 h + strictly below
    /// the days tier. Boundary rows pin both ends.
    #[test]
    fn low_priority_jobs_demotes_queued_two_hour_plus_estimates_only() {
        let p = probe(
            r#"{"rig":"amo","os":"macos","at":"","cores":8,"quiet":false,
                "queued":[
                  {"id":"u-6h","text":"","lane":"Shared","position":1,"est_secs":21600,"urgent":true,"notify":"a@amo"},
                  {"id":"plain-6h","text":"","lane":"Shared","position":2,"est_secs":21600,"notify":"b@amo"},
                  {"id":"edge-2h","text":"","lane":"Shared","position":3,"est_secs":7200,"notify":"c@amo"},
                  {"id":"plain-1h","text":"","lane":"Shared","position":4,"est_secs":3600,"notify":"d@amo"},
                  {"id":"no-est","text":"","lane":"Shared","position":5,"notify":"e@amo"},
                  {"id":"already-days","text":"","lane":"Shared","position":6,"est_secs":86400,"notify":"f@amo"},
                  {"id":"edge-24h","text":"","lane":"Shared","position":7,"est_secs":86399,"notify":"g@amo"}]}"#,
        );
        let picked = low_priority_jobs(&p)
            .iter()
            .map(|job| job.id.as_str())
            .collect::<Vec<_>>();
        // 7200 (exactly 2 h) is not strictly above; 86400 (exactly 24 h) is
        // already days-tier; both are excluded.
        assert_eq!(picked, ["plain-6h", "edge-24h"]);
    }

    /// The 2026-12-18 bmo shape: an isolated seat demoted to "3d" (real
    /// 4h) at 293 min with two jobs queued behind it fires; the same seat
    /// inside its real estimate, a lending seat, an un-estimated seat, or
    /// an empty queue never does.
    #[test]
    fn overrun_isolated_jobs_reads_the_honest_estimate() {
        let p = probe(
            r#"{"rig":"bmo","os":"macos","at":"","cores":30,"quiet":false,
                "running":[
                  {"id":"iso-over","text":"","lane":"Exclusive","isolated":true,"minutes":293,"est_secs":259200,"base_est_secs":14400,"notify":"a@amo"},
                  {"id":"iso-inside","text":"","lane":"Exclusive","isolated":true,"minutes":200,"est_secs":259200,"base_est_secs":14400},
                  {"id":"lend-over","text":"","lane":"Exclusive","isolated":false,"minutes":293,"est_secs":3600},
                  {"id":"iso-no-est","text":"","lane":"Exclusive","isolated":true,"minutes":9999}],
                "queued":[
                  {"id":"q1","text":"","lane":"Exclusive","position":1,"est_secs":3600}]}"#,
        );
        let picked = overrun_isolated_jobs(&p)
            .iter()
            .map(|job| job.id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(picked, ["iso-over"]);
        let idle = probe(
            r#"{"rig":"bmo","os":"macos","at":"","cores":30,"quiet":false,
                "running":[
                  {"id":"iso-over","text":"","lane":"Exclusive","isolated":true,"minutes":293,"est_secs":14400}]}"#,
        );
        assert!(
            overrun_isolated_jobs(&idle).is_empty(),
            "nothing waits behind it"
        );
    }

    #[test]
    fn orchestrator_sink_prunes_old_and_keeps_fresh() {
        let dir = tempfile::tempdir().unwrap();
        let room = room(dir.path());
        send_mail(&room, "orchestrator", "old wake reply");
        age_mail(&room, "orchestrator", 8 * 24 * 60);
        send_mail(&room, "orchestrator", "fresh wake reply");
        send_mail(&room, "zed-someone", "peer mail must survive");
        age_mail(&room, "zed-someone", 8 * 24 * 60);
        prune_orchestrator_inbox(&room);
        assert_eq!(
            room.peek(&["orchestrator".into()]).len(),
            1,
            "fresh sink mail kept"
        );
        assert_eq!(
            room.peek(&["zed-someone".into()]).len(),
            1,
            "other inboxes are never pruned"
        );
    }

    fn room(dir: &Path) -> Mailroom {
        let room = Mailroom::new(dir.to_path_buf());
        room.init("amo").unwrap();
        room
    }

    fn send_mail(room: &Mailroom, name: &str, body: &str) {
        let to = Address::parse(&format!("{name}@amo")).unwrap();
        let envelope = room
            .compose(&to, "peer@amo", body.to_string(), None)
            .unwrap();
        room.send(&envelope).unwrap();
    }

    /// Rewrites every pending envelope in `name`'s inbox to look `minutes` old.
    fn age_mail(room: &Mailroom, name: &str, minutes: i64) {
        let new = room.home().join("inbox").join(name).join("new");
        let sent = (chrono::Utc::now() - chrono::Duration::minutes(minutes)).to_rfc3339();
        for file in fs::read_dir(&new).unwrap().flatten() {
            let mut envelope: serde_json::Value =
                serde_json::from_slice(&fs::read(file.path()).unwrap()).unwrap();
            envelope["sent_at"] = serde_json::Value::String(sent.clone());
            fs::write(file.path(), serde_json::to_vec(&envelope).unwrap()).unwrap();
        }
    }

    fn probe(json: &str) -> RigProbe {
        serde_json::from_str(json).unwrap()
    }

    fn open_work(repo: &str, file: &str) -> OpenWork {
        OpenWork {
            repo: repo.to_string(),
            folder: ".issues".to_string(),
            file: file.to_string(),
            item: "do the thing".to_string(),
            modified: std::time::UNIX_EPOCH,
        }
    }

    fn rigs() -> crate::Rigs {
        serde_json::from_str(
            r#"{"self":"amo","rigs":{"amo":{"ssh":[]},"bmo":{"ssh":[]},"m3":{"ssh":[],"accepts_jobs":false}}}"#,
        )
        .unwrap()
    }

    #[test]
    fn a_starved_queue_is_one_boss_incident_keyed_on_its_starved_jobs() {
        let rigs = rigs();
        let starved = probe(
            r#"{"rig":"amo","os":"macos","at":"","cores":8,"quiet":false,
                "starvation":"2 queued job(s) above the 30m backfill cap cannot start",
                "contenders":[{"pid":7,"name":"snmf_t3","cpu_pct":400.0,"rss_gb":2.0,"arm":"resource","cwd":"/git/riir-ai"}],
                "queued":[
                  {"id":"head-x","text":"","lane":"Exclusive","position":1,"notify":"a@amo","isolated":true},
                  {"id":"long-s","text":"","lane":"Shared","position":2,"est_secs":10800,"notify":"b@bmo"},
                  {"id":"short-s","text":"","lane":"Shared","position":3,"est_secs":600}]}"#,
        );
        let incidents = detect(
            &[("amo", &starved)],
            &rigs,
            &[],
            &[],
            &[],
            chrono::Utc::now(),
            false,
        );
        let found: Vec<&Incident> = incidents
            .iter()
            .filter(|incident| incident.fingerprint.starts_with("boss:starved:"))
            .collect();
        assert_eq!(found.len(), 1, "{incidents:?}");
        assert_eq!(found[0].fingerprint, "boss:starved:amo");
        assert_eq!(found[0].min_ticks, BOSS_MIN_TICKS);
        assert_eq!(found[0].reset_key.as_deref(), Some("2:head-x,long-s"));
        assert!(found[0].detail.contains("snmf_t3 (/git/riir-ai)"));
        assert!(
            !found[0].detail.contains("short-s"),
            "a backfillable job is not starved"
        );
        assert_eq!(
            starved_jobs(&starved)
                .iter()
                .filter_map(|job| job.notify.as_deref())
                .collect::<Vec<_>>(),
            ["a@amo", "b@bmo"]
        );

        let mut quiet = starved.clone();
        quiet.quiet = true;
        let mut running = starved;
        running.running.push(running.queued[2].clone());
        for probe in [quiet, running] {
            assert!(
                detect(
                    &[("amo", &probe)],
                    &rigs,
                    &[],
                    &[],
                    &[],
                    chrono::Utc::now(),
                    false
                )
                .iter()
                .all(|incident| !incident.fingerprint.starts_with("boss:starved:")),
                "a quiet rig or one running managed work is not starved"
            );
        }
    }

    #[test]
    fn stop_markers_roundtrip_and_expire() {
        let dir = tempfile::tempdir().unwrap();
        let room = room(dir.path());
        record_stop(
            &room,
            "sess-1234",
            Some("/Users/k/git/katgpt-rs"),
            END_TERMINAL,
            true,
        );
        record_stop(&room, "sess-5678", None, END_FINAL, true);

        let ends = recent_thread_ends(&room, chrono::Utc::now(), THREAD_END_WINDOW);
        assert_eq!(ends.len(), 2);
        assert_eq!(ends[0].session, "sess-5678", "newest first");
        assert!(is_false_stop(&ends[1]));
        assert!(!is_false_stop(&ends[0]));

        // A marker written outside the window no longer surfaces.
        let stale_path = thread_ends_dir(&room).join("sess-old.json");
        let mut old = ends[0].clone();
        old.session = "sess-old".into();
        old.at -= chrono::Duration::hours(2).num_milliseconds();
        fs::write(&stale_path, serde_json::to_vec(&old).unwrap()).unwrap();
        let ends = recent_thread_ends(&room, chrono::Utc::now(), THREAD_END_WINDOW);
        assert!(ends.iter().all(|end| end.session != "sess-old"));
    }

    #[test]
    fn scan_open_work_skips_prefix_named_files() {
        // issue 111: a workspace root holds FILES that match the tracked
        // prefix (`riir-train-sync.cmd`, `seal-online-remaster_checkout.db`);
        // the scan treats only directories as repos — a fetch spawned into a
        // file's path fails loud every tick.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("git");
        let repo = root.join("riir-infer");
        fs::create_dir_all(repo.join(".issues")).unwrap();
        fs::write(
            repo.join(".issues/001_open.md"),
            "# one\nStatus: open\n\n- [ ] real item",
        )
        .unwrap();
        fs::write(root.join("riir-infer-sync.cmd"), "@echo off\n").unwrap();
        fs::write(root.join("riir-parity-run.cmd"), "@echo off\n").unwrap();
        fs::write(root.join("seal-online-remaster_checkout.db"), "sqlite").unwrap();
        let work = scan_open_work(
            std::slice::from_ref(&root),
            chrono::Utc::now(),
            &BTreeSet::new(),
        );
        assert_eq!(work.len(), 1, "only the real repo dir is scanned: {work:?}");
        assert_eq!(work[0].file, "001_open.md");
    }

    #[test]
    fn scan_open_work_honors_status_claims_and_excludes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("git");
        for repo in ["katgpt-rs", "seal-game-editor", "zed"] {
            fs::create_dir_all(root.join(repo).join(".issues")).unwrap();
        }
        let write = |repo: &str, file: &str, text: &str| {
            fs::write(root.join(repo).join(".issues").join(file), text).unwrap();
        };
        write(
            "katgpt-rs",
            "001_done.md",
            "# one\nStatus: done — merged\n\n- [ ] leftover",
        );
        write(
            "katgpt-rs",
            "002_open.md",
            "# two\nStatus: open\n\n- [ ] first task",
        );
        write(
            "katgpt-rs",
            "003_live_lease.md",
            "# three\nStatus: open\n**Claimed:** zed-abc, 1, expires 2999-01-01T00:00:00+00:00\n\n- [ ] claimed now",
        );
        write(
            "katgpt-rs",
            "004_expired_lease.md",
            "# four\nStatus: open\n**Claimed:** zed-abc, 1, expires 2020-01-01T00:00:00+00:00\n\n- [ ] claimed but stopped",
        );
        write(
            "seal-game-editor",
            "005_excluded.md",
            "# five\nStatus: open\n\n- [ ] excluded repo",
        );
        write(
            "zed",
            "006_not_tracked.md",
            "# six\nStatus: open\n\n- [ ] not tracked",
        );

        let exclude = BTreeSet::from(["seal-game-editor".to_string()]);
        let work = scan_open_work(std::slice::from_ref(&root), chrono::Utc::now(), &exclude);
        let mut files: Vec<&str> = work.iter().map(|w| w.file.as_str()).collect();
        files.sort_unstable();
        assert_eq!(
            files,
            vec!["002_open.md", "004_expired_lease.md"],
            "done, live-lease and excluded repos are skipped; expired lease counts (claimed-but-stopped)"
        );

        let counts = actionable_issue_counts(&[root], chrono::Utc::now(), &exclude);
        assert_eq!(counts.get("katgpt-rs"), Some(&2));
    }

    #[test]
    fn the_scan_reads_working_trees_when_origin_has_nothing_to_say() {
        // sprint!326 T12's fallback arm: a fixture without .git has no
        // origin — the scan reads the working tree (pre-T12 behavior) and
        // stays hermetic: in a test process the fetch is skipped outright,
        // and `git show` would only run on real repos.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("git");
        let repo = root.join("riir-infer");
        fs::create_dir_all(repo.join(".plans")).unwrap();
        fs::write(
            repo.join(".plans/900_local_only.md"),
            "# local\nStatus: open\n\n- [ ] local-only plan",
        )
        .unwrap();
        let work = scan_open_work(
            std::slice::from_ref(&root),
            chrono::Utc::now(),
            &BTreeSet::new(),
        );
        assert_eq!(
            work.len(),
            1,
            "the local-only plan still surfaces: {work:?}"
        );
        assert_eq!(work[0].file, "900_local_only.md");
        assert!(work[0].item.contains("local-only plan"));
        // The origin arm itself answers nothing for a non-repo, so the scan
        // falls back to the working-tree read.
        assert!(origin_texts(&repo, &[".plans/900_local_only.md".to_string()]).is_empty());
    }

    #[test]
    fn cat_file_batch_parses_blobs_and_skips_missing() {
        let relatives = [
            ".issues/1_a.md".to_string(),
            ".issues/2_local.md".to_string(),
            ".plans/3_c.md".to_string(),
        ];
        let stdout = b"aaaa blob 5\nhe\nlo\norigin/develop:.issues/2_local.md missing\nbbbb blob 2\n\xe2\x80\n";
        let texts = parse_cat_file_batch(stdout, &relatives);
        assert_eq!(
            texts.get(".issues/1_a.md").map(String::as_str),
            Some("he\nlo")
        );
        assert!(!texts.contains_key(".issues/2_local.md"));
        assert_eq!(
            texts.len(),
            2,
            "a multi-byte body splits by size, not by line"
        );
        // Truncated output keeps what parsed and never panics.
        let truncated = parse_cat_file_batch(b"aaaa blob 50\nshort", &relatives);
        assert!(truncated.is_empty());
    }

    #[test]
    fn queue_incident_needs_actionable_work_and_quiet_target() {
        let rigs = rigs();
        let amo =
            probe(r#"{"rig":"amo","os":"macos","at":"","cores":8,"quiet":true,"live_agent":true}"#);
        let bmo =
            probe(r#"{"rig":"bmo","os":"macos","at":"","cores":8,"quiet":true,"live_agent":true}"#);
        let work = vec![
            open_work("katgpt-rs", "a.md"),
            open_work("katgpt-rs", "b.md"),
        ];
        let now = chrono::Utc::now();

        let online = vec![("amo", &amo), ("bmo", &bmo)];
        let incidents = detect(&online, &rigs, &work, &[], &[], now, false);
        assert_eq!(incidents.len(), 1);
        assert_eq!(incidents[0].fingerprint, "boss:queue:katgpt-rs");
        assert_eq!(incidents[0].min_ticks, BOSS_MIN_TICKS);
        assert_eq!(incidents[0].reset_key.as_deref(), Some("2:a.md,b.md"));
        assert!(incidents[0].detail.contains("2 actionable item(s)"));
        assert!(
            incidents[0].detail.contains("on amo"),
            "lowest quiet rig name wins"
        );

        // Claim-scoped occupancy (issue 064): presence in the repo no longer
        // silences the rule — live-lease files are already excluded by
        // `open_item`, so a lane working OTHER files must not mute the
        // unclaimed/expired siblings (the riir-ai zombie-claim incident).
        let busy_repo = probe(
            r#"{"rig":"amo","os":"macos","at":"","cores":8,"quiet":true,"live_agent":true,
                "agents":[{"name":"katgpt-rs-1","status":"generating","cwd":"/Users/k/git/katgpt-rs/crates/x"}]}"#,
        );
        let online = vec![("amo", &busy_repo), ("bmo", &bmo)];
        assert_eq!(
            detect(&online, &rigs, &work, &[], &[], now, false).len(),
            1,
            "a generating lane in the repo does not silence sibling files"
        );

        let fresh_idle = probe(
            r#"{"rig":"amo","os":"macos","at":"","cores":8,"quiet":true,"live_agent":true,
                "agents":[{"name":"katgpt-rs-1","status":"idle","cwd":"/Users/k/git/katgpt-rs","idle_minutes":5}]}"#,
        );
        let online = vec![("amo", &fresh_idle), ("bmo", &bmo)];
        assert_eq!(
            detect(&online, &rigs, &work, &[], &[], now, false).len(),
            1,
            "a freshly idle agent does not silence the rule either"
        );

        let parked = probe(
            r#"{"rig":"amo","os":"macos","at":"","cores":8,"quiet":true,"live_agent":true,
                "agents":[{"name":"katgpt-rs-1","status":"idle","cwd":"/Users/k/git/katgpt-rs","idle_minutes":4320}]}"#,
        );
        let online = vec![("amo", &parked), ("bmo", &bmo)];
        assert_eq!(detect(&online, &rigs, &work, &[], &[], now, false).len(), 1);

        let compiling = probe(
            r#"{"rig":"amo","os":"macos","at":"","cores":8,"quiet":false,
                "contenders":[{"pid":1,"name":"cargo","cpu_pct":90.0,"rss_gb":1.0,"arm":"name","cwd":"/Users/k/git/katgpt-rs"}]}"#,
        );
        let online = vec![("amo", &compiling), ("bmo", &bmo)];
        assert_eq!(
            detect(&online, &rigs, &work, &[], &[], now, false).len(),
            1,
            "a busy contender in the repo does not silence the rule"
        );

        // An agentless rig cannot claim the wake, however quiet it is; a probe
        // from before the field is judged by its Claude sessions.
        let agentless = probe(
            r#"{"rig":"amo","os":"macos","at":"","cores":8,"quiet":true,"live_agent":false}"#,
        );
        let online = vec![("amo", &agentless), ("bmo", &bmo)];
        let incidents = detect(&online, &rigs, &work, &[], &[], now, false);
        assert!(incidents[0].detail.contains("on bmo"), "{incidents:?}");
        let old_binary = probe(r#"{"rig":"bmo","os":"macos","at":"","cores":8,"quiet":true}"#);
        let online = vec![("amo", &agentless), ("bmo", &old_binary)];
        assert!(detect(&online, &rigs, &work, &[], &[], now, false).is_empty());

        // No quiet rig that accepts jobs: nothing to fire into.
        let m3_only =
            probe(r#"{"rig":"m3","os":"macos","at":"","cores":8,"quiet":true,"live_agent":true}"#);
        let online = vec![("m3", &m3_only)];
        assert!(detect(&online, &rigs, &work, &[], &[], now, false).is_empty());
    }

    #[test]
    fn false_stop_incident_requires_terminal_marker_freshness_and_open_work() {
        let rigs = rigs();
        let amo =
            probe(r#"{"rig":"amo","os":"macos","at":"","cores":8,"quiet":true,"live_agent":true}"#);
        let online = vec![("amo", &amo)];
        let work = vec![open_work("katgpt-rs", "a.md")];
        let now = chrono::Utc::now();
        let end = |session: &str, ended_by: &str, age_min: i64| ThreadEnd {
            session: session.to_string(),
            rig: "amo".to_string(),
            cwd: "/Users/k/git/katgpt-rs".to_string(),
            ended_by: ended_by.to_string(),
            had_summary: true,
            at: now.timestamp_millis() - chrono::Duration::minutes(age_min).num_milliseconds(),
        };

        let incidents = detect(
            &online,
            &rigs,
            &work,
            &[end("s1", END_TERMINAL, 30)],
            &[],
            now,
            false,
        );
        assert_eq!(
            incidents.len(),
            1,
            "the false stop subsumes the queue rule for its repo"
        );
        assert_eq!(incidents[0].fingerprint, "boss:false-stop:s1");
        assert_eq!(incidents[0].min_ticks, BOSS_STOP_TICKS);
        assert!(incidents[0].reset_key.is_none());

        assert!(
            detect(
                &online,
                &rigs,
                &work,
                &[end("s2", END_FINAL, 30)],
                &[],
                now,
                false
            )
            .iter()
            .all(|incident| !incident.fingerprint.starts_with("boss:false-stop")),
            "a final stop ran its housekeeping pass — not a false stop"
        );

        assert!(
            detect(
                &online,
                &rigs,
                &work,
                &[end("s3", END_TERMINAL, 90)],
                &[],
                now,
                false
            )
            .iter()
            .all(|incident| !incident.fingerprint.starts_with("boss:false-stop")),
            "a terminal stop outside the window is stale news"
        );

        let elsewhere = [ThreadEnd {
            session: "s4".into(),
            rig: "amo".into(),
            cwd: "/Users/k/git/riir-ai".into(),
            ended_by: END_TERMINAL.into(),
            had_summary: true,
            at: now.timestamp_millis(),
        }];
        assert!(
            detect(&online, &rigs, &work, &elsewhere, &[], now, false)
                .iter()
                .all(|incident| incident.fingerprint != "boss:false-stop:s4"),
            "terminal over a repo with no open work is a legitimate stop"
        );
    }

    #[test]
    fn stale_mail_skips_system_owner_live_and_fresh_inboxes() {
        let dir = tempfile::tempdir().unwrap();
        let room = room(dir.path());
        send_mail(&room, "zed-dead", "stuck mail");
        age_mail(&room, "zed-dead", 60);
        send_mail(&room, "zed-fresh", "just arrived");
        send_mail(&room, "watch-aa", "waiter inbox");
        send_mail(&room, "owner", "owner mail");
        send_mail(&room, "zed-live", "being handled");
        room.write_live_entry("zed-live", "idle", "thread", crate::census::Provider::Glm);

        let now = chrono::Utc::now();
        let live = room
            .live_agents()
            .into_iter()
            .map(|agent| agent.name)
            .collect::<BTreeSet<_>>();
        let exclude: BTreeSet<String> = crate::watch::WatchConfig::default()
            .boss_exclude_inboxes
            .into_iter()
            .collect();
        let mail = stale_mail(&room, now, MAIL_GRACE, &live, &exclude, None);
        assert_eq!(
            mail,
            vec![StaleMail {
                inbox: "zed-dead".into(),
                pending: 1,
                oldest_age_min: 60,
            }],
            "system, waiter, owner, live-addressee and fresh mail are excluded"
        );

        // The orchestrator reply sink is config-excluded; the boss inbox is
        // not — mail addressed to the boss is the boss's to answer.
        send_mail(&room, "orchestrator", "reply to boss mail");
        age_mail(&room, "orchestrator", 90);
        send_mail(&room, "boss", "work order for the boss");
        age_mail(&room, "boss", 90);
        let mail = stale_mail(&room, now, MAIL_GRACE, &live, &exclude, None);
        assert!(mail.iter().all(|mail| mail.inbox != "orchestrator"));
        assert!(
            mail.iter().any(|mail| mail.inbox == "boss"),
            "mail addressed to the boss must age into a drain incident"
        );

        // Scheduled mail ages from deliver_at: peer-addressed mail due 45
        // minutes ago is past the 30-minute grace and counts as stale, no
        // matter when it was composed. A fired SELF-addressed wake is the
        // owner's own alarm clock: it never ages into an incident, no matter
        // how long ago it fired — draining one would kill the checkpoint it
        // carries (a housekeeping run consumed two live dispatch mails this
        // way on 2026-11-12).
        send_mail(&room, "zed-sched", "timed wake");
        let due = (now - chrono::Duration::minutes(45)).to_rfc3339();
        let sched_new = room.home().join("inbox").join("zed-sched").join("new");
        for file in fs::read_dir(&sched_new).unwrap().flatten() {
            let mut envelope: serde_json::Value =
                serde_json::from_slice(&fs::read(file.path()).unwrap()).unwrap();
            envelope["deliver_at"] = serde_json::Value::String(due.clone());
            fs::write(file.path(), serde_json::to_vec(&envelope).unwrap()).unwrap();
        }

        send_mail(&room, "zed-alarm", "WAKE — canary verdict check");
        let fired = (now - chrono::Duration::hours(3)).to_rfc3339();
        let alarm_new = room.home().join("inbox").join("zed-alarm").join("new");
        for file in fs::read_dir(&alarm_new).unwrap().flatten() {
            let mut envelope: serde_json::Value =
                serde_json::from_slice(&fs::read(file.path()).unwrap()).unwrap();
            envelope["from"] = serde_json::Value::String("zed-alarm@amo".into());
            envelope["to"] = serde_json::Value::String("zed-alarm@amo".into());
            envelope["deliver_at"] = serde_json::Value::String(fired.clone());
            fs::write(file.path(), serde_json::to_vec(&envelope).unwrap()).unwrap();
        }
        let mail = stale_mail(&room, now, MAIL_GRACE, &live, &exclude, None);
        assert!(
            mail.iter().any(|mail| mail.inbox == "zed-sched"),
            "peer-addressed fired scheduled mail past grace is stale"
        );
        assert!(
            mail.iter().all(|mail| mail.inbox != "zed-alarm"),
            "a fired self-addressed wake is an alarm clock, not staleness"
        );

        // fyi mail is sent with "no reply expected; read at the next natural
        // turn boundary" — a sleeping lane is normal for hours, so it takes a
        // longer grace than actionable mail: fyi 2h past delivery is still
        // inside the boundary expectation, actionable mail is not.
        let fyi_due = (now - chrono::Duration::minutes(120)).to_rfc3339();
        send_mail(&room, "zed-fyi-lane", "queue re-tier notice");
        let fyi_new = room.home().join("inbox").join("zed-fyi-lane").join("new");
        for file in fs::read_dir(&fyi_new).unwrap().flatten() {
            let mut envelope: serde_json::Value =
                serde_json::from_slice(&fs::read(file.path()).unwrap()).unwrap();
            envelope["sent_at"] = serde_json::Value::String(fyi_due.clone());
            envelope["mode"] = serde_json::Value::String("fyi".into());
            fs::write(file.path(), serde_json::to_vec(&envelope).unwrap()).unwrap();
        }
        let mail = stale_mail(&room, now, MAIL_GRACE, &live, &exclude, None);
        assert!(
            mail.iter().all(|mail| mail.inbox != "zed-fyi-lane"),
            "fyi 2h past delivery is still inside its boundary grace"
        );
        let fyi_old = (now - chrono::Duration::hours(4)).to_rfc3339();
        for file in fs::read_dir(&fyi_new).unwrap().flatten() {
            let mut envelope: serde_json::Value =
                serde_json::from_slice(&fs::read(file.path()).unwrap()).unwrap();
            envelope["sent_at"] = serde_json::Value::String(fyi_old.clone());
            fs::write(file.path(), serde_json::to_vec(&envelope).unwrap()).unwrap();
        }
        let mail = stale_mail(&room, now, MAIL_GRACE, &live, &exclude, None);
        assert!(
            mail.iter().any(|mail| mail.inbox == "zed-fyi-lane"),
            "fyi 4h past delivery (boundary never came) is stale"
        );

        // A live Zed on the rig makes it the boss's problem; with none, the
        // rig's zed-wake job owns the wake.
        let incident = |live: bool| {
            detect(&[], &rigs(), &[], &[], &mail, now, live)
                .into_iter()
                .find(|incident| incident.fingerprint == "boss:unread-mail")
        };
        assert_eq!(incident(true).unwrap().min_ticks, BOSS_MAIL_TICKS);
        assert!(incident(false).is_none());
    }

    /// Plants a fired self-addressed wake in `name`'s inbox, due `hours` ago.
    fn plant_fired_self_wake(room: &Mailroom, name: &str, hours: i64) {
        send_mail(room, name, "WAKE — resume the checkpoint");
        let fired = (chrono::Utc::now() - chrono::Duration::hours(hours)).to_rfc3339();
        let new = room.home().join("inbox").join(name).join("new");
        for file in fs::read_dir(&new).unwrap().flatten() {
            let mut envelope: serde_json::Value =
                serde_json::from_slice(&fs::read(file.path()).unwrap()).unwrap();
            envelope["from"] = serde_json::Value::String(format!("{name}@amo"));
            envelope["to"] = serde_json::Value::String(format!("{name}@amo"));
            envelope["deliver_at"] = serde_json::Value::String(fired.clone());
            fs::write(file.path(), serde_json::to_vec(&envelope).unwrap()).unwrap();
        }
    }

    #[test]
    fn stale_mail_ages_self_wakes_only_when_their_session_is_dead() {
        use crate::session_record::{
            ClaimerProbe, SessionEvent, SessionLiveness, SessionSighting, SessionStore,
        };
        let dir = tempfile::tempdir().unwrap();
        let room = room(&dir.path().join("mail"));
        let now = chrono::Utc::now();
        let store = SessionStore::for_mailroom(&room);
        for (session_id, name, pid) in [("sid-dead", "zed-dead", 11), ("sid-live", "zed-live", 22)]
        {
            let names = vec![name.to_string()];
            store
                .record(
                    &SessionSighting {
                        session_id,
                        names: &names,
                        cwd: "/work",
                        entrypoint: Some("cli"),
                        pid: Some(pid),
                        event: SessionEvent::Stop,
                    },
                    now,
                )
                .unwrap();
        }
        plant_fired_self_wake(&room, "zed-dead", 3);
        plant_fired_self_wake(&room, "zed-live", 3);
        plant_fired_self_wake(&room, "zed-norecord", 3);
        let alive = |pid: u32| pid == 22;
        let sessions = SessionLiveness {
            store,
            probe: ClaimerProbe {
                claude_sessions_dir: dir.path().join("claude-sessions"),
                waiters_dir: room.home().join("waiters"),
                process_alive: &alive,
            },
        };
        let live = BTreeSet::new();
        let exclude = BTreeSet::new();
        let inboxes =
            |mail: Vec<StaleMail>| mail.into_iter().map(|mail| mail.inbox).collect::<Vec<_>>();
        assert_eq!(
            inboxes(stale_mail(
                &room,
                now,
                MAIL_GRACE,
                &live,
                &exclude,
                Some(&sessions)
            )),
            vec!["zed-dead".to_string()],
            "a dead session's alarm ages; live and record-less alarms stay excluded"
        );
        assert!(
            inboxes(stale_mail(&room, now, MAIL_GRACE, &live, &exclude, None)).is_empty(),
            "without liveness every self-wake stays an alarm clock"
        );
    }

    #[test]
    fn housekeeping_prompt_is_bounded_and_complete() {
        let prompt = housekeeping_prompt("incident detail", "amo", BOSS_BUDGET_UNITS);
        for expected in [
            "5 checklist units",
            "## Summary",
            "**Claimed:**",
            "boundary-guard",
            "benchmark",
            "Compaction",
            "cargo refine",
            "agent-mail rig run bmo",
            "agent-mail recv --as",
            "never mail a copy",
            "Never reply into a sink",
            "expired lease = claimable",
            "fleet-cache.json",
            "ask Claude for the verdict",
            "Leftover sweep",
            "REPORT-ONLY disk audit",
            "<stop>",
        ] {
            assert!(prompt.contains(expected), "prompt must mention {expected}");
        }
    }
}
