//! Durable per-session record (issue 096 A(ii) item 1). Claude Code deletes
//! `~/.claude/sessions/<pid>.json` when the process exits, and the alias
//! file (`aliases/<session_id>`) carries names but no cwd — so once a
//! session dies nothing on the rig says where it ran or how to resume it.
//! The Claude hook sensor path writes `sessions/<session_id>.json` under the
//! mailroom on every SessionStart and Stop; the dead-session relaunch pass
//! and the boss's stale-mail scan read it back.

use crate::{Mailroom, validate_name};
use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Records untouched this long are pruned. Twice the longest scheduled wake
/// a waiter sleeps through (`WAIT_MAX`, 7 days), so a session that armed a
/// week-out wake and died still has its record when the wake fires.
pub const SESSION_RETENTION: Duration = Duration::from_secs(14 * 24 * 60 * 60);
/// A waiter lock written before locks carried their waiter's pid counts as
/// live for this long — the waiter's own `WAIT_MAX` ceiling.
const LEGACY_LOCK_FRESH: Duration = Duration::from_secs(7 * 24 * 60 * 60);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionRecord {
    pub session_id: String,
    /// Every inbox name the session has had (a resume gets a new name).
    #[serde(default)]
    pub names: Vec<String>,
    pub cwd: String,
    /// Claude Code's `entrypoint` (`cli`, `sdk-ts`, ...); `None` when the
    /// hook could not find the session's `~/.claude/sessions` entry.
    #[serde(default)]
    pub entrypoint: Option<String>,
    /// The Claude Code process, not the hook's own.
    #[serde(default)]
    pub pid: Option<u32>,
    #[serde(default)]
    pub last_start_at: Option<String>,
    #[serde(default)]
    pub last_stop_at: Option<String>,
    pub updated_at: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionEvent {
    Start,
    Stop,
}

/// What one hook invocation saw of its session.
#[derive(Debug, Clone)]
pub struct SessionSighting<'a> {
    pub session_id: &'a str,
    pub names: &'a [String],
    pub cwd: &'a str,
    pub entrypoint: Option<&'a str>,
    pub pid: Option<u32>,
    pub event: SessionEvent,
}

/// Soonest mail still to come for any inbox a session answers as:
/// `known_names` (e.g. a native Zed thread's derived inbox) plus every name
/// its session record carries (a Claude session's hook-registered names).
/// That mail will wake the session, so a turn that ended with it armed is
/// waiting, not stalled. Only rows due after `now` count: a wake past due
/// that nobody delivered must not read as one still coming, or whatever
/// keys on this would wait forever.
pub fn pending_wake(
    mailroom: &Mailroom,
    session_id: &str,
    known_names: &[String],
    now: chrono::DateTime<chrono::Utc>,
) -> Option<chrono::DateTime<chrono::Utc>> {
    let names = session_inboxes(mailroom, session_id, known_names);
    mailroom
        .scheduled(&names)
        .iter()
        .filter_map(|envelope| envelope.deliver_at.as_deref())
        .filter_map(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
        .map(|at| at.with_timezone(&chrono::Utc))
        .filter(|at| *at > now)
        .min()
}

/// Rig jobs any of the session's inboxes still awaits the end mail of
/// (issue 121), soonest deadline first.
pub fn awaited_jobs(
    mailroom: &Mailroom,
    session_id: &str,
    known_names: &[String],
    now: chrono::DateTime<chrono::Utc>,
) -> Vec<crate::awaited_jobs::AwaitedJob> {
    let names = session_inboxes(mailroom, session_id, known_names);
    crate::awaited_jobs::pending(mailroom.home(), &names, now)
}

/// Set by Codex on every command it runs: the Codex thread id, which
/// codex-acp also uses as the ACP session id (issue 132).
pub const CODEX_THREAD_ID_ENV: &str = "CODEX_THREAD_ID";
const CODEX_INBOX_PREFIX: &str = "codex-";
const CODEX_INBOX_ID_CHARS: usize = 12;

/// The inbox a Codex thread answers as (issue 132). Codex thread ids are
/// UUIDv7: their leading characters are a timestamp that threads started in
/// the same minute share, so the name keeps the random tail instead of the
/// prefix the native `zed-<id8>` names use.
pub fn codex_thread_inbox(thread_id: &str) -> Option<String> {
    let characters: Vec<char> = thread_id
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|character| character.to_ascii_lowercase())
        .collect();
    let tail = characters.get(characters.len().saturating_sub(CODEX_INBOX_ID_CHARS)..)?;
    (!tail.is_empty()).then(|| format!("{CODEX_INBOX_PREFIX}{}", tail.iter().collect::<String>()))
}

pub fn is_codex_inbox(name: &str) -> bool {
    name.starts_with(CODEX_INBOX_PREFIX)
}

/// The Codex inbox of the command's own thread, from `$CODEX_THREAD_ID`.
pub fn codex_inbox_from_env() -> Option<String> {
    std::env::var(CODEX_THREAD_ID_ENV)
        .ok()
        .and_then(|thread_id| codex_thread_inbox(&thread_id))
}

/// What delivers mail landing in a local inbox (issue 132), or `None` when
/// nothing on this rig is known to: the mail is then delivery-only, read by
/// `recv` but resuming no session.
pub fn inbox_binding(mailroom: &Mailroom, name: &str) -> Option<&'static str> {
    let name = mailroom.forward_target(name);
    if name.starts_with("zed-") {
        return Some("a native Zed thread (resumed from its saved session)");
    }
    if let Some(agent) = mailroom
        .live_agents()
        .into_iter()
        .find(|agent| agent.name == name)
    {
        return Some(match agent.provider {
            crate::census::Provider::Claude => "a live Claude Code session (its mail waiter)",
            _ => "a live Zed thread",
        });
    }
    SessionStore::for_mailroom(mailroom)
        .find_by_inbox(&name)
        .map(|_| "a recorded agent session")
}

/// Records that a Zed-hosted session answers as `inbox` (issue 132): Zed is
/// the process that delivers its mail, so the record carries Zed's pid and no
/// Claude entrypoint (the dead-session relaunch never resumes it with
/// `claude`).
pub fn bind_hosted_session(
    mailroom: &Mailroom,
    session_id: &str,
    inbox: &str,
    cwd: &str,
    event: SessionEvent,
) -> Result<SessionRecord> {
    let names = [inbox.to_string()];
    SessionStore::for_mailroom(mailroom).record(
        &SessionSighting {
            session_id,
            names: &names,
            cwd,
            entrypoint: None,
            pid: Some(std::process::id()),
            event,
        },
        chrono::Utc::now(),
    )
}

fn session_inboxes(mailroom: &Mailroom, session_id: &str, known_names: &[String]) -> Vec<String> {
    let mut names = known_names.to_vec();
    if let Some(record) = SessionStore::for_mailroom(mailroom).load(session_id) {
        names.extend(record.names);
    }
    names.sort();
    names.dedup();
    names
}

pub struct SessionStore {
    dir: PathBuf,
}

impl SessionStore {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    pub fn for_mailroom(mailroom: &Mailroom) -> Self {
        Self::new(mailroom.home().join("sessions"))
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn path(&self, session_id: &str) -> Result<PathBuf> {
        Ok(self
            .dir
            .join(format!("{}.json", validate_name(session_id)?)))
    }

    /// Merges `sighting` into the session's record and writes it atomically
    /// (unique staging file + rename: SessionStart and Stop hooks of one
    /// session can run concurrently). Prunes expired records on the way.
    pub fn record(
        &self,
        sighting: &SessionSighting<'_>,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<SessionRecord> {
        let path = self.path(sighting.session_id)?;
        let stamp = now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let mut record = self
            .load(sighting.session_id)
            .unwrap_or_else(|| SessionRecord {
                session_id: sighting.session_id.to_string(),
                names: Vec::new(),
                cwd: sighting.cwd.to_string(),
                entrypoint: None,
                pid: None,
                last_start_at: None,
                last_stop_at: None,
                updated_at: stamp.clone(),
            });
        for name in sighting.names {
            if validate_name(name).is_ok() && !record.names.contains(name) {
                record.names.push(name.clone());
            }
        }
        record.cwd = sighting.cwd.to_string();
        if let Some(entrypoint) = sighting.entrypoint.filter(|value| !value.is_empty()) {
            record.entrypoint = Some(entrypoint.to_string());
        }
        if sighting.pid.is_some() {
            record.pid = sighting.pid;
        }
        match sighting.event {
            SessionEvent::Start => record.last_start_at = Some(stamp.clone()),
            SessionEvent::Stop => record.last_stop_at = Some(stamp.clone()),
        }
        record.updated_at = stamp;
        fs::create_dir_all(&self.dir)
            .with_context(|| format!("creating {}", self.dir.display()))?;
        let staged = self.dir.join(format!(
            ".{}.{}.tmp",
            sighting.session_id,
            uuid::Uuid::now_v7()
        ));
        fs::write(&staged, serde_json::to_vec_pretty(&record)?)
            .with_context(|| format!("writing {}", staged.display()))?;
        if let Err(error) = fs::rename(&staged, &path) {
            fs::remove_file(&staged).ok();
            return Err(error).with_context(|| format!("renaming into {}", path.display()));
        }
        self.prune(now, SESSION_RETENTION);
        Ok(record)
    }

    pub fn load(&self, session_id: &str) -> Option<SessionRecord> {
        let bytes = fs::read(self.path(session_id).ok()?).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    pub fn all(&self) -> Vec<SessionRecord> {
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| is_record_file(path))
            .filter_map(|path| {
                let bytes = fs::read(&path).ok()?;
                serde_json::from_slice::<SessionRecord>(&bytes).ok()
            })
            .filter(|record| validate_name(&record.session_id).is_ok())
            .collect()
    }

    /// The record that owns inbox `name` (one of its names, or its id),
    /// newest write first when a name was reused.
    pub fn find_by_inbox(&self, name: &str) -> Option<SessionRecord> {
        self.all()
            .into_iter()
            .filter(|record| record.session_id == name || record.names.iter().any(|n| n == name))
            .max_by(|left, right| left.updated_at.cmp(&right.updated_at))
    }

    /// The inbox name to show for each recorded session, by session id: its
    /// newest name that no other session has used since. Claude Code reuses
    /// its short names, so without that check a dead session would be shown
    /// under the address of the live one that took its name.
    pub fn current_names(&self) -> HashMap<String, String> {
        let mut records = self.all();
        records.sort_by(|left, right| left.updated_at.cmp(&right.updated_at));
        let owners: HashMap<&str, &str> = records
            .iter()
            .flat_map(|record| {
                record
                    .names
                    .iter()
                    .map(|name| (name.as_str(), record.session_id.as_str()))
            })
            .collect();
        records
            .iter()
            .filter_map(|record| {
                let name = record.names.iter().rev().find(|name| {
                    owners.get(name.as_str()).copied() == Some(record.session_id.as_str())
                })?;
                Some((record.session_id.clone(), name.clone()))
            })
            .collect()
    }

    /// Removes records (and stray staging files) older than `retention`.
    /// A record's age is its `updated_at`; an unreadable file ages by mtime.
    pub fn prune(&self, now: chrono::DateTime<chrono::Utc>, retention: Duration) -> usize {
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return 0;
        };
        let Ok(retention) = chrono::Duration::from_std(retention) else {
            return 0;
        };
        let mut removed = 0;
        for entry in entries.flatten() {
            let path = entry.path();
            let written = fs::read(&path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<SessionRecord>(&bytes).ok())
                .and_then(|record| chrono::DateTime::parse_from_rfc3339(&record.updated_at).ok())
                .map(|stamp| stamp.with_timezone(&chrono::Utc))
                .or_else(|| {
                    entry
                        .metadata()
                        .ok()?
                        .modified()
                        .ok()
                        .map(chrono::DateTime::<chrono::Utc>::from)
                });
            let Some(written) = written else {
                continue;
            };
            if now - written > retention && fs::remove_file(&path).is_ok() {
                removed += 1;
            }
        }
        removed
    }
}

fn is_record_file(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension == "json")
        && path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| !name.starts_with('.'))
}

/// Why a session still counts as claimed by a live process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveClaimer {
    RecordedPid(u32),
    ClaudeSession(PathBuf),
    WaiterLock(PathBuf),
}

/// The dead-claimer test (issue 096 A(ii) item 3): a session is dead only
/// when its recorded pid is gone, no `~/.claude/sessions/*.json` names its
/// id, and no live waiter lock holds any of its inboxes. All three roots are
/// injected so tests never read the real `~/.claude` or `~/.agent-mail`.
pub struct ClaimerProbe<'a> {
    pub claude_sessions_dir: PathBuf,
    pub waiters_dir: PathBuf,
    pub process_alive: &'a dyn Fn(u32) -> bool,
}

impl ClaimerProbe<'static> {
    pub fn from_env(mailroom: &Mailroom) -> Result<Self> {
        Ok(Self {
            claude_sessions_dir: crate::claude_home()?.join("sessions"),
            waiters_dir: mailroom.home().join("waiters"),
            process_alive: &crate::process_alive,
        })
    }
}

impl ClaimerProbe<'_> {
    pub fn live_claimer(
        &self,
        record: &SessionRecord,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Option<LiveClaimer> {
        if let Some(pid) = record.pid
            && (self.process_alive)(pid)
        {
            return Some(LiveClaimer::RecordedPid(pid));
        }
        if let Some(path) = self.claude_session_file(&record.session_id) {
            return Some(LiveClaimer::ClaudeSession(path));
        }
        std::iter::once(&record.session_id)
            .chain(record.names.iter())
            .filter(|name| validate_name(name).is_ok())
            .map(|name| self.waiters_dir.join(format!("{name}.lock")))
            .find(|lock| self.waiter_lock_live(lock, now))
            .map(LiveClaimer::WaiterLock)
    }

    pub fn is_dead(&self, record: &SessionRecord, now: chrono::DateTime<chrono::Utc>) -> bool {
        self.live_claimer(record, now).is_none()
    }

    /// sprint!326 T13 / issue 098 T-b: whether a LIVE waiter lock names
    /// `inbox` — the sweep arm the relaunch pass consults before judging an
    /// inbox with no session record unjudgeable. An external Claude session
    /// mid-wait holds exactly such a lock and will claim the wake itself.
    pub fn live_waiter(&self, inbox: &str, now: chrono::DateTime<chrono::Utc>) -> bool {
        if validate_name(inbox).is_err() {
            return false;
        }
        self.waiter_lock_live(&self.waiters_dir.join(format!("{inbox}.lock")), now)
    }

    fn claude_session_file(&self, session_id: &str) -> Option<PathBuf> {
        #[derive(Deserialize)]
        struct SessionId {
            #[serde(rename = "sessionId")]
            session_id: String,
        }
        fs::read_dir(&self.claude_sessions_dir)
            .ok()?
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.extension()
                    .is_some_and(|extension| extension == "json")
            })
            .find(|path| {
                fs::read(path)
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<SessionId>(&bytes).ok())
                    .is_some_and(|file| file.session_id == session_id)
            })
    }

    /// A lock written as `<token> <waiter pid>` is live while that pid is;
    /// an older bare-token lock is live while younger than the waiter's own
    /// ceiling (a SIGKILLed waiter leaves one behind).
    fn waiter_lock_live(&self, lock: &Path, now: chrono::DateTime<chrono::Utc>) -> bool {
        let Ok(text) = fs::read_to_string(lock) else {
            return false;
        };
        if let Some(pid) = text
            .split_whitespace()
            .nth(1)
            .and_then(|pid| pid.parse::<u32>().ok())
        {
            return (self.process_alive)(pid);
        }
        fs::metadata(lock)
            .and_then(|metadata| metadata.modified())
            .ok()
            .map(chrono::DateTime::<chrono::Utc>::from)
            .is_some_and(|modified| {
                chrono::Duration::from_std(LEGACY_LOCK_FRESH)
                    .is_ok_and(|fresh| now - modified < fresh)
            })
    }
}

/// Who owns a self-addressed wake sitting in an inbox.
#[derive(Debug, Clone, PartialEq)]
pub enum WakeOwner {
    NoRecord,
    Live(LiveClaimer),
    Dead(SessionRecord),
}

/// A session store plus the probe that judges its records.
pub struct SessionLiveness<'a> {
    pub store: SessionStore,
    pub probe: ClaimerProbe<'a>,
}

impl SessionLiveness<'static> {
    pub fn from_env(mailroom: &Mailroom) -> Result<Self> {
        Ok(Self {
            store: SessionStore::for_mailroom(mailroom),
            probe: ClaimerProbe::from_env(mailroom)?,
        })
    }
}

impl SessionLiveness<'_> {
    pub fn wake_owner(&self, inbox: &str, now: chrono::DateTime<chrono::Utc>) -> WakeOwner {
        let Some(record) = self.store.find_by_inbox(inbox) else {
            return WakeOwner::NoRecord;
        };
        match self.probe.live_claimer(&record, now) {
            Some(claimer) => WakeOwner::Live(claimer),
            None => WakeOwner::Dead(record),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_names_never_show_a_name_another_session_took_over() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().to_path_buf());
        let start = chrono::Utc::now();
        let mut minute = 0;
        let mut sight = |session_id: &str, names: &[&str]| {
            minute += 1;
            let names: Vec<String> = names.iter().map(|name| name.to_string()).collect();
            store
                .record(
                    &SessionSighting {
                        session_id,
                        names: &names,
                        cwd: "/repo",
                        entrypoint: Some("sdk-ts"),
                        pid: None,
                        event: SessionEvent::Start,
                    },
                    start + chrono::Duration::minutes(minute),
                )
                .unwrap();
        };
        sight("resumed", &["zed-01"]);
        sight("resumed", &["zed-02"]);
        sight("fell-back", &["zed-03", "zed-04"]);
        sight("dead", &["zed-05"]);
        sight("live", &["zed-04", "zed-05"]);

        let names = store.current_names();

        assert_eq!(names.get("resumed").unwrap(), "zed-02", "the newest name");
        assert_eq!(names.get("fell-back").unwrap(), "zed-03");
        assert_eq!(names.get("dead"), None, "its only name is taken");
        assert_eq!(names.get("live").unwrap(), "zed-05");
    }

    #[test]
    fn codex_inbox_keeps_the_random_tail_of_the_thread_id() {
        // Two UUIDv7 ids from the same minute share their first 8 characters.
        let first = codex_thread_inbox("01a274f3-a66e-7f62-be09-b64c6a60cb96").unwrap();
        let second = codex_thread_inbox("01a274f3-c1d2-7aaa-8e0f-0123456789ab").unwrap();
        assert_eq!(first, "codex-b64c6a60cb96");
        assert_eq!(second, "codex-0123456789ab");
        assert!(is_codex_inbox(&first));
        assert!(validate_name(&first).is_ok());
        assert_eq!(codex_thread_inbox("--"), None);
    }

    #[test]
    fn a_hosted_codex_binding_makes_its_inbox_resolvable_and_awaited() {
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        room.init("amo").unwrap();
        let session_id = "01a274f3-a66e-7f62-be09-b64c6a60cb96";
        let inbox = codex_thread_inbox(session_id).unwrap();
        assert_eq!(inbox_binding(&room, &inbox), None);
        assert_eq!(inbox_binding(&room, "my-own-pick"), None);
        assert!(inbox_binding(&room, "zed-06084082").is_some());

        let record =
            bind_hosted_session(&room, session_id, &inbox, "/work", SessionEvent::Start).unwrap();
        assert_eq!(record.names, vec![inbox.clone()]);
        assert_eq!(record.entrypoint, None);
        assert_eq!(record.pid, Some(std::process::id()));
        assert_eq!(
            inbox_binding(&room, &inbox),
            Some("a recorded agent session")
        );
        assert_eq!(inbox_binding(&room, "my-own-pick"), None);

        // The binding feeds the shared lookup: a job notifying the Codex inbox
        // is awaited by the session even when the caller only knows the
        // native-derived name.
        let now = chrono::Utc::now();
        let job = crate::awaited_jobs::AwaitedJob {
            id: "01a27500-0000-7000-8000-00000000abcd".to_string(),
            rig: "bmo".to_string(),
            title: "gate".to_string(),
            submitted_at: now,
            deadline: now + chrono::Duration::hours(1),
        };
        crate::awaited_jobs::record(room.home(), &inbox, &job).unwrap();
        let awaited = awaited_jobs(&room, session_id, &["zed-01a274f3".to_string()], now);
        assert_eq!(awaited, vec![job]);
    }

    #[test]
    fn pending_wake_reads_record_names_and_ignores_past_due_rows() {
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        room.init("amo").unwrap();
        let now = chrono::Utc::now();
        let names = vec!["zed-cc".to_string()];
        SessionStore::for_mailroom(&room)
            .record(&sighting("s-1", &names, "/work", SessionEvent::Start), now)
            .unwrap();
        let schedule = |to: &str, at: chrono::DateTime<chrono::Utc>| {
            let mut envelope = room
                .compose(
                    &crate::Address::parse(to).unwrap(),
                    "me",
                    "wake".into(),
                    None,
                )
                .unwrap();
            envelope.deliver_at = Some(at.to_rfc3339());
            room.send(&envelope).unwrap();
        };

        assert_eq!(pending_wake(&room, "s-1", &[], now), None);
        schedule("zed-cc", now - chrono::Duration::minutes(5));
        assert_eq!(
            pending_wake(&room, "s-1", &[], now),
            None,
            "a past-due row nobody claimed is not a wake still coming"
        );
        let due = now + chrono::Duration::hours(1);
        schedule("zed-cc", due);
        let found = pending_wake(&room, "s-1", &[], now).expect("record name's wake");
        assert_eq!(found.timestamp(), due.timestamp());

        let native = vec!["zed-native".to_string()];
        let sooner = now + chrono::Duration::minutes(10);
        schedule("zed-native", sooner);
        let found = pending_wake(&room, "unrecorded", &native, now).expect("known name's wake");
        assert_eq!(found.timestamp(), sooner.timestamp());
        let found = pending_wake(&room, "s-1", &native, now).expect("soonest of both");
        assert_eq!(found.timestamp(), sooner.timestamp());
    }

    fn sighting<'a>(
        session_id: &'a str,
        names: &'a [String],
        cwd: &'a str,
        event: SessionEvent,
    ) -> SessionSighting<'a> {
        SessionSighting {
            session_id,
            names,
            cwd,
            entrypoint: Some("cli"),
            pid: Some(4242),
            event,
        }
    }

    fn record(session_id: &str, names: &[&str], pid: Option<u32>) -> SessionRecord {
        SessionRecord {
            session_id: session_id.into(),
            names: names.iter().map(|name| name.to_string()).collect(),
            cwd: "/work".into(),
            entrypoint: Some("cli".into()),
            pid,
            last_start_at: None,
            last_stop_at: None,
            updated_at: chrono::Utc::now().to_rfc3339(),
        }
    }

    #[test]
    fn record_writes_then_merges_names_and_stamps_events() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().join("sessions"));
        let now = chrono::Utc::now();
        let first = vec!["zed-1".to_string()];
        let written = store
            .record(&sighting("sid-1", &first, "/a", SessionEvent::Start), now)
            .unwrap();
        assert_eq!(written.names, vec!["zed-1".to_string()]);
        assert!(written.last_start_at.is_some() && written.last_stop_at.is_none());

        let second = vec!["zed-2".to_string(), "zed-1".to_string()];
        let mut stop = sighting("sid-1", &second, "/b", SessionEvent::Stop);
        stop.entrypoint = None;
        stop.pid = None;
        let merged = store
            .record(&stop, now + chrono::Duration::minutes(1))
            .unwrap();
        assert_eq!(merged.names, vec!["zed-1".to_string(), "zed-2".to_string()]);
        assert_eq!(merged.cwd, "/b", "the latest cwd wins");
        assert_eq!(
            merged.entrypoint.as_deref(),
            Some("cli"),
            "kept when unseen"
        );
        assert_eq!(merged.pid, Some(4242), "kept when unseen");
        assert!(merged.last_start_at.is_some() && merged.last_stop_at.is_some());
        assert_eq!(store.load("sid-1"), Some(merged.clone()));
        assert_eq!(store.find_by_inbox("zed-2"), Some(merged.clone()));
        assert_eq!(store.find_by_inbox("sid-1"), Some(merged));
        assert_eq!(store.find_by_inbox("zed-3"), None);
        let leftovers: Vec<_> = fs::read_dir(store.dir())
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "staging files never outlive a write");
    }

    #[test]
    fn record_refuses_unsafe_session_ids() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().join("sessions"));
        for hostile in ["../escape", "a/b", ".hidden", "", "-flag"] {
            assert!(
                store
                    .record(
                        &sighting(hostile, &[], "/a", SessionEvent::Start),
                        chrono::Utc::now()
                    )
                    .is_err(),
                "{hostile:?} must be refused"
            );
        }
        assert!(!dir.path().join("escape.json").exists());
    }

    #[test]
    fn prune_drops_only_records_past_retention() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().join("sessions"));
        let now = chrono::Utc::now();
        let old = now - chrono::Duration::days(15);
        store
            .record(&sighting("sid-old", &[], "/a", SessionEvent::Stop), old)
            .unwrap();
        store
            .record(&sighting("sid-new", &[], "/a", SessionEvent::Stop), now)
            .unwrap();
        assert!(
            store.load("sid-old").is_none(),
            "the newer write pruned the expired record"
        );
        assert!(store.load("sid-new").is_some());
        store
            .record(
                &sighting("sid-week", &[], "/a", SessionEvent::Stop),
                now - chrono::Duration::days(8),
            )
            .unwrap();
        assert_eq!(store.prune(now, SESSION_RETENTION), 0);
        assert!(
            store.load("sid-week").is_some(),
            "retention is at least 7 days"
        );
    }

    #[test]
    fn dead_needs_every_claimer_gone() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("claude-sessions");
        let waiters = dir.path().join("waiters");
        fs::create_dir_all(&sessions).unwrap();
        fs::create_dir_all(&waiters).unwrap();
        let alive = |pid: u32| pid == 7;
        let probe = ClaimerProbe {
            claude_sessions_dir: sessions.clone(),
            waiters_dir: waiters.clone(),
            process_alive: &alive,
        };
        let now = chrono::Utc::now();
        let dead = record("sid-1", &["zed-1"], Some(99));
        assert!(probe.is_dead(&dead, now));

        let live_pid = record("sid-1", &["zed-1"], Some(7));
        assert_eq!(
            probe.live_claimer(&live_pid, now),
            Some(LiveClaimer::RecordedPid(7))
        );

        let session_file = sessions.join("123.json");
        fs::write(&session_file, r#"{"pid":123,"sessionId":"sid-1"}"#).unwrap();
        assert_eq!(
            probe.live_claimer(&dead, now),
            Some(LiveClaimer::ClaudeSession(session_file.clone()))
        );
        fs::remove_file(&session_file).unwrap();

        let lock = waiters.join("zed-1.lock");
        fs::write(&lock, "token 7").unwrap();
        assert_eq!(
            probe.live_claimer(&dead, now),
            Some(LiveClaimer::WaiterLock(lock.clone()))
        );
        fs::write(&lock, "token 99").unwrap();
        assert!(
            probe.is_dead(&dead, now),
            "a lock whose waiter died is stale"
        );
        fs::write(&lock, "legacy-token").unwrap();
        assert!(!probe.is_dead(&dead, now), "a fresh legacy lock stays live");
        assert!(
            probe.is_dead(&dead, now + chrono::Duration::days(8)),
            "a legacy lock past the waiter ceiling is stale"
        );
    }
}
