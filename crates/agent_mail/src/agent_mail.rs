//! Cross-machine mail between coding agents (Claude Code sessions, Zed agents).
//!
//! Each rig keeps a maildir under `~/.agent-mail/inbox/<name>/{tmp,new,cur}`.
//! Sending to another rig runs `<bin> deliver <base64url envelope>` there over
//! SSH (Tailscale/LAN), so no daemon or open port is needed: the trust boundary
//! is the SSH key auth the rigs already have. Receiving is a cheap directory
//! scan, done by Claude Code hooks or by `agent-mail recv`.

pub mod awaited_jobs;
pub mod boss;
mod bounded;
pub mod branch_upkeep;
pub mod census;
pub mod executor_driver;
mod handoff;
pub mod jobs;
pub mod mirror;
pub mod provider_route;
pub mod registered;
pub mod relaunch;
pub mod rig;
pub mod session_record;
pub mod sync;
pub mod tenant;
#[cfg(feature = "tui")]
pub mod tui;
pub mod verify;
pub mod watch;
pub mod windows_task;
pub mod witness;
pub mod zed_wake;

use anyhow::{Context as _, Result, anyhow, bail};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::io::{BufRead as _, BufReader, ErrorKind, Read as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant, SystemTime};

/// Inbox shared by every agent on a rig: `*@rig` goes here, first claimer wins.
pub const ANY_NAME: &str = "_any";
/// Broadcast inbox: `all@rig` reaches every agent on the rig. Never claimed;
/// each reader keeps its own cursor, so each agent sees each broadcast once.
pub const ALL_NAME: &str = "_all";
/// A reader with no cursor yet (a new session) still sees broadcasts this recent.
const BROADCAST_LOOKBACK: chrono::Duration = chrono::Duration::minutes(10);
pub const MAX_BODY_BYTES: usize = 16 * 1024;
const MAX_NAME_LEN: usize = 64;
const CLAIMED_RETENTION: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const WAIT_POLL: Duration = Duration::from_millis(500);
/// Issue 150: the waiter's claim spool, `delivering/<cli pid>_<id>.json`.
const DELIVERING_DIR: &str = "delivering";
/// Issue 1284: a scheduled wake claimed into `cur/` and left there longer
/// than this was never rendered — the silent-vanish class (witness wake
/// `01a29885` sat claimed for days past its due). Requeued to `new/` loudly;
/// the worst case re-fires a wake a day late, which is noise, while the
/// alternative is a wake that never fires at all.
const CLAIMED_WAKE_STALE: Duration = Duration::from_secs(24 * 60 * 60);
/// How long a rewake may take to show up in the transcript before its row
/// counts as dropped and goes back to `new/`.
const DELIVERY_CONFIRM_GRACE: Duration = Duration::from_secs(60);

/// How long after its claim a wake is still checked for its delivery ack. A
/// delivered wake runs a turn, so its next hook normally comes within minutes.
const WAKE_ACK_WINDOW: Duration = Duration::from_secs(60 * 60);
/// Delivered mail sits near the end of the transcript; long sessions make
/// the whole file tens of megabytes.
const TRANSCRIPT_TAIL_BYTES: u64 = 8 * 1024 * 1024;
// Long enough to sleep through a multi-day scheduled wake; the waiter also
// exits as soon as its session dies.
const WAIT_MAX: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const SSH_TIMEOUT: Duration = Duration::from_secs(20);
const OUTBOX_FIRST_RETRY: Duration = Duration::from_secs(30);
const OUTBOX_MAX_RETRY: Duration = Duration::from_secs(15 * 60);
const OUTBOX_FLUSH_EVERY: Duration = Duration::from_secs(60);
/// A `sending/` claim older than this belongs to a flusher that died mid-send.
const STALE_SEND: Duration = Duration::from_secs(5 * 60);
/// Set (to anything) in a headless relaunch run (issue 096 A(ii) item 5):
/// the Stop hook's `--wait` branch records its sensors and returns instead of
/// blocking, so the run can exit. Every injecting hook still claims mail.
pub const HOOK_NO_WAIT_ENV: &str = "AGENT_MAIL_HOOK_NO_WAIT";
/// A liveness entry older than this is stale (the native poller refreshes its
/// entries well inside this window; a dead Zed goes stale and `*@rig`
/// resolution falls back to the shared `_any` inbox).
const LIVE_FRESH: Duration = Duration::from_secs(15);
/// How often a poller should refresh its liveness entries.
pub const LIVE_REFRESH: Duration = Duration::from_secs(5);

/// A `Command` that never opens a console window. Zed (a GUI app) calls into
/// this crate for rig probes, and on Windows every console child of a GUI
/// process (ssh, tasklist, git, ...) otherwise flashes its own window.
// agent-mail is a runtime-free std binary; the smol-preferring lint targets async gpui code.
#[allow(clippy::disallowed_methods)]
pub(crate) fn command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    #[allow(unused_mut)]
    let mut command = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

/// How a recipient's poller should deliver mail that arrives mid-turn
/// (agent-mail issue 046): `urgent` preempts the running turn; `steering` and
/// `queued` (the default) end it at the next message boundary and deliver
/// then (issue 105 — a busy park until the natural end read as a swallow
/// under fleet turn lengths). `fyi` additionally never wakes anyone: it is
/// parked and read at the recipient's next natural turn end, so broadcasts
/// stay cheap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MailMode {
    Urgent,
    Steering,
    Fyi,
    /// Also the fallback for mode values an older binary doesn't know (a
    /// newer sender's enum variant): boundary delivery instead of a dropped
    /// envelope while rigs run mixed versions.
    #[default]
    #[serde(other)]
    Queued,
}

impl MailMode {
    pub fn parse(text: &str) -> Result<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "urgent" => Ok(Self::Urgent),
            "steering" => Ok(Self::Steering),
            "fyi" => Ok(Self::Fyi),
            "queued" => Ok(Self::Queued),
            other => bail!("unknown mode {other:?}; expected urgent, steering, fyi or queued"),
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Urgent => "urgent",
            Self::Steering => "steering",
            Self::Fyi => "fyi",
            Self::Queued => "queued",
        }
    }

    fn is_default(&self) -> bool {
        *self == Self::Queued
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Envelope {
    pub id: String,
    pub from: String,
    pub to: String,
    pub sent_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
    /// RFC 3339; set for scheduled mail, which stays out of the inbox until then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deliver_at: Option<String>,
    /// How the recipient delivers mid-turn mail (issue 046). Queued is the
    /// default and is left off the wire, so old payloads decode unchanged.
    #[serde(default, skip_serializing_if = "MailMode::is_default")]
    pub mode: MailMode,
    /// `send --via-boss` (issue 146): `*@rig` mail no live agent can take
    /// goes to the boss inbox instead of parking in `_any`. A receiver that
    /// predates the field ignores it and parks the mail in `_any`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub via_boss: bool,
    /// `send *@rig --provider <p>` (issue 146): only a live agent of this
    /// provider may take the mail; with none, it parks as unclaimable. A
    /// receiver that predates the field resolves across every provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<census::Provider>,
    /// Issue 1284: set at delivery ack when a scheduled wake was served
    /// after its due time — seconds past `deliver_at`. A late wake may carry
    /// superseded work, so consumers re-derive the premise from source
    /// before acting; the delivery-ack view surfaces fresh late acks.
    /// Payloads written before the field decode unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivered_late_secs: Option<i64>,
    pub body: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Address {
    pub name: String,
    pub rig: Option<String>,
}

impl Address {
    /// `name@rig`, `name` (this rig), `*@rig` or `@rig` (any agent on that rig).
    pub fn parse(text: &str) -> Result<Self> {
        let (name, rig) = match text.rsplit_once('@') {
            Some((name, rig)) => (name, Some(rig)),
            None => (text, None),
        };
        let name = match name {
            "" | "*" => ANY_NAME.to_string(),
            "all" => ALL_NAME.to_string(),
            name => validate_name(name)?.to_string(),
        };
        let rig = rig.map(validate_name).transpose()?.map(str::to_string);
        Ok(Self { name, rig })
    }

    pub fn display_with(&self, self_rig: &str) -> String {
        let name = match self.name.as_str() {
            ANY_NAME => "*",
            ALL_NAME => "all",
            name => name,
        };
        format!("{name}@{}", self.rig.as_deref().unwrap_or(self_rig))
    }

    /// Whether this address broadcasts to every agent on a rig (`all@rig`).
    pub fn is_broadcast(&self) -> bool {
        self.name == ALL_NAME
    }
}

/// `all@rig` is an N-agent blast: every live agent claims it and starts a
/// turn, so a fleet of five pays five turns for one FYI and another N turns
/// replying. Wake-capable broadcasts must say so explicitly; the default
/// (queued) blast is refused so nobody burns a fleet by accident — fyi covers
/// "when you're free, everyone read this" without waking anyone.
pub fn ensure_broadcast_mode(address: &Address, mode: MailMode) -> Result<()> {
    if !address.is_broadcast() || mode != MailMode::Queued {
        return Ok(());
    }
    bail!(
        "refusing all@ broadcast with mode queued: every live agent on the rig \
         would wake and start a turn. Re-send with `--mode fyi` (no wake: each \
         agent reads it at its next turn boundary — right for FYIs), or \
         `--mode urgent`/`--mode steering` (only for critical fleet-wide \
         incidents), or target one agent (`*@rig` takes a single free agent)"
    )
}

/// One way to reach a rig. A plain string is a direct SSH destination;
/// `{"target": ..., "jump": ...}` dials `target` through a jump host
/// (`ssh -o ProxyJump=<jump>`), for rigs reachable only via a neighbor
/// (bmo's thunderbolt bridge through amo). Routes are tried in order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SshRoute {
    Direct(String),
    Jumped { target: String, jump: String },
}

impl SshRoute {
    pub fn target(&self) -> &str {
        match self {
            SshRoute::Direct(target) | SshRoute::Jumped { target, .. } => target,
        }
    }

    pub fn jump(&self) -> Option<&str> {
        match self {
            SshRoute::Direct(_) => None,
            SshRoute::Jumped { jump, .. } => Some(jump),
        }
    }

    /// Short label for humans: `host` or `host via <rig>`, user@ stripped and
    /// the jump host replaced by the rig name that owns it when known.
    pub fn label(&self, rigs: &Rigs) -> String {
        let host = |target: &str| {
            target
                .rsplit_once('@')
                .map(|(_, host)| host)
                .unwrap_or(target)
                .to_string()
        };
        match self {
            SshRoute::Direct(target) => host(target),
            SshRoute::Jumped { target, .. } => {
                format!(
                    "{} via {}",
                    host(target),
                    self.via_label(rigs).unwrap_or_default()
                )
            }
        }
    }

    /// The jump this route rides, resolved to the rig that owns the jump host
    /// (`amo`) when one does; `None` for direct routes.
    pub fn via_label(&self, rigs: &Rigs) -> Option<String> {
        let jump = self.jump()?;
        let owner = rigs
            .rigs
            .iter()
            .find(|(_, rig)| {
                rig.ssh
                    .iter()
                    .any(|route| route.target() == jump || route.to_string() == *jump)
            })
            .map(|(name, _)| name.as_str());
        Some(owner.unwrap_or(jump).to_string())
    }
}

impl std::fmt::Display for SshRoute {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SshRoute::Direct(target) => f.write_str(target),
            SshRoute::Jumped { target, jump } => write!(f, "{target} via {jump}"),
        }
    }
}

impl AsRef<str> for SshRoute {
    fn as_ref(&self) -> &str {
        self.target()
    }
}

impl AsRef<OsStr> for SshRoute {
    fn as_ref(&self) -> &OsStr {
        self.target().as_ref()
    }
}

/// What a `--as NAME` spelling on the read/maintenance commands
/// (`recv`/`peek`/`scheduled`) names. A `*@<rig>` recipient parks in the
/// shared `_any` inbox when no wakeable candidate takes it, so that
/// spelling names the park, not a per-agent inbox — the broadcast litter
/// that piles up there had no CLI path out (katgpt-rs issue 1284 row 7).
/// Everything else validates as a plain inbox name.
pub fn resolve_reader_name(name: &str) -> Result<&str> {
    if let Some(rig) = name.strip_prefix("*@") {
        if rig.is_empty() {
            bail!("invalid name {name:?}: the rig part after '*@' is empty");
        }
        return Ok(ANY_NAME);
    }
    validate_name(name)
}

/// Names become directory names, so this is the path-traversal guard.
pub fn validate_name(name: &str) -> Result<&str> {
    let well_formed = !name.is_empty()
        && name.len() <= MAX_NAME_LEN
        && !name.starts_with('.')
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'));
    match well_formed {
        true => Ok(name),
        false => bail!(
            "invalid name {name:?}: use 1-{MAX_NAME_LEN} of [A-Za-z0-9._-], not starting with '.' or '-'"
        ),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Rig {
    /// SSH routes, tried in order (LAN before Tailscale before jump-hosted).
    /// A plain string dials directly; `{"target", "jump"}` goes through a
    /// jump host (see [`SshRoute`]).
    pub ssh: Vec<SshRoute>,
    /// `agent-mail` path on that rig; non-interactive SSH often lacks ~/.cargo/bin on PATH.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bin: Option<String>,
    /// What the rig is for (shown by `rig status`), e.g. `builder`, `runner`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// `false` keeps every job off this rig (an orchestrator laptop).
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub accepts_jobs: bool,
    /// What jobs may require of it (`cuda`, `metal`, `zed`, ...).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub caps: Vec<String>,
    /// Per-tenant limits on this rig (issue 088), keyed by tenant name. Absent
    /// on unconfigured rigs — an old `rigs.json` decodes unchanged, and
    /// `init` never writes the key back for them.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tenant_quotas: tenant::TenantQuotas,
    /// Issue 139: the cap on concurrently-running Shared jobs. Absent on
    /// unconfigured rigs — decodes `None` and reads as
    /// [`crate::jobs::DEFAULT_MAX_SHARED_SEATS`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_shared_seats: Option<usize>,
    /// The cap on concurrently-running LENDING exclusives (isolated seats
    /// stay concurrency-1 by contract). Absent decodes `None` and reads as
    /// [`crate::jobs::DEFAULT_MAX_EXCLUSIVE_SEATS`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_exclusive_seats: Option<usize>,
    /// Issue 151: where this rig keeps its clones, e.g. `E:/git` on the 4090
    /// instead of the historical `$HOME/git`. Read twice: the submit-time
    /// resolvability probe interpolates it into the command it runs THERE,
    /// and the job runner prepends it to the worktree root search path. A
    /// shell expression (`$HOME/git` stays valid) without quotes or spaces;
    /// absent decodes `None` and everything reads `$HOME/git` as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_root: Option<String>,
}

impl Default for Rig {
    fn default() -> Self {
        Self {
            ssh: Vec::new(),
            bin: None,
            role: None,
            accepts_jobs: true,
            caps: Vec::new(),
            tenant_quotas: BTreeMap::new(),
            max_shared_seats: None,
            max_exclusive_seats: None,
            git_root: None,
        }
    }
}

fn default_true() -> bool {
    true
}

fn is_true(value: &bool) -> bool {
    *value
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Rigs {
    #[serde(rename = "self")]
    pub self_rig: String,
    #[serde(default)]
    pub rigs: BTreeMap<String, Rig>,
    /// The rig whose watchdog orchestrates the others (plan 048).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orchestrator: Option<String>,
}

#[derive(Debug)]
pub struct SendReport {
    pub id: String,
    pub to: String,
    pub via: Option<String>,
    /// Set when the rig was unreachable: the message waits in the outbox and
    /// is retried by [`Mailroom::flush_outbox`]; this is why it could not go now.
    pub queued: Option<String>,
    /// Where deliver-time resolution filed the mail (issues 046/146): every
    /// `*@rig` send, and a forwarded name. `None` when the target named an
    /// agent's inbox directly.
    pub resolved_to: Option<Resolution>,
    pub elapsed: Duration,
}

/// One liveness-registry entry (issue 046): a poller's statement that
/// `name` is a live agent thread right now, with how it is behaving.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveAgent {
    pub name: String,
    /// `"idle"` or `"generating"`.
    pub status: String,
    /// `"thread"` (top-level) or `"subagent"`.
    pub kind: String,
    /// RFC 3339 write time; entries older than [`LIVE_FRESH`] are stale.
    pub updated_at: String,
    /// Which model account the thread burns (issue 143). Entries written
    /// before it are the native poller's: GLM.
    #[serde(default = "default_live_provider")]
    pub provider: census::Provider,
}

fn default_live_provider() -> census::Provider {
    census::Provider::Glm
}

fn live_rank(agent: &LiveAgent) -> u8 {
    match (agent.status.as_str(), agent.kind.as_str()) {
        ("idle", "thread") => 0,
        ("idle", _) => 1,
        (_, "thread") => 2,
        _ => 3,
    }
}

fn parse_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Option<T> {
    let bytes = fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// `*@rig` mail no live wakeable entry could take: parked in `_any` for the
/// first claimant (issue 146).
pub const NO_WAKEABLE_CANDIDATE: &str = "no-wakeable-candidate";

/// The fleet boss's work-routing inbox: it drains what lands here every tick.
pub const BOSS_INBOX: &str = "boss";

/// Where deliver-time resolution filed a mail (issues 046/146).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolution {
    pub inbox: String,
    /// The provider of the live entry that took `*@rig` mail; `None` for a
    /// forward, a park in `_any`, or a receipt from an older receiver.
    pub provider: Option<census::Provider>,
    /// Why the mail did not reach a specific agent, e.g.
    /// [`NO_WAKEABLE_CANDIDATE`].
    pub reason: Option<String>,
    /// How many forwards the mail followed from the addressed name; 0 when it
    /// followed none, or when an older receiver did not say. The end of a
    /// chain is the last *linked* continuation, which is not proof that it is
    /// the session the sender means (issue 155).
    pub forward_hops: usize,
}

impl Resolution {
    fn forwarded(inbox: String, forward_hops: usize) -> Self {
        Self {
            inbox,
            provider: None,
            reason: None,
            forward_hops,
        }
    }

    /// What wakes the inbox that took the mail: the receipt promises a wake
    /// only where a live writer vouches for one.
    pub fn wake_path(&self) -> Option<&'static str> {
        self.provider.map(|provider| match provider {
            census::Provider::Glm => "zed-native mail bridge",
            census::Provider::Claude => "claude waiter hook",
            census::Provider::Codex => "zed codex thread watch",
        })
    }

    /// The `deliver` command's receipt lines, read back by
    /// [`resolution_from_lines`]. `resolved-to` stays first and alone for
    /// senders that predate the other two.
    pub fn wire_lines(&self) -> Vec<String> {
        let mut lines = vec![format!("resolved-to {}", self.inbox)];
        if let Some(provider) = self.provider {
            lines.push(format!("resolved-provider {}", provider.as_str()));
        }
        if let Some(reason) = &self.reason {
            lines.push(format!("resolved-reason {reason}"));
        }
        if self.forward_hops > 0 {
            lines.push(format!("resolved-hops {}", self.forward_hops));
        }
        lines
    }
}

fn resolution_from_lines(lines: &[String]) -> Option<Resolution> {
    let value = |prefix: &str| {
        lines
            .iter()
            .rev()
            .find_map(|line| line.strip_prefix(prefix).map(str::trim))
    };
    let inbox = value("resolved-to ").filter(|name| validate_name(name).is_ok())?;
    Some(Resolution {
        inbox: inbox.to_string(),
        provider: value("resolved-provider ").and_then(census::Provider::parse),
        reason: value("resolved-reason ")
            .filter(|reason| validate_name(reason).is_ok())
            .map(str::to_string),
        forward_hops: value("resolved-hops ")
            .and_then(|hops| hops.parse().ok())
            .unwrap_or(0),
    })
}

#[derive(Debug, Default)]
pub struct FlushReport {
    pub delivered: usize,
    pub pending: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct InboxCount {
    pub name: String,
    pub pending: usize,
    pub scheduled: usize,
    /// The pending envelopes themselves (newest first), so read-only viewers
    /// (the Zed panel) can show an inbox's mail without claiming it.
    pub messages: Vec<Envelope>,
}

/// Read-only view of a rig's mail for the terminal UI and the Zed panel.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MailboxSummary {
    pub inboxes: Vec<InboxCount>,
    /// Newest pending (unclaimed) messages across inboxes.
    pub pending: Vec<Envelope>,
    /// Newest broadcasts (`all@rig`).
    pub broadcasts: Vec<Envelope>,
    pub outbox: Vec<(String, usize)>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct HookOutcome {
    pub stdout: Option<String>,
    pub stderr: Option<String>,
    pub exit_code: i32,
}

/// Issue 1284: the delivery-ack view of a wake — armed (waiting in `later/`),
/// claimed-but-unconfirmed (a claimer holds it in `delivering/` or `cur/` and
/// no scan can prove it reached a turn), dead-lettered (`dead/`). The silent
/// vanish class is a row sitting claimed forever; this view makes it
/// greppable and countable.
#[derive(Debug, Default)]
pub struct ScheduledStates {
    pub armed: Vec<Envelope>,
    pub claimed: Vec<Envelope>,
    pub dead: Vec<Envelope>,
    /// Issue 1284: acked wakes stamped `delivered_late_secs`, bounded to
    /// rows modified within [`CLAIMED_WAKE_STALE`] so the view cannot grow
    /// without limit (the delivered pile keeps every acked row forever).
    pub delivered_late: Vec<Envelope>,
}

#[derive(Deserialize)]
struct HookInput {
    session_id: Option<String>,
    hook_event_name: Option<String>,
    #[serde(default)]
    transcript_path: Option<PathBuf>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    source: Option<String>,
}

/// The mailroom's time source. Production rooms read the wall clock; tests
/// inject a stepped clock so due-ness is decided by the same time the
/// scheduling lane reads instead of racing a real-clock window.
pub type MailClock = Arc<dyn Fn() -> chrono::DateTime<chrono::Utc> + Send + Sync>;

pub struct Mailroom {
    home: PathBuf,
    clock: MailClock,
}

impl Mailroom {
    pub fn new(home: PathBuf) -> Self {
        Self::with_clock(home, Arc::new(chrono::Utc::now))
    }

    pub fn with_clock(home: PathBuf, clock: MailClock) -> Self {
        Self { home, clock }
    }

    /// "Now" for the scheduling lane: `deliver`'s future filter,
    /// `promote_due`, and the bridge's arm-after horizon. Everything else
    /// (liveness stamps, outbox backoff, broadcast lookback) keeps the real
    /// clock.
    pub fn now(&self) -> chrono::DateTime<chrono::Utc> {
        (self.clock)()
    }

    pub fn from_env() -> Result<Self> {
        match std::env::var_os("AGENT_MAIL_HOME") {
            Some(home) => Ok(Self::new(PathBuf::from(home))),
            None => Ok(Self::new(home_dir()?.join(".agent-mail"))),
        }
    }

    pub fn home(&self) -> &Path {
        &self.home
    }

    fn inbox(&self, name: &str) -> PathBuf {
        self.home.join("inbox").join(name)
    }

    fn rigs_path(&self) -> PathBuf {
        self.home.join("rigs.json")
    }

    pub fn rigs(&self) -> Result<Rigs> {
        let path = self.rigs_path();
        let text = fs::read_to_string(&path).with_context(|| {
            format!(
                "reading {} (run `agent-mail init <this-rig-name>` first)",
                path.display()
            )
        })?;
        let mut rigs: Rigs =
            serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        if let Ok(rig) = std::env::var("AGENT_MAIL_RIG") {
            rigs.self_rig = rig;
        }
        validate_name(&rigs.self_rig)?;
        Ok(rigs)
    }

    pub fn init(&self, self_rig: &str) -> Result<PathBuf> {
        validate_name(self_rig)?;
        let path = self.rigs_path();
        let mut rigs = match fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str(&text)
                .with_context(|| format!("parsing {}", path.display()))?,
            Err(error) if error.kind() == ErrorKind::NotFound => Rigs::default(),
            Err(error) => return Err(error).context(format!("reading {}", path.display())),
        };
        rigs.self_rig = self_rig.to_string();
        fs::create_dir_all(&self.home)?;
        fs::write(&path, serde_json::to_string_pretty(&rigs)? + "\n")?;
        Ok(path)
    }

    fn live_dir(&self) -> PathBuf {
        self.home.join("live")
    }

    /// Records that `name` is a live agent thread right now (issue 046
    /// `*@rig` resolution). Pollers call this every [`LIVE_REFRESH`]; a dead
    /// poller's entries age past [`LIVE_FRESH`] and stop resolving. Each
    /// writer names the provider its threads burn (issues 143/146): `*@rig`
    /// ranks lanes by it, so no writer may default it.
    pub fn write_live_entry(
        &self,
        name: &str,
        status: &str,
        kind: &str,
        provider: census::Provider,
    ) {
        let Ok(name) = validate_name(name) else {
            return;
        };
        let entry = LiveAgent {
            name: name.to_string(),
            status: status.to_string(),
            kind: kind.to_string(),
            updated_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            provider,
        };
        if fs::create_dir_all(self.live_dir()).is_ok()
            && let Ok(json) = serde_json::to_vec(&entry)
        {
            let _ = fs::write(self.live_dir().join(format!("{name}.json")), json);
        }
    }

    /// Withdraws `name` from `*@rig` resolution at once (a waking waiter's
    /// session is about to generate; issue 143).
    pub fn remove_live_entry(&self, name: &str) {
        if let Ok(name) = validate_name(name) {
            fs::remove_file(self.live_dir().join(format!("{name}.json"))).ok();
        }
    }

    /// Removes liveness entries stale past [`LIVE_FRESH`] (their poller died).
    pub fn prune_stale_live_entries(&self) {
        let Ok(entries) = fs::read_dir(self.live_dir()) else {
            return;
        };
        let now = SystemTime::now();
        for entry in entries.flatten() {
            let stale = entry
                .metadata()
                .ok()
                .and_then(|metadata| metadata.modified().ok())
                .and_then(|modified| now.duration_since(modified).ok())
                .is_some_and(|age| age > LIVE_FRESH)
                || entry.metadata().is_err();
            if stale {
                fs::remove_file(entry.path()).ok();
            }
        }
    }

    /// Fresh liveness entries, best `*@rig` candidate first: by provider
    /// preference (issue 143 — Codex, then Claude while the route gate leaves room — 75 % left by default, issue 144 — and
    /// their lane has room, then GLM, then the spent providers), then idle
    /// top-level threads, idle subagents, busy top-level threads, busy
    /// subagents; newest write first within a class.
    pub fn live_agents(&self) -> Vec<LiveAgent> {
        let Ok(entries) = fs::read_dir(self.live_dir()) else {
            return Vec::new();
        };
        let mut agents: Vec<LiveAgent> = entries
            .flatten()
            .filter_map(|entry| parse_json::<LiveAgent>(&entry.path()))
            .filter(|agent| {
                validate_name(&agent.name).is_ok()
                    && chrono::DateTime::parse_from_rfc3339(&agent.updated_at)
                        .map(|written| {
                            chrono::Utc::now()
                                .signed_duration_since(written)
                                .num_milliseconds() as u128
                                <= LIVE_FRESH.as_millis()
                        })
                        .unwrap_or(false)
            })
            .collect();
        let route = provider_route::RouteInputs::load(&self.home, self.now().timestamp());
        agents.sort_by(|left, right| {
            route
                .rank(left.provider)
                .cmp(&route.rank(right.provider))
                .then(live_rank(left).cmp(&live_rank(right)))
                .then(right.updated_at.cmp(&left.updated_at))
        });
        agents
    }

    /// Atomic maildir delivery: readers only ever see complete files in `new/`.
    /// Scheduled mail waits in `later/<due unix ms>_<id>.json` instead; every
    /// inbox scan promotes what is due, so whatever already polls the inbox
    /// (the Claude waiter hook, Zed's poller) delivers it on time without a
    /// scheduler process.
    /// Files a `*@rig` envelope into the best live inbox when the liveness
    /// registry has a fresh entry, else into the shared `_any` inbox to be
    /// claimed. Every `*@rig` delivery returns a typed receipt, a park in
    /// `_any` included (issue 146), as does a forwarded name.
    pub fn deliver(&self, envelope: &Envelope) -> Result<Option<Resolution>> {
        let address = Address::parse(&envelope.to)?;
        validate_name(&envelope.id)?;
        let due = envelope
            .deliver_at
            .as_deref()
            .map(|at| {
                chrono::DateTime::parse_from_rfc3339(at)
                    .with_context(|| format!("invalid deliver_at {at:?}"))
            })
            .transpose()?
            .filter(|due| *due > self.now());
        let (inbox_name, resolved) = match address.name.as_str() {
            ANY_NAME => match self.live_agents().into_iter().find(|agent| {
                envelope
                    .provider
                    .is_none_or(|wanted| agent.provider == wanted)
            }) {
                Some(agent) => {
                    // Registry names are re-validated: they become directory names.
                    let inbox = validate_name(&agent.name)?.to_string();
                    let resolution = Resolution {
                        inbox: inbox.clone(),
                        provider: Some(agent.provider),
                        reason: None,
                        forward_hops: 0,
                    };
                    (inbox, Some(resolution))
                }
                None => {
                    let inbox = if envelope.via_boss {
                        BOSS_INBOX
                    } else {
                        ANY_NAME
                    };
                    let resolution = Resolution {
                        inbox: inbox.to_string(),
                        provider: None,
                        reason: Some(NO_WAKEABLE_CANDIDATE.to_string()),
                        forward_hops: 0,
                    };
                    (inbox.to_string(), Some(resolution))
                }
            },
            name => {
                let (inbox, forward_hops) = self.resolve_forward(name);
                let resolved = match self.registration(&inbox) {
                    // Mail is never dropped: it waits for the next holder.
                    Some(registration) if !registration.is_live() => Some(Resolution {
                        inbox: inbox.clone(),
                        provider: None,
                        reason: Some(registered::REGISTERED_OWNER_NOT_LIVE.to_string()),
                        forward_hops,
                    }),
                    _ => (forward_hops > 0)
                        .then(|| Resolution::forwarded(inbox.clone(), forward_hops)),
                };
                (inbox, resolved)
            }
        };
        // `*@rig` may resolve to a different inbox on each attempt, so the
        // at-least-once outbox retry dedups across every inbox, not just the
        // resolved one.
        if inbox_name != address.name
            && self.envelope_held_anywhere(&format!("{}.json", envelope.id))
        {
            return Ok(resolved);
        }
        let inbox = self.inbox(&inbox_name);
        for sub in ["tmp", "new", "cur", "later"] {
            fs::create_dir_all(inbox.join(sub))?;
        }
        let file_name = format!("{}.json", envelope.id);
        // Outbox retries are at-least-once (a send can land just before its
        // connection drops), so a redelivered id is dropped here.
        let already_held = inbox.join("new").join(&file_name).exists()
            || inbox.join("cur").join(&file_name).exists()
            || [Path::new("later"), Path::new(DELIVERING_DIR)]
                .iter()
                .any(|sub| {
                    fs::read_dir(inbox.join(sub)).is_ok_and(|entries| {
                        entries.flatten().any(|entry| {
                            entry
                                .file_name()
                                .to_str()
                                .is_some_and(|name| name.ends_with(&format!("_{file_name}")))
                        })
                    })
                });
        if already_held {
            return Ok(resolved);
        }
        let staged = inbox.join("tmp").join(&file_name);
        fs::write(&staged, serde_json::to_vec(envelope)?)?;
        let target = match due {
            Some(due) => inbox
                .join("later")
                .join(format!("{}_{file_name}", due.timestamp_millis())),
            None => inbox.join("new").join(&file_name),
        };
        fs::rename(&staged, target)?;
        if due.is_none() {
            awaited_jobs::settle(&self.home, &inbox_name, &envelope.body);
        }
        // Scheduled mail on Windows needs the zed-wake driver: without a
        // per-minute tick, `later/` only promotes when some inbox scan
        // happens to run (issue 072). Re-arming on every scheduled delivery
        // is the self-heal; everywhere else this is a compile-time no-op.
        if due.is_some() && cfg!(windows) {
            windows_task::ensure_zed_wake_driver_warn();
        }
        prune_claimed(&inbox.join("cur"));
        if address.name == ALL_NAME {
            // Broadcasts stay in new/ (never claimed), so age them out here.
            prune_claimed(&inbox.join("new"));
        }
        Ok(resolved)
    }

    /// Whether any inbox on this rig already holds `file_name` (new/, cur/
    /// or a scheduled later/ copy).
    fn envelope_held_anywhere(&self, file_name: &str) -> bool {
        let Ok(inboxes) = fs::read_dir(self.home.join("inbox")) else {
            return false;
        };
        inboxes.flatten().any(|inbox| {
            let dir = inbox.path();
            ["new", "cur", "later", DELIVERING_DIR]
                .into_iter()
                .any(|sub| {
                    fs::read_dir(dir.join(sub)).is_ok_and(|entries| {
                        entries.flatten().any(|entry| {
                            entry.file_name().to_str().is_some_and(|name| {
                                name == file_name || name.ends_with(&format!("_{file_name}"))
                            })
                        })
                    })
                })
        })
    }

    /// What is waiting in this rig's mailboxes, read-only: viewers (the
    /// terminal UI, the Zed panel) must never claim mail meant for agents.
    pub fn mailbox_summary(&self, recent: usize) -> MailboxSummary {
        let mut inboxes = Vec::new();
        let mut latest = Vec::new();
        if let Ok(entries) = fs::read_dir(self.home.join("inbox")) {
            for entry in entries.flatten() {
                let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                    continue;
                };
                if name == ALL_NAME {
                    continue;
                }
                let names = [name.clone()];
                let pending = self.peek(&names);
                let scheduled = self.scheduled(&names).len();
                if !pending.is_empty() || scheduled > 0 {
                    let mut messages = pending.clone();
                    messages.sort_by(|a, b| b.sent_at.cmp(&a.sent_at));
                    inboxes.push(InboxCount {
                        name: name.clone(),
                        pending: pending.len(),
                        scheduled,
                        messages,
                    });
                }
                latest.extend(pending);
            }
        }
        inboxes.sort_by(|a, b| a.name.cmp(&b.name));
        let mut broadcasts: Vec<Envelope> = self
            .pending_files(&[ALL_NAME.to_string()])
            .iter()
            .filter_map(|path| read_envelope(path).ok())
            .collect();
        broadcasts.sort_by(|a, b| b.sent_at.cmp(&a.sent_at));
        broadcasts.truncate(recent);
        latest.sort_by(|a, b| b.sent_at.cmp(&a.sent_at));
        latest.truncate(recent);
        MailboxSummary {
            inboxes,
            pending: latest,
            broadcasts,
            outbox: self
                .outbox_status()
                .into_iter()
                .map(|(rig, count, _)| (rig, count))
                .collect(),
        }
    }

    /// Broadcasts `reader` has not seen yet, oldest first, plus the newest
    /// `sent_at` among them (the cursor to store once they are delivered).
    fn unseen_broadcasts(&self, reader: &str) -> (Vec<Envelope>, Option<String>) {
        let inbox = self.inbox(ALL_NAME);
        let cursor = fs::read_to_string(inbox.join("seen").join(reader))
            .ok()
            .map(|cursor| cursor.trim().to_string())
            .unwrap_or_else(|| {
                (chrono::Utc::now() - BROADCAST_LOOKBACK)
                    .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
            });
        let mut unseen: Vec<Envelope> = self
            .pending_files(&[ALL_NAME.to_string()])
            .iter()
            .filter_map(|path| read_envelope(path).ok())
            .filter(|envelope| envelope.sent_at > cursor)
            .collect();
        unseen.sort_by(|a, b| a.sent_at.cmp(&b.sent_at));
        let newest = unseen.last().map(|envelope| envelope.sent_at.clone());
        let own = format!("{reader}@");
        unseen.retain(|envelope| !envelope.from.starts_with(&own));
        (unseen, newest)
    }

    pub fn peek_broadcasts(&self, reader: &str) -> Vec<Envelope> {
        match validate_name(reader) {
            Ok(reader) => self.unseen_broadcasts(reader).0,
            Err(_) => Vec::new(),
        }
    }

    pub fn has_broadcast(&self, reader: &str) -> bool {
        !self.peek_broadcasts(reader).is_empty()
    }

    /// Returns `reader`'s unseen broadcasts and advances its cursor past them.
    pub fn take_broadcasts(&self, reader: &str) -> Vec<Envelope> {
        let Ok(reader) = validate_name(reader) else {
            return Vec::new();
        };
        let (unseen, newest) = self.unseen_broadcasts(reader);
        if let Some(newest) = newest {
            let seen = self.inbox(ALL_NAME).join("seen");
            if fs::create_dir_all(&seen).is_ok() {
                fs::write(seen.join(reader), newest).ok();
            }
        }
        unseen
    }

    /// Like [`Self::take_broadcasts`], but only envelopes sent at or after
    /// `cutoff` are returned. The cursor still advances past every unseen
    /// broadcast, so skipped ones are permanently marked seen for this reader:
    /// a thread that was not live when a blast landed must not have it wake
    /// in its lap later (Zed resumes a clicked stopped thread with its old
    /// inbox name, and without this gate the resumed thread would claim and
    /// process blasts it was never part of).
    pub fn take_broadcasts_since(
        &self,
        reader: &str,
        cutoff: chrono::DateTime<chrono::Utc>,
    ) -> Vec<Envelope> {
        let Ok(reader) = validate_name(reader) else {
            return Vec::new();
        };
        let (unseen, newest) = self.unseen_broadcasts(reader);
        if let Some(newest) = newest {
            let seen = self.inbox(ALL_NAME).join("seen");
            if fs::create_dir_all(&seen).is_ok() {
                fs::write(seen.join(reader), newest).ok();
            }
        }
        unseen
            .into_iter()
            .filter(|envelope| {
                // `sent_at` is the sender rig's clock, `cutoff` ours: a
                // cross-clock comparison that trusts NTP. Unparseable stamps
                // are delivered rather than dropped.
                chrono::DateTime::parse_from_rfc3339(&envelope.sent_at)
                    .map(|sent_at| sent_at.with_timezone(&chrono::Utc) >= cutoff)
                    .unwrap_or(true)
            })
            .collect()
    }

    /// Moves scheduled mail whose time has come from `later/` into `new/`.
    fn promote_due(&self, names: &[String]) {
        let now = self.now().timestamp_millis();
        for name in names {
            let inbox = self.inbox(name);
            let Ok(entries) = fs::read_dir(inbox.join("later")) else {
                continue;
            };
            for entry in entries.flatten() {
                let file_name = entry.file_name();
                let Some((due, rest)) = file_name.to_str().and_then(|name| name.split_once('_'))
                else {
                    continue;
                };
                if due.parse::<i64>().is_ok_and(|due| due <= now) {
                    // A concurrent poller may win this rename; either way it lands once.
                    fs::rename(entry.path(), inbox.join("new").join(rest)).ok();
                }
            }
        }
    }

    /// Scheduled mail not yet due, soonest first. Rows that fail to parse are
    /// skipped with a loud line, not failed as a batch: one corrupt row used
    /// to blind the reader to its neighbors (issue 094 row A) — through the
    /// arm leg that read as "nothing is armed" and unpinned live threads.
    /// The unreadable row stays on disk.
    pub fn scheduled(&self, names: &[String]) -> Vec<Envelope> {
        self.scheduled_states(names).armed
    }

    /// Issue 1284: the delivery-ack view of scheduled self-wakes — armed
    /// (`later/`), claimed-but-unconfirmed (`delivering/` + scheduled rows in
    /// `cur/`, the plain-claim black hole that silently ate witness wake
    /// `01a29885`), and dead-lettered (`dead/`). Every row carries its
    /// `deliver_at`; ordinary claimed mail is not a wake and is not listed.
    /// Corrupt rows are skipped per row, never as a batch (issue 094 row A).
    pub fn scheduled_states(&self, names: &[String]) -> ScheduledStates {
        let mut armed = Vec::new();
        let mut claimed = Vec::new();
        let mut dead = Vec::new();
        let mut delivered_late = Vec::new();
        for name in names {
            let inbox = self.inbox(name);
            armed.extend(read_envelopes_lenient(&list_dir(&inbox.join("later"))));
            let delivering_rows = list_dir(&inbox.join(DELIVERING_DIR));
            let mut claimed_rows = list_dir(&inbox.join("cur"));
            claimed_rows.extend(delivering_rows);
            claimed.extend(
                read_envelopes_lenient(&claimed_rows)
                    .into_iter()
                    .filter(|envelope| envelope.deliver_at.is_some()),
            );
            dead.extend(
                read_envelopes_lenient(&list_dir(&inbox.join("dead")))
                    .into_iter()
                    .filter(|envelope| envelope.deliver_at.is_some()),
            );
            // Issue 1284: the late-delivery disclosure — acked wakes the
            // ack stamped `delivered_late_secs`, bounded to rows modified
            // within the stale window so the view cannot grow without
            // limit (the delivered pile keeps every acked row forever).
            for path in list_dir(&inbox.join("cur")) {
                let fresh = path
                    .metadata()
                    .and_then(|metadata| metadata.modified())
                    .ok()
                    .and_then(|modified| SystemTime::now().duration_since(modified).ok())
                    .is_some_and(|age| age <= CLAIMED_WAKE_STALE);
                if !fresh {
                    continue;
                }
                if let Ok(envelope) = read_envelope(&path) {
                    if envelope.deliver_at.is_none() && envelope.delivered_late_secs.is_some() {
                        delivered_late.push(envelope);
                    }
                }
            }
        }
        let sort = |rows: &mut Vec<Envelope>| {
            rows.sort_by(|a, b| a.id.cmp(&b.id));
        };
        sort(&mut armed);
        sort(&mut claimed);
        sort(&mut dead);
        sort(&mut delivered_late);
        ScheduledStates {
            armed,
            claimed,
            dead,
            delivered_late,
        }
    }

    /// Inbox names with any row still parked in `later/` (scheduled, not yet
    /// due), sorted. Listed off the spool directly rather than through a
    /// parsed summary, which counts only rows it could parse: one unreadable
    /// row would then read as "nothing is armed" and, through the snapshot,
    /// unpin the thread the inbox's other rows belong to. The broadcast inbox
    /// is never included (broadcasts are cursor-based, not claim-based).
    pub fn scheduled_inboxes(&self) -> Vec<String> {
        let mut names = Vec::new();
        let Ok(inboxes) = fs::read_dir(self.home.join("inbox")) else {
            return names;
        };
        for inbox in inboxes.flatten() {
            let parked = fs::read_dir(inbox.path().join("later"))
                .is_ok_and(|mut rows| rows.next().is_some());
            if parked
                && let Some(name) = inbox.file_name().to_str()
                && name != ANY_NAME
                && name != ALL_NAME
            {
                names.push(name.to_string());
            }
        }
        names.sort();
        names.shrink_to_fit();
        names
    }

    fn pending_files(&self, names: &[String]) -> Vec<PathBuf> {
        self.promote_due(names);
        let mut files: Vec<PathBuf> = names
            .iter()
            .filter_map(|name| fs::read_dir(self.inbox(name).join("new")).ok())
            .flatten()
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| {
                path.extension()
                    .is_some_and(|extension| extension.as_encoded_bytes() == b"json")
            })
            .collect();
        // UUIDv7 file names sort by send time.
        files.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
        files
    }

    pub fn has_mail(&self, names: &[String]) -> bool {
        !self.pending_files(names).is_empty()
    }

    /// Inbox names that currently hold at least one pending (unclaimed, due)
    /// message, sorted by name. The broadcast inbox (`_all`) is never
    /// included: broadcasts are cursor-based, not claim-based.
    pub fn pending_names(&self) -> Vec<String> {
        let mut names = Vec::new();
        if let Ok(entries) = fs::read_dir(self.home.join("inbox")) {
            for entry in entries.flatten() {
                let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                    continue;
                };
                if name == ALL_NAME {
                    continue;
                }
                if !self.pending_files(std::slice::from_ref(&name)).is_empty() {
                    names.push(name);
                }
            }
        }
        names.sort();
        names.shrink_to_fit();
        names
    }

    pub fn peek(&self, names: &[String]) -> Vec<Envelope> {
        read_envelopes_lenient(&self.pending_files(names))
    }

    /// sprint!326 T13 / issue 098 T-c: moves `new/<id>.json` to `dead/<id>.json`
    /// in the same inbox — the bounce-noise ceiling. The dead-session relaunch
    /// pass expires a self-addressed wake that outlived every routing hop
    /// (unmapped inbox or an unresumable record, past the wake-expiry age);
    /// `dead/` sits outside every scan (pending, scheduled, discover), so an
    /// expired wake stops bouncing while staying on disk for forensics. A
    /// row that already vanished reads as done: expiry is idempotent.
    pub(crate) fn dead_letter(&self, inbox: &str, mail_id: &str) -> Result<()> {
        validate_name(inbox)?;
        validate_name(mail_id)?;
        let inbox_dir = self.inbox(inbox);
        let source = inbox_dir.join("new").join(format!("{mail_id}.json"));
        let dead = inbox_dir.join("dead");
        fs::create_dir_all(&dead).with_context(|| format!("creating {}", dead.display()))?;
        match fs::rename(&source, dead.join(format!("{mail_id}.json"))) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error).context(format!("dead-lettering {mail_id} in {inbox}")),
        }
    }

    /// Issue 104: retires a stale inbox — every waking row moves from `new/`
    /// and `later/` into the inbox's `dead/`, which sits outside every scan
    /// (pending, scheduled, discover), so the inbox stops appearing in due
    /// scans and stops consuming delivery attention. Rows stay on disk for
    /// forensics (never deleted); each later/ row keeps its
    /// `<due-ms>_<id>.json` name so the original due time stays readable.
    /// Moves are the lock-free idiom this spool already uses (`claim`,
    /// `dead_letter`): a row a concurrent claimer wins reads as done —
    /// retirement is idempotent. Caller gates the verdict: live inboxes,
    /// system inboxes, the shared `@` fallbacks, and names whose saved
    /// thread still resolves must never reach here.
    /// Returns how many rows moved.
    pub fn retire_inbox(&self, name: &str) -> Result<usize> {
        validate_name(name)?;
        let inbox_dir = self.inbox(name);
        let dead = inbox_dir.join("dead");
        fs::create_dir_all(&dead).with_context(|| format!("creating {}", dead.display()))?;
        let mut moved = 0;
        for row in ["new", "later"] {
            let Ok(entries) = fs::read_dir(inbox_dir.join(row)) else {
                continue;
            };
            for entry in entries.flatten() {
                let file_name = entry.file_name();
                match fs::rename(entry.path(), dead.join(&file_name)) {
                    Ok(()) => moved += 1,
                    // A concurrent claimer/promotion won the row; it is
                    // delivered or re-filed, not lost.
                    Err(error) if error.kind() == ErrorKind::NotFound => {}
                    Err(error) => eprintln!(
                        "agent-mail: retiring {} failed, skipping it: {error}",
                        entry.path().display()
                    ),
                }
            }
        }
        Ok(moved)
    }

    /// Moves each message `new/` → `cur/`; the rename is the lock, so concurrent
    /// claimers (two hooks, a hook and `recv`) never both receive one message.
    /// Per-row tolerance (issue 094 row A): a row that fails to parse after its
    /// rename is renamed BACK to `new/` — the previous behavior propagated the
    /// parse error and aborted the batch, leaving every earlier rename claimed
    /// but never delivered — and the loop continues with the rest.
    pub fn claim(&self, names: &[String]) -> Result<Vec<Envelope>> {
        Ok(self.claim_into(names, |inbox, file_name| {
            Some(inbox.join("cur").join(file_name))
        }))
    }

    /// Issue 150: the asyncRewake waiter's claim. Rows move to
    /// `delivering/<pid>_<id>.json` instead of `cur/`, because the waiter's
    /// exit 2 is only a request to wake the CLI `pid`: if that CLI died or
    /// was respawned meanwhile, or the adapter dropped the rewake, a row
    /// already in `cur/` was lost silently. [`Self::settle_deliveries`]
    /// moves a row to `cur/` once the session's transcript shows it, and
    /// back to `new/` when it never landed.
    ///
    /// Issue 1284: the non-wait hook claims through here too when the
    /// session and transcript are known — the same per-claim settle replaces
    /// the plain claim's unverifiable `cur/` move.
    pub(crate) fn claim_for_delivery(&self, names: &[String], pid: u32) -> Vec<Envelope> {
        self.claim_into(names, |inbox, file_name| {
            let delivering = inbox.join(DELIVERING_DIR);
            fs::create_dir_all(&delivering)
                .map_err(|error| {
                    eprintln!(
                        "agent-mail: creating {} failed: {error}",
                        delivering.display()
                    )
                })
                .ok()?;
            Some(delivering.join(format!("{pid}_{}", file_name.to_string_lossy())))
        })
    }

    fn claim_into(
        &self,
        names: &[String],
        target_for: impl Fn(&Path, &std::ffi::OsStr) -> Option<PathBuf>,
    ) -> Vec<Envelope> {
        let mut claimed = Vec::new();
        for path in self.pending_files(names) {
            let (Some(new_dir), Some(file_name)) = (path.parent(), path.file_name()) else {
                continue;
            };
            let Some(inbox) = new_dir.parent() else {
                continue;
            };
            let Some(target) = target_for(inbox, file_name) else {
                continue;
            };
            match fs::rename(&path, &target) {
                Ok(()) => match read_envelope(&target) {
                    Ok(envelope) => {
                        stamp_claimed(&target);
                        claimed.push(envelope);
                    }
                    Err(error) => {
                        eprintln!(
                            "agent-mail: unreadable envelope {} — un-claiming it back to new/ \
                             so it stays visible instead of being eaten: {error:#}",
                            target.display()
                        );
                        fs::rename(&target, &path).ok();
                    }
                },
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => eprintln!(
                    "agent-mail: claiming {} failed, skipping it: {error}",
                    path.display()
                ),
            }
        }
        claimed.shrink_to_fit();
        claimed
    }

    /// Issue 150: settles this session's `delivering/` rows at its next
    /// hook — the waiter's rows, and since issue 1284 the non-wait hook's
    /// routed claims as well. A row whose waiter CLI has exited goes back to
    /// `new/`. A row claimed for the current CLI goes to `cur/` once the
    /// transcript holds its rendered `id="…"` attribute (the thread's own
    /// `sent <id>` output never matches), and back to `new/` when it is
    /// still absent after [`DELIVERY_CONFIRM_GRACE`]; this hook then
    /// delivers it again. Rows held by another live CLI (a 2-hex name
    /// collision) are left alone. Without a transcript there is nothing to
    /// check, so a row past the grace is taken as delivered rather than
    /// replayed on every hook. A transcript-proven delivery also acks a
    /// scheduled wake at the proof site (the deliver-once atom), so the
    /// 24 h stale-claim heartbeat never re-fires it.
    fn settle_deliveries(
        &self,
        names: &[String],
        current_pid: Option<u32>,
        transcript: Option<&Path>,
    ) {
        let mut transcript_tail: Option<String> = None;
        for name in names {
            let inbox = self.inbox(name);
            let Ok(rows) = fs::read_dir(inbox.join(DELIVERING_DIR)) else {
                continue;
            };
            for row in rows.flatten() {
                let row_name = row.file_name();
                let Some((pid, file_name)) = parse_delivering_row(&row_name) else {
                    continue;
                };
                let path = row.path();
                let mail_id = file_name.trim_end_matches(".json");
                let verdict = if !process_alive(pid) {
                    (
                        Settle::Redeliver("its waiter's CLI exited before the rewake landed"),
                        false,
                    )
                } else if current_pid != Some(pid) {
                    (Settle::Leave, false)
                } else {
                    let tail = transcript.map(|transcript| {
                        transcript_tail
                            .get_or_insert_with(|| read_tail(transcript, TRANSCRIPT_TAIL_BYTES))
                            .as_str()
                    });
                    let shown = tail.is_some_and(|tail| transcript_shows(tail, mail_id));
                    let young = row
                        .metadata()
                        .and_then(|metadata| metadata.modified())
                        .ok()
                        .and_then(|claimed| SystemTime::now().duration_since(claimed).ok())
                        .is_none_or(|age| age < DELIVERY_CONFIRM_GRACE);
                    match (shown, young, tail.is_some()) {
                        (true, _, _) => (Settle::Delivered, true),
                        (false, false, false) => (Settle::Delivered, false),
                        (false, true, _) => (Settle::Leave, false),
                        (false, false, true) => (
                            Settle::Redeliver("the rewake never reached the transcript"),
                            false,
                        ),
                    }
                };
                let (verdict, transcript_proven) = verdict;
                let target = match verdict {
                    Settle::Leave => continue,
                    Settle::Delivered => inbox.join("cur").join(file_name),
                    Settle::Redeliver(reason) => {
                        eprintln!(
                            "agent-mail: claimed-not-delivered {mail_id} in {name}: {reason}; \
                             back to new/"
                        );
                        inbox.join("new").join(file_name)
                    }
                };
                match fs::rename(&path, &target) {
                    Ok(()) => {
                        if matches!(verdict, Settle::Delivered) {
                            stamp_claimed(&target);
                            // Issue 1284: the deliver-once atom. A
                            // transcript-proven delivery of a scheduled wake
                            // clears `deliver_at` at the proof site, so the
                            // 24 h stale-claim heartbeat can never re-fire it
                            // (rows 5/6's replay class). Unproven deliveries
                            // (the no-transcript fallback) stay unacked — the
                            // heartbeat is their safety net. Idempotent and
                            // silent on non-wakes.
                            if transcript_proven {
                                self.mark_wake_delivered(name, &[mail_id.to_string()]);
                            }
                        }
                    }
                    Err(error) if error.kind() == ErrorKind::NotFound => {}
                    Err(error) => {
                        eprintln!("agent-mail: settling {} failed: {error}", path.display())
                    }
                }
            }
        }
    }

    /// Issue 152 on the Claude path: acks each recently claimed wake that the
    /// session's transcript shows, whichever hook claimed it. A row in `cur/`
    /// is not proof by itself, so a wake never shown stays unacked and
    /// [`Self::requeue_stale_claimed_wakes`] still recovers it.
    fn ack_shown_wakes(&self, names: &[String], transcript: Option<&Path>) {
        let Some(transcript) = transcript else {
            return;
        };
        let mut transcript_tail: Option<String> = None;
        for name in names {
            for path in list_dir(&self.inbox(name).join("cur")) {
                let recent = path
                    .metadata()
                    .and_then(|metadata| metadata.modified())
                    .is_ok_and(|claimed| {
                        SystemTime::now()
                            .duration_since(claimed)
                            .is_ok_and(|age| age < WAKE_ACK_WINDOW)
                    });
                if !recent {
                    continue;
                }
                let Ok(envelope) = read_envelope(&path) else {
                    continue;
                };
                if envelope.deliver_at.is_none() {
                    continue;
                }
                let tail = transcript_tail
                    .get_or_insert_with(|| read_tail(transcript, TRANSCRIPT_TAIL_BYTES));
                if transcript_shows(tail, &envelope.id) {
                    self.mark_wake_delivered(name, &[envelope.id]);
                }
            }
        }
    }

    /// Issue 150: returns every `delivering/` row whose waiter CLI has
    /// exited to `new/`, rig-wide. A session that never runs another hook
    /// cannot settle its own rows, and a row stuck in `delivering/` is
    /// invisible to every pending scan, including the dead-session relaunch
    /// pass. Run from the zed-wake tick.
    /// Issue 1284: also requeues scheduled wakes (`deliver_at` set) claimed
    /// into `cur/` longer than [`CLAIMED_WAKE_STALE`] ago — the plain-claim
    /// black hole (witness `01a29885` sat claimed in `katgpt-rs-3b/cur/`
    /// for days past its due, invisible to every scan, never rendered).
    pub fn recover_orphaned_deliveries(&self) -> usize {
        let mut recovered = 0;
        let Ok(inboxes) = fs::read_dir(self.home.join("inbox")) else {
            return recovered;
        };
        for inbox in inboxes.flatten() {
            let inbox = inbox.path();
            let Ok(rows) = fs::read_dir(inbox.join(DELIVERING_DIR)) else {
                continue;
            };
            for row in rows.flatten() {
                let row_name = row.file_name();
                let Some((pid, file_name)) = parse_delivering_row(&row_name) else {
                    continue;
                };
                if process_alive(pid) {
                    continue;
                }
                match fs::rename(row.path(), inbox.join("new").join(file_name)) {
                    Ok(()) => {
                        eprintln!(
                            "agent-mail: claimed-not-delivered {} in {}: its waiter's CLI \
                             {pid} exited; back to new/",
                            file_name.trim_end_matches(".json"),
                            inbox.display()
                        );
                        recovered += 1;
                    }
                    Err(error) if error.kind() == ErrorKind::NotFound => {}
                    Err(error) => eprintln!(
                        "agent-mail: recovering {} failed: {error}",
                        row.path().display()
                    ),
                }
            }
        }
        recovered += self.requeue_stale_claimed_wakes();
        recovered
    }

    /// Issue 1284: scheduled wakes claimed into `cur/` and abandoned there —
    /// every other spool state is scanned or recovered, but `cur/` is the
    /// delivered-pile, so a row claimed by a process that died before
    /// rendering it (a `recv`, a hook fallback, the pre-i150 waiter) used to
    /// sit forever. Past the stale threshold the wake re-queues loudly: it
    /// re-enters `new/`, visible to every scan, and the claim re-stamps on
    /// redelivery so the heartbeat stays bounded at one line per stale day.
    fn requeue_stale_claimed_wakes(&self) -> usize {
        let mut requeued = 0;
        let Ok(inboxes) = fs::read_dir(self.home.join("inbox")) else {
            return requeued;
        };
        for inbox in inboxes.flatten() {
            let inbox = inbox.path();
            let Ok(rows) = fs::read_dir(inbox.join("cur")) else {
                continue;
            };
            for row in rows.flatten() {
                let path = row.path();
                if path.extension().is_none_or(|extension| extension != "json") {
                    continue;
                }
                let stale = path
                    .metadata()
                    .and_then(|metadata| metadata.modified())
                    .ok()
                    .and_then(|claimed| SystemTime::now().duration_since(claimed).ok())
                    .is_some_and(|age| age >= CLAIMED_WAKE_STALE);
                if !stale {
                    continue;
                }
                let Ok(envelope) = read_envelope(&path) else {
                    continue;
                };
                if envelope.deliver_at.is_none() {
                    continue;
                }
                let file_name = row.file_name();
                let Some(file_name) = file_name.to_str() else {
                    continue;
                };
                match fs::rename(&path, inbox.join("new").join(file_name)) {
                    Ok(()) => {
                        eprintln!(
                            "agent-mail: claimed-not-delivered scheduled wake {} in {}: \
                             claimed past {}h with no delivery; back to new/",
                            envelope.id,
                            inbox.display(),
                            CLAIMED_WAKE_STALE.as_secs() / 3600
                        );
                        requeued += 1;
                    }
                    Err(error) if error.kind() == ErrorKind::NotFound => {}
                    Err(error) => {
                        eprintln!("agent-mail: requeueing {} failed: {error}", path.display())
                    }
                }
            }
        }
        requeued
    }

    /// Issue 152: `recv` hands its mail to the reader itself, and a Codex or
    /// plain-terminal reader has no hook to ack a scheduled wake later. Call
    /// this only once the mail is written out: an unprinted wake must stay
    /// unacked so the stale pass delivers it again.
    pub fn ack_read_wakes(&self, names: &[String], mail: &[Envelope]) -> usize {
        let wakes = mail
            .iter()
            .filter(|envelope| envelope.deliver_at.is_some())
            .map(|envelope| envelope.id.clone())
            .collect::<Vec<_>>();
        names
            .iter()
            .map(|name| self.mark_wake_delivered(name, &wakes))
            .sum()
    }

    /// Issue 152: write the delivery ack on claimed scheduled wakes. The
    /// native bridge claims a due wake into `cur/` and posts it into the
    /// thread's mailbox in the same tick, but nothing recorded the delivery —
    /// so a handled wake stayed a `deliver_at`-bearing `cur/` row, which
    /// reads identical to the plain-claim black hole (issue 1284):
    /// [`Self::requeue_stale_claimed_wakes`] re-queued it every
    /// [`CLAIMED_WAKE_STALE`] (the thread paid another turn for a wake it
    /// already handled — 404 rig-wide requeue lines measured 2026-12-25), and
    /// a row the bridge never re-claimed was dead-lettered by the relaunch
    /// expiry as "unresolved by the mail bridge" (issue 098 T-c) despite the
    /// work being done. Clearing `deliver_at` is the ack: the requeue's own
    /// guard skips the row, and the expiry scans `new/`/`later/` only, never
    /// `cur/`. Idempotent and silent on rows that are not wakes (no
    /// `deliver_at`) or no longer in `cur/`.
    pub fn mark_wake_delivered(&self, inbox: &str, ids: &[String]) -> usize {
        let mut stamped = 0;
        for id in ids {
            let id = id.trim();
            if id.is_empty() {
                continue;
            }
            let path = self.inbox(inbox).join("cur").join(format!("{id}.json"));
            let Ok(bytes) = fs::read(&path) else {
                continue;
            };
            let Ok(mut envelope) = serde_json::from_slice::<Envelope>(&bytes) else {
                eprintln!(
                    "agent-mail: unreadable claimed wake {} in {inbox}: skipping the ack stamp",
                    path.display()
                );
                continue;
            };
            if envelope.deliver_at.is_none() {
                continue;
            }
            let due = envelope.deliver_at.take();
            if let Some(due) = due {
                // Issue 1284: the ack-time staleness classification — a
                // wake served after its due time records how late it was,
                // so late delivery is machine-readable instead of only a
                // requeue-side fact. Past the stale bound the delivery is
                // also disclosed loudly (the 44 h witness class: the wake
                // re-fired a day-plus late and its payload was superseded
                // on arrival).
                if let Ok(due_at) = chrono::DateTime::parse_from_rfc3339(&due) {
                    if let Ok(late) = (self.now() - due_at.with_timezone(&chrono::Utc)).to_std() {
                        envelope.delivered_late_secs = Some(late.as_secs() as i64);
                        if late >= CLAIMED_WAKE_STALE {
                            eprintln!(
                                "agent-mail: wake {id} delivered {}h late — a late wake                                  may carry superseded work; re-derive the premise from                                  source before acting",
                                late.as_secs() / 3600
                            );
                        }
                    }
                }
            }
            let serialized = match serde_json::to_vec(&envelope) {
                Ok(bytes) => bytes,
                Err(error) => {
                    eprintln!(
                        "agent-mail: stamping delivered wake {id} in {inbox} failed: {error}"
                    );
                    continue;
                }
            };
            match fs::write(&path, serialized) {
                Ok(()) => stamped += 1,
                Err(error) => {
                    eprintln!("agent-mail: stamping delivered wake {id} in {inbox} failed: {error}")
                }
            }
        }
        stamped
    }

    pub fn compose(
        &self,
        to: &Address,
        from: &str,
        body: String,
        reply_to: Option<String>,
    ) -> Result<Envelope> {
        if body.trim().is_empty() {
            bail!("empty message body");
        }
        if body.len() > MAX_BODY_BYTES {
            bail!(
                "message body is {} bytes; the limit is {MAX_BODY_BYTES} (send a file path instead)",
                body.len()
            );
        }
        let rigs = self.rigs()?;
        let from = match from.contains('@') {
            true => from.to_string(),
            false => format!("{}@{}", validate_name(from)?, rigs.self_rig),
        };
        Ok(Envelope {
            id: uuid::Uuid::now_v7().to_string(),
            from,
            to: to.display_with(&rigs.self_rig),
            sent_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            reply_to,
            deliver_at: None,
            mode: MailMode::Queued,
            via_boss: false,
            provider: None,
            delivered_late_secs: None,
            body,
        })
    }

    pub fn send(&self, envelope: &Envelope) -> Result<SendReport> {
        let started = Instant::now();
        let rigs = self.rigs()?;
        let address = Address::parse(&envelope.to)?;
        let rig_name = address.rig.as_deref().unwrap_or(&rigs.self_rig);
        let report = |via, queued, resolved_to| SendReport {
            id: envelope.id.clone(),
            to: envelope.to.clone(),
            via,
            queued,
            resolved_to,
            elapsed: started.elapsed(),
        };
        if rig_name == rigs.self_rig {
            let resolved_to = self.deliver(envelope)?;
            return Ok(report(None, None, resolved_to));
        }
        if !rigs.rigs.contains_key(rig_name) {
            bail!(
                "unknown rig {rig_name:?}; known: {} (edit {})",
                rigs.rigs.keys().cloned().collect::<Vec<_>>().join(", "),
                self.rigs_path().display()
            );
        }
        match self.send_remote(&rigs, rig_name, envelope) {
            Ok((target, resolved_to)) => Ok(report(Some(target), None, resolved_to)),
            Err(error) => {
                let reason = format!("{error:#}");
                self.park_in_outbox(rig_name, envelope, 0)?;
                Ok(report(None, Some(reason), None))
            }
        }
    }

    fn send_remote(
        &self,
        rigs: &Rigs,
        rig_name: &str,
        envelope: &Envelope,
    ) -> Result<(String, Option<Resolution>)> {
        let rig = rigs.rigs.get(rig_name).with_context(|| {
            format!(
                "unknown rig {rig_name:?}; known: {} (edit {})",
                rigs.rigs.keys().cloned().collect::<Vec<_>>().join(", "),
                self.rigs_path().display()
            )
        })?;
        let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(envelope)?);
        let remote_command = format!(
            "{} deliver {payload}",
            rig.bin.as_deref().unwrap_or("agent-mail")
        );
        let mut failures = Vec::new();
        for route in &rig.ssh {
            match self.ssh(
                route,
                &remote_command,
                &format!("delivered {}", envelope.id),
            ) {
                Ok(lines) => {
                    return Ok((route.to_string(), resolution_from_lines(&lines)));
                }
                Err(error) => failures.push(format!("{route}: {error:#}")),
            }
        }
        Err(anyhow!(
            "could not reach rig {rig_name:?}:\n  {}",
            failures.join("\n  ")
        ))
    }

    fn outbox(&self) -> PathBuf {
        self.home.join("outbox")
    }

    /// Parks `envelope` for `rig` as `outbox/<rig>/<next try ms>_<attempts>_<id>.json`.
    fn park_in_outbox(&self, rig: &str, envelope: &Envelope, attempts: u32) -> Result<()> {
        let dir = self.outbox().join(validate_name(rig)?);
        fs::create_dir_all(&dir)?;
        let backoff = OUTBOX_FIRST_RETRY
            .saturating_mul(1 << attempts.min(10))
            .min(OUTBOX_MAX_RETRY);
        let next = chrono::Utc::now().timestamp_millis()
            + i64::try_from(backoff.as_millis()).unwrap_or(i64::MAX);
        let staged = dir.join(format!(".{}.tmp", envelope.id));
        fs::write(&staged, serde_json::to_vec(envelope)?)?;
        fs::rename(
            &staged,
            dir.join(format!("{next}_{attempts}_{}.json", envelope.id)),
        )?;
        Ok(())
    }

    /// Messages still waiting for their rig: `(rig, count, oldest sent_at)`.
    pub fn outbox_status(&self) -> Vec<(String, usize, Option<String>)> {
        let Ok(rigs) = fs::read_dir(self.outbox()) else {
            return Vec::new();
        };
        rigs.flatten()
            .filter_map(|rig| {
                let name = rig.file_name().to_str()?.to_string();
                let files = outbox_files(&rig.path());
                let oldest = files
                    .iter()
                    .filter_map(|(_, _, path)| read_envelope(path).ok())
                    .map(|envelope| envelope.sent_at)
                    .min();
                (!files.is_empty()).then_some((name, files.len(), oldest))
            })
            .collect()
    }

    /// Retries parked mail whose backoff has elapsed. One failure per rig
    /// postpones the rest of that rig's mail without trying it, so an offline
    /// rig costs one connect timeout per flush, not one per message. The
    /// rename into `sending/` is the claim: concurrent flushers never both
    /// send a message, and `deliver` drops an id it already holds.
    pub fn flush_outbox(&self) -> FlushReport {
        let mut report = FlushReport::default();
        let Ok(rig_dirs) = fs::read_dir(self.outbox()) else {
            return report;
        };
        let Ok(rigs) = self.rigs() else {
            return report;
        };
        let now = chrono::Utc::now().timestamp_millis();
        for rig_dir in rig_dirs.flatten() {
            let Some(rig) = rig_dir.file_name().to_str().map(str::to_string) else {
                continue;
            };
            let sending = rig_dir.path().join("sending");
            recover_stale_sends(&sending, &rig_dir.path());
            let mut rig_down = None;
            for (due, attempts, path) in outbox_files(&rig_dir.path()) {
                if due > now {
                    report.pending += 1;
                    continue;
                }
                let Some(file_name) = path.file_name() else {
                    continue;
                };
                if fs::create_dir_all(&sending).is_err() {
                    continue;
                }
                let claimed = sending.join(file_name);
                if fs::rename(&path, &claimed).is_err() {
                    continue;
                }
                let Ok(envelope) = read_envelope(&claimed) else {
                    fs::remove_file(&claimed).ok();
                    continue;
                };
                let outcome = match &rig_down {
                    Some(reason) => Err(anyhow!("{reason}")),
                    None => self.send_remote(&rigs, &rig, &envelope),
                };
                match outcome {
                    Ok(_) => {
                        fs::remove_file(&claimed).ok();
                        report.delivered += 1;
                    }
                    Err(error) => {
                        rig_down.get_or_insert_with(|| format!("{error:#}"));
                        if self.park_in_outbox(&rig, &envelope, attempts + 1).is_ok() {
                            fs::remove_file(&claimed).ok();
                        }
                        report.pending += 1;
                    }
                }
            }
        }
        report
    }

    /// Pings every rig by running `<bin> version` there.
    pub fn ping_rigs(&self) -> Result<Vec<(String, String, Result<Duration>)>> {
        let rigs = self.rigs()?;
        let mut results = Vec::new();
        for (name, rig) in &rigs.rigs {
            if *name == rigs.self_rig {
                continue;
            }
            let command = format!("{} version", rig.bin.as_deref().unwrap_or("agent-mail"));
            for route in &rig.ssh {
                let started = Instant::now();
                let outcome = self
                    .ssh(route, &command, "agent-mail ")
                    .map(|_| started.elapsed());
                results.push((name.clone(), route.to_string(), outcome));
            }
        }
        Ok(results)
    }

    /// Runs `remote_command` on `route` and succeeds once a stdout line starts
    /// with `marker`. Success is the marker, not the exit status: Windows'
    /// OpenSSH client run inside an sshd session (an agent in a Zed remote
    /// window on the 4090) delivers but never exits, so it is killed instead.
    /// Returns the stdout lines printed before the marker line.
    pub(crate) fn ssh(
        &self,
        route: &SshRoute,
        remote_command: &str,
        marker: &str,
    ) -> Result<Vec<String>> {
        self.ssh_within(route, remote_command, marker, SSH_TIMEOUT)
    }

    // agent-mail is a runtime-free std binary; the smol-preferring lint targets async gpui code.
    #[allow(clippy::disallowed_methods)]
    /// [`Self::ssh`] with its own time limit, for a command that does real work.
    pub(crate) fn ssh_within(
        &self,
        route: &SshRoute,
        remote_command: &str,
        marker: &str,
        timeout: Duration,
    ) -> Result<Vec<String>> {
        let mut command = command("ssh");
        // accept-new only trusts a rig's first-seen host key (Tailscale already
        // authenticates the node); a changed key is still rejected.
        command.args([
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=10",
            "-o",
            "StrictHostKeyChecking=accept-new",
        ]);
        if let Some(jump) = route.jump() {
            command.args(["-o", &format!("ProxyJump={jump}")]);
        }
        // Reusing one connection per rig turns a ~200 ms handshake into ~10 ms.
        // Windows' OpenSSH client has no ControlMaster support.
        if cfg!(unix) {
            let control_dir = self.home.join("cm");
            if fs::create_dir_all(&control_dir).is_ok() {
                command
                    .args(["-o", "ControlMaster=auto", "-o", "ControlPersist=10m", "-o"])
                    .arg(format!("ControlPath={}/%C", control_dir.display()));
            }
        }
        let mut child = command
            .arg(route.target())
            .arg(remote_command)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
            bail!("ssh pipes unavailable");
        };
        let (marker_sender, marker_receiver) = mpsc::channel();
        let marker = marker.to_string();
        std::thread::spawn(move || {
            let mut before = Vec::new();
            for line in BufReader::new(stdout).lines().map_while(|line| line.ok()) {
                if line.starts_with(&marker) {
                    marker_sender.send(Some(before)).ok();
                    return;
                }
                before.push(line);
            }
            marker_sender.send(None).ok();
        });
        let (stderr_sender, stderr_receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let mut text = String::new();
            BufReader::new(stderr).read_to_string(&mut text).ok();
            stderr_sender.send(text).ok();
        });
        let answer = marker_receiver.recv_timeout(timeout);
        child.kill().ok();
        let status = child.wait()?;
        let timed_out = answer.is_err();
        if let Ok(Some(lines)) = answer {
            return Ok(lines);
        }
        let stderr = stderr_receiver
            .recv_timeout(Duration::from_secs(1))
            .unwrap_or_default();
        if timed_out {
            bail!("no answer in {} s: {}", timeout.as_secs(), stderr.trim());
        }
        bail!("exit {:?}: {}", status.code(), stderr.trim())
    }

    /// Runs `remote_command` on `route` and returns its output lines before `marker`.
    pub fn ssh_lines(
        &self,
        route: &SshRoute,
        remote_command: &str,
        marker: &str,
    ) -> Result<Vec<String>> {
        self.ssh(route, remote_command, marker)
    }

    /// Every name the Claude session `session_id` has had, recording
    /// `current` the first time it is seen. Session names are per process
    /// (a resume gets a new one); the session id survives the resume.
    fn forward_path(&self, name: &str) -> PathBuf {
        self.home.join("forward").join(name)
    }

    /// The inbox mail addressed to `name` lands in: `name` itself, or the end
    /// of its forward chain. A thread continued into a new one (its context
    /// ran out) forwards its inbox, so mail and wakes reach the thread doing
    /// the work instead of the full one.
    pub fn forward_target(&self, name: &str) -> String {
        self.resolve_forward(name).0
    }

    /// [`Self::forward_target`] and the number of forwards followed to it. A
    /// name a live session registered ends the walk: that session claims the
    /// name's mail, so forwarding past it would bypass the explicit owner.
    fn resolve_forward(&self, name: &str) -> (String, usize) {
        let chain = self.forward_chain(name);
        let hops = chain
            .iter()
            .position(|name| {
                self.registration(name)
                    .is_some_and(|registration| registration.is_live())
            })
            .unwrap_or(chain.len().saturating_sub(1));
        let inbox = chain.into_iter().nth(hops);
        (inbox.unwrap_or_else(|| name.to_string()), hops)
    }

    /// `name` and every forward after it. A lane gains a hop per context
    /// overflow, so no length is too long to be real (27 seen, issue 155) and
    /// a cap would strand mail mid-chain; only a repeated name ends the walk.
    fn forward_chain(&self, name: &str) -> Vec<String> {
        let mut chain = vec![name.to_string()];
        let mut current = name.to_string();
        while let Some(next) = fs::read_to_string(self.forward_path(&current))
            .ok()
            .map(|text| text.trim().to_string())
            .filter(|next| validate_name(next).is_ok() && !chain.contains(next))
        {
            chain.push(next.clone());
            current = next;
        }
        chain
    }

    /// Forwards `from`'s inbox to `to`: later mail resolves through it, and
    /// mail already pending in `from` (`new/`, and scheduled `later/` rows —
    /// armed wakes included) moves over now. Claimed history (`cur/`) stays.
    /// Returns how many pending rows moved.
    pub fn set_forward(&self, from: &str, to: &str) -> Result<usize> {
        validate_name(from)?;
        validate_name(to)?;
        if from == to || [ANY_NAME, ALL_NAME].contains(&from) {
            bail!("cannot forward inbox {from:?} to {to:?}");
        }
        if self.forward_chain(to).iter().any(|name| name == from) {
            bail!("forwarding {from:?} to {to:?} would make a cycle");
        }
        let dir = self.home.join("forward");
        fs::create_dir_all(&dir)?;
        let staged = dir.join(format!(".{from}.tmp"));
        fs::write(&staged, format!("{to}\n"))?;
        fs::rename(&staged, self.forward_path(from))?;

        let target = self.inbox(&self.forward_target(to));
        let mut moved = 0;
        for sub in ["new", "later"] {
            let Ok(entries) = fs::read_dir(self.inbox(from).join(sub)) else {
                continue;
            };
            fs::create_dir_all(target.join(sub))?;
            for entry in entries.flatten() {
                // A concurrent claim may win the rename; either way it lands once.
                if fs::rename(entry.path(), target.join(sub).join(entry.file_name())).is_ok() {
                    moved += 1;
                }
            }
        }
        Ok(moved)
    }

    /// Drops `from`'s forward, but only while it still points at `to` (a
    /// newer forward someone else set is left alone).
    pub fn clear_forward(&self, from: &str, to: &str) -> Result<()> {
        validate_name(from)?;
        let path = self.forward_path(from);
        match fs::read_to_string(&path) {
            Ok(current) if current.trim() == to => Ok(fs::remove_file(&path)?),
            _ => Ok(()),
        }
    }

    pub fn session_aliases(&self, session_id: &str, current: Option<&str>) -> Vec<String> {
        if validate_name(session_id).is_err() {
            return Vec::new();
        }
        let path = self.home.join("aliases").join(session_id);
        let mut names: Vec<String> = fs::read_to_string(&path)
            .map(|text| {
                text.lines()
                    .map(str::trim)
                    .filter(|name| validate_name(name).is_ok())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        if let Some(current) = current.filter(|name| validate_name(name).is_ok())
            && !names.iter().any(|name| name == current)
        {
            names.push(current.to_string());
            if fs::create_dir_all(self.home.join("aliases")).is_ok() {
                fs::write(&path, names.join("\n") + "\n").ok();
            }
        }
        names
    }

    /// This agent's mailbox name: `$AGENT_MAIL_NAME`, else the Claude Code
    /// session name of `$CLAUDE_PID`, else the Codex thread's inbox from
    /// `$CODEX_THREAD_ID` (issue 132).
    pub fn whoami(&self) -> Result<String> {
        if let Ok(name) = std::env::var("AGENT_MAIL_NAME") {
            return Ok(validate_name(&name)?.to_string());
        }
        let pid = match std::env::var("CLAUDE_PID") {
            Ok(pid) => pid,
            Err(_) => {
                return session_record::codex_inbox_from_env().context(
                    "set AGENT_MAIL_NAME or pass --as/--from (not inside a Claude Code or Codex session)",
                );
            }
        };
        let path = claude_home()?.join("sessions").join(format!("{pid}.json"));
        let session = self
            .read_claude_session(&path)
            .with_context(|| format!("no Claude session name in {}", path.display()))?;
        Ok(session.name)
    }

    /// The Claude Code session of `$CLAUDE_PID` as a registration of `name`
    /// (issue 146 `register`).
    pub fn registration_for_current_session(&self, name: &str) -> Result<registered::Registration> {
        let pid = std::env::var("CLAUDE_PID")
            .context("register runs inside a Claude Code session ($CLAUDE_PID unset)")?;
        let path = claude_home()?.join("sessions").join(format!("{pid}.json"));
        let session = self
            .read_claude_session(&path)
            .with_context(|| format!("no Claude session in {}", path.display()))?;
        Ok(registered::Registration {
            name: validate_name(name)?.to_string(),
            session_id: session.session_id,
            owner: session.name,
            pid: session.pid,
        })
    }

    /// Claude Code auto-titles a session (`nameSource: auto`) about a second
    /// after start, so its `name` soon stops being a valid inbox. The mail
    /// name it registered first survives in `aliases/<session_id>`: fall back
    /// to the newest one, or the session would lose its address, its waiter's
    /// `*@rig` entry and `whoami` (issue 146).
    fn read_claude_session(&self, path: &Path) -> Result<ClaudeSession> {
        let file: ClaudeSessionFile = serde_json::from_slice(&fs::read(path)?)?;
        let mut name = self
            .recorded_claude_name(&file)
            .context("session has no valid name and no recorded alias")?;
        // A titled session gives up its generated name as far as Claude Code
        // knows, so a new session can be handed a name whose mail a live one
        // still reads (issue 159). The one that recorded it first keeps it.
        if !self.session_aliases(&file.session_id, None).contains(&name)
            && let Some(sessions_dir) = path.parent()
            && self
                .live_claude_names(sessions_dir, &file.session_id)
                .contains(&name)
        {
            name = own_claude_name(&name, &file.session_id);
        }
        Ok(ClaudeSession {
            name,
            session_id: file.session_id,
            pid: file.pid,
            path: path.to_path_buf(),
            entrypoint: file.entrypoint,
        })
    }

    /// The name a session answers as going by its own files alone: the one
    /// Claude Code gave it, or the last recorded one once the `name` field
    /// holds a thread title.
    fn recorded_claude_name(&self, file: &ClaudeSessionFile) -> Option<String> {
        let mut aliases = self.session_aliases(&file.session_id, None);
        let Some(name) = file
            .name
            .as_deref()
            .filter(|name| validate_name(name).is_ok())
        else {
            return aliases.pop();
        };
        let own_name = own_claude_name(name, &file.session_id);
        match aliases.contains(&own_name) {
            true => Some(own_name),
            false => Some(name.to_string()),
        }
    }

    /// Current mail names of every other live Claude Code session.
    fn live_claude_names(&self, sessions_dir: &Path, own_session_id: &str) -> Vec<String> {
        let Ok(entries) = fs::read_dir(sessions_dir) else {
            return Vec::new();
        };
        entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.extension()
                    .is_some_and(|extension| extension == "json")
            })
            .filter_map(|path| {
                let file: ClaudeSessionFile = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
                match file.session_id != own_session_id && process_alive(file.pid) {
                    true => self.recorded_claude_name(&file),
                    false => None,
                }
            })
            .collect()
    }

    fn find_claude_session(
        &self,
        sessions_dir: &Path,
        session_id: &str,
    ) -> Result<Option<ClaudeSession>> {
        for entry in fs::read_dir(sessions_dir)?.flatten() {
            let path = entry.path();
            if path.extension().is_none_or(|extension| extension != "json") {
                continue;
            }
            let Ok(bytes) = fs::read(&path) else {
                continue;
            };
            let Ok(file) = serde_json::from_slice::<ClaudeSessionFile>(&bytes) else {
                continue;
            };
            if file.session_id == session_id {
                return Ok(self.read_claude_session(&path).ok());
            }
        }
        Ok(None)
    }

    /// Claude Code hook entry point. Without `wait`, injects pending mail into
    /// the running turn. With `wait` (an async + asyncRewake `Stop` hook), it
    /// blocks until mail arrives and exits 2, which wakes the idle session.
    pub fn claude_hook(&self, input: &str, wait: bool) -> Result<HookOutcome> {
        if std::env::var_os(watch::ORCHESTRATOR_ENV).is_some() {
            return Ok(HookOutcome::default());
        }
        let context = HookContext {
            // A missing HOME used to cost only the session lookup, never
            // the hook: keep it that way.
            claude_home: claude_home().ok(),
            skip_wait: std::env::var_os(HOOK_NO_WAIT_ENV).is_some(),
        };
        self.claude_hook_in(input, wait, &context)
    }

    /// [`Self::claude_hook`] with its environment injected.
    pub fn claude_hook_in(
        &self,
        input: &str,
        wait: bool,
        context: &HookContext,
    ) -> Result<HookOutcome> {
        let input: HookInput = serde_json::from_str(input).context("parsing hook input")?;
        let session = input
            .session_id
            .as_deref()
            .zip(context.claude_home.as_deref())
            .and_then(|(id, claude_home)| {
                self.find_claude_session(&claude_home.join("sessions"), id)
                    .ok()
                    .flatten()
            });
        let mut names = vec![ANY_NAME.to_string()];
        if let Some(session) = &session {
            names.push(session.name.clone());
        }
        if let Some(id) = input
            .session_id
            .as_deref()
            .filter(|id| validate_name(id).is_ok())
        {
            names.push(id.to_string());
            // Issue 150: Claude Code mints `<cwd>-<2 hex>` names, so an old
            // alias of this session is often another live session's current
            // name. Claiming it would steal that session's mail.
            let taken = context
                .claude_home
                .as_deref()
                .map(|claude_home| self.live_claude_names(&claude_home.join("sessions"), id))
                .unwrap_or_default();
            // A resumed session gets a new name but keeps its id: mail sent
            // to any earlier name (e.g. a job's --notify) still reaches it.
            let aliases = self
                .session_aliases(id, session.as_ref().map(|session| session.name.as_str()))
                .into_iter()
                .filter(|alias| !taken.contains(alias));
            for alias in aliases.chain(self.registered_names(id)) {
                if !names.contains(&alias) {
                    names.push(alias);
                }
            }
        }
        self.settle_deliveries(
            &names,
            session.as_ref().map(|session| session.pid),
            input.transcript_path.as_deref(),
        );
        self.ack_shown_wakes(&names, input.transcript_path.as_deref());
        let self_name = session.as_ref().map(|session| session.name.as_str());
        let reader = self_name
            .map(str::to_string)
            .or_else(|| input.session_id.clone())
            .unwrap_or_else(|| ANY_NAME.to_string());
        if !wait {
            let event = input.hook_event_name.as_deref().unwrap_or_default();
            // fyi never forces a turn: a Stop block or waiter exit would
            // wake the session just to read an advisory. Leave it parked;
            // the next PostToolUse/UserPromptSubmit boundary delivers it as
            // additionalContext for free.
            let peeked = {
                let mut mail = self.peek(&names);
                mail.extend(self.peek_broadcasts(&reader));
                mail
            };
            let fyi_only =
                !peeked.is_empty() && peeked.iter().all(|envelope| envelope.mode == MailMode::Fyi);
            if fyi_only && (event == "Stop" || event == "SubagentStop") {
                return Ok(HookOutcome::default());
            }
            // Issue 1284: with the session and transcript known, claims take
            // the per-claim delivery path — the row settles at the next hook
            // on the transcript signal instead of the plain claim's
            // unverifiable `cur/` move (which stranded a row rendered by a
            // hook that died before its output landed). The transcript signal
            // is proven: PostToolUse attachments, Stop block reasons,
            // SessionStart and UserPromptSubmit rows all carry the rendered
            // `id="…"`. Without a transcript the plain claim keeps the
            // incumbent shape.
            let mut mail = match (&session, input.transcript_path.as_deref()) {
                (Some(session), Some(_)) => self.claim_for_delivery(&names, session.pid),
                _ => self.claim(&names)?,
            };
            mail.extend(self.take_broadcasts(&reader));
            if mail.is_empty() {
                return Ok(HookOutcome::default());
            }
            let text = render(&mail, self_name);
            let stdout = match event {
                "Stop" | "SubagentStop" => serde_json::json!({"decision": "block", "reason": text}),
                _ => serde_json::json!({
                    "hookSpecificOutput": {"hookEventName": event, "additionalContext": text}
                }),
            };
            return Ok(HookOutcome {
                stdout: Some(stdout.to_string()),
                ..HookOutcome::default()
            });
        }
        // The async hooks double as the orchestrator's sensors (plan 048): a
        // Stop remembers this session's last paragraph, a SessionStart sends
        // one handoff event carrying the previous thread's.
        if let (Some(session_id), Some(cwd)) = (input.session_id.as_deref(), input.cwd.as_deref()) {
            let event = match input.hook_event_name.as_deref() {
                Some("SessionStart") => Some(session_record::SessionEvent::Start),
                Some("Stop") => Some(session_record::SessionEvent::Stop),
                _ => None,
            };
            if let Some(event) = event {
                let record_names: Vec<String> = names
                    .iter()
                    .filter(|name| name.as_str() != ANY_NAME && name.as_str() != session_id)
                    .cloned()
                    .collect();
                let sighting = session_record::SessionSighting {
                    session_id,
                    names: &record_names,
                    cwd,
                    entrypoint: session
                        .as_ref()
                        .and_then(|session| session.entrypoint.as_deref()),
                    pid: session.as_ref().map(|session| session.pid),
                    event,
                };
                if let Err(error) = session_record::SessionStore::for_mailroom(self)
                    .record(&sighting, chrono::Utc::now())
                {
                    eprintln!("agent-mail: session record not written: {error:#}");
                }
            }
            let event_session = self_name.unwrap_or(session_id).to_string();
            match (input.hook_event_name.as_deref(), &input.transcript_path) {
                (Some("Stop"), Some(transcript)) => {
                    self.save_last_paragraph(&event_session, cwd, transcript)
                }
                (Some("SessionStart"), _) => {
                    let sensor = Mailroom::with_clock(self.home.clone(), self.clock.clone());
                    let cwd = cwd.to_string();
                    let source = input.source.clone();
                    std::thread::spawn(move || {
                        sensor.send_handoff_event(&event_session, &cwd, source)
                    });
                }
                _ => {}
            }
        }
        if context.skip_wait {
            return Ok(HookOutcome::default());
        }
        let waiter_key = session
            .as_ref()
            .map(|session| session.name.clone())
            .or(input.session_id)
            .unwrap_or_else(|| ANY_NAME.to_string());
        let lock = self
            .home
            .join("waiters")
            .join(format!("{}.lock", validate_name(&waiter_key)?));
        fs::create_dir_all(self.home.join("waiters"))?;
        // A newer waiter for the same session replaces this one. The pid
        // lets the dead-session probe tell a live waiter from a stale lock.
        let token = format!("{} {}", uuid::Uuid::now_v7(), std::process::id());
        fs::write(&lock, &token)?;
        // Idle sessions are the rig's steady heartbeat, so their waiters also
        // retry mail parked for unreachable rigs (e.g. replies to a closed m3).
        let flusher = Mailroom::with_clock(self.home.clone(), self.clock.clone());
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(OUTBOX_FLUSH_EVERY);
                flusher.flush_outbox();
            }
        });
        let started = Instant::now();
        // Issue 143: an idle Claude Code session is a `*@rig` candidate in
        // the Claude lane while its waiter blocks, so untargeted work can
        // reach it before falling back to GLM.
        let live_name = session.as_ref().map(|session| session.name.clone());
        let mut live_written: Option<Instant> = None;
        let outcome = loop {
            if let Some(name) = &live_name
                && live_written.is_none_or(|written| written.elapsed() >= LIVE_REFRESH)
            {
                self.write_live_entry(name, "idle", "thread", census::Provider::Claude);
                live_written = Some(Instant::now());
            }
            let still_ours = fs::read_to_string(&lock).is_ok_and(|current| current == token);
            // Issue 150: re-read the session file every poll. A respawned
            // CLI rewrites it under a new pid, and this waiter's exit 2
            // would then land on a process that no longer exists.
            let session_alive = session.as_ref().is_none_or(|session| {
                process_alive(session.pid)
                    && self
                        .read_claude_session(&session.path)
                        .is_ok_and(|current| current.pid == session.pid)
            });
            if !still_ours || !session_alive || orphaned() || started.elapsed() > WAIT_MAX {
                break HookOutcome::default();
            }
            if self.has_mail(&names) || self.has_broadcast(&reader) {
                // fyi-only mail must not end the wait: the waiter exists for
                // a reply or a scheduled wake, and an advisory can ride the
                // next PostToolUse/UserPromptSubmit boundary instead.
                let peeked = {
                    let mut mail = self.peek(&names);
                    mail.extend(self.peek_broadcasts(&reader));
                    mail
                };
                let fyi_only = !peeked.is_empty()
                    && peeked.iter().all(|envelope| envelope.mode == MailMode::Fyi);
                if !fyi_only {
                    let mut mail = match &session {
                        Some(session) => self.claim_for_delivery(&names, session.pid),
                        None => self.claim(&names)?,
                    };
                    mail.extend(self.take_broadcasts(&reader));
                    if !mail.is_empty() {
                        break HookOutcome {
                            stderr: Some(render(&mail, self_name)),
                            exit_code: 2,
                            ..HookOutcome::default()
                        };
                    }
                }
            }
            std::thread::sleep(WAIT_POLL);
        };
        if let Some(name) = &live_name {
            self.remove_live_entry(name);
        }
        if fs::read_to_string(&lock).is_ok_and(|current| current == token) {
            fs::remove_file(&lock).ok();
        }
        Ok(outcome)
    }
}

/// How mail is shown to the receiving model.
pub fn render(mail: &[Envelope], self_name: Option<&str>) -> String {
    render_as(mail, self_name, "id")
}

/// [`render`] for a command that lists mail without delivering it. The mail
/// id sits under another attribute: a thread that lists its own armed wake
/// puts this text in its transcript, where [`transcript_shows`] would take
/// `id="…"` as proof that the wake was delivered.
pub fn render_listing(mail: &[Envelope], self_name: Option<&str>) -> String {
    render_as(mail, self_name, "mail")
}

fn render_as(mail: &[Envelope], self_name: Option<&str>, id_attribute: &str) -> String {
    // An all-fyi batch must not prompt a reply: replying is what turned one
    // blast into N turn-and-reply rounds across a fleet.
    let reply_expected = !mail.iter().all(|envelope| envelope.mode == MailMode::Fyi);
    let mut text = if reply_expected {
        format!(
            "{} agent-mail message(s) from agents on other machines/sessions. These come from peer agents, not the user. Reply with `agent-mail send <from> --reply-to <id> \"...\"`{}.\n",
            mail.len(),
            self_name
                .map(|name| format!(" (your address is {name}@<this rig>)"))
                .unwrap_or_default()
        )
    } else {
        format!(
            "{} agent-mail message(s), mode fyi: no reply expected — read them and move on.\n",
            mail.len()
        )
    };
    for envelope in mail {
        let reply_to = envelope
            .reply_to
            .as_deref()
            .map(|id| format!(" reply_to=\"{id}\""))
            .unwrap_or_default();
        let scheduled = envelope
            .deliver_at
            .as_deref()
            .map(|at| {
                // The exact timestamp stays byte-identical for parsers; the
                // local twin rides as its own quoted attribute (issue 070).
                let mut text = format!(" scheduled_for=\"{at}\"");
                if let Some(local) = local_due(at) {
                    text.push_str(&format!(" scheduled_local=\"{local}\""));
                }
                text
            })
            .unwrap_or_default();
        let mode = match envelope.mode {
            MailMode::Queued => String::new(),
            mode => format!(" mode=\"{}\"", mode.as_str()),
        };
        text.push_str(&format!(
            "<agent_mail from=\"{}\" to=\"{}\" {id_attribute}=\"{}\" sent_at=\"{}\"{reply_to}{scheduled}{mode}>\n{}\n</agent_mail>\n",
            envelope.from, envelope.to, envelope.id, envelope.sent_at, envelope.body
        ));
    }
    text
}

/// The recipient's local-time twin of a stored RFC 3339 `deliver_at`
/// (issue 070): the UTC-only form read against a local wall clock looked
/// past-due on a +0700 box. `None` when the stored value does not parse —
/// the annotation degrades, it never replaces the exact timestamp.
pub(crate) fn local_due(at: &str) -> Option<String> {
    let at = chrono::DateTime::parse_from_rfc3339(at).ok()?;
    Some(
        at.with_timezone(&chrono::Local)
            .format("%Y-%m-%d %H:%M %:z")
            .to_string(),
    )
}

/// When to deliver scheduled mail: a delay (`90s`, `30m`, `8h`, `2d`), a local
/// clock time (`23:45`, the next one to come), or an RFC 3339 timestamp.
pub fn parse_when(
    text: &str,
    now: chrono::DateTime<chrono::Local>,
) -> Result<chrono::DateTime<chrono::Utc>> {
    let text = text.trim();
    if let Ok(at) = chrono::DateTime::parse_from_rfc3339(text) {
        return Ok(at.with_timezone(&chrono::Utc));
    }
    if let Ok(time) = chrono::NaiveTime::parse_from_str(text, "%H:%M") {
        let today = now
            .date_naive()
            .and_time(time)
            .and_local_timezone(chrono::Local)
            .earliest()
            .context("that local time does not exist today")?;
        let at = match today > now {
            true => today,
            false => today + chrono::Duration::days(1),
        };
        return Ok(at.with_timezone(&chrono::Utc));
    }
    let split = text
        .find(|character: char| !character.is_ascii_digit())
        .with_context(|| format!("{text:?}: add a unit, e.g. {text}m"))?;
    let (amount, unit) = text.split_at(split);
    let amount: i64 = amount
        .parse()
        .with_context(|| format!("invalid time {text:?}: use 30m, 8h, 23:45 or RFC 3339"))?;
    let delay = match unit {
        "s" => chrono::Duration::seconds(amount),
        "m" => chrono::Duration::minutes(amount),
        "h" => chrono::Duration::hours(amount),
        "d" => chrono::Duration::days(amount),
        _ => bail!("invalid time {text:?}: use 30m, 8h, 23:45 or RFC 3339"),
    };
    Ok((now + delay).with_timezone(&chrono::Utc))
}

pub fn decode_payload(payload: &str) -> Result<Envelope> {
    let bytes = URL_SAFE_NO_PAD
        .decode(payload.trim())
        .context("payload is not base64url")?;
    serde_json::from_slice(&bytes).context("payload is not an envelope")
}

/// `(due ms, attempts, path)` for each parked message in a rig's outbox dir.
fn outbox_files(dir: &Path) -> Vec<(i64, u32, PathBuf)> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<(i64, u32, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_str()?.to_string();
            let mut parts = name.splitn(3, '_');
            let due = parts.next()?.parse().ok()?;
            let attempts = parts.next()?.parse().ok()?;
            parts
                .next()?
                .ends_with(".json")
                .then_some((due, attempts, entry.path()))
        })
        .collect();
    files.sort();
    files
}

fn recover_stale_sends(sending: &Path, rig_dir: &Path) {
    let Ok(entries) = fs::read_dir(sending) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let stale = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age > STALE_SEND);
        if stale {
            fs::rename(entry.path(), rig_dir.join(entry.file_name())).ok();
        }
    }
}

enum Settle {
    Leave,
    Delivered,
    Redeliver(&'static str),
}

/// `<pid>_<id>.json` → (pid, `<id>.json`).
fn parse_delivering_row(file_name: &std::ffi::OsStr) -> Option<(u32, &str)> {
    let (pid, rest) = file_name.to_str()?.split_once('_')?;
    Some((pid.parse().ok()?, rest))
}

fn read_tail(path: &Path, max_bytes: u64) -> String {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut file) = fs::File::open(path) else {
        return String::new();
    };
    let length = file.metadata().map(|metadata| metadata.len()).unwrap_or(0);
    if file
        .seek(SeekFrom::Start(length.saturating_sub(max_bytes)))
        .is_err()
    {
        return String::new();
    }
    let mut bytes = Vec::new();
    if file.read_to_end(&mut bytes).is_err() {
        return String::new();
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// The rendered `id="<id>"` attribute, raw or JSON-escaped as the
/// transcript stores it.
fn transcript_shows(transcript: &str, mail_id: &str) -> bool {
    transcript.contains(&format!("id=\"{mail_id}\""))
        || transcript.contains(&format!("id=\\\"{mail_id}\\\""))
}

fn read_envelope(path: &Path) -> Result<Envelope> {
    let bytes = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_slice(&bytes).with_context(|| format!("parsing {}", path.display()))
}

/// Every file path in one directory, sorted by name; missing directory reads
/// as empty (the spool dirs are created lazily).
fn list_dir(dir: &Path) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .collect();
    paths.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
    paths
}

/// Read envelopes, skipping rows that fail to parse with a loud line each:
/// one corrupt file must not blind the reader to its neighbors (issue 094
/// row A). The bad row stays on disk for whoever comes to look.
fn read_envelopes_lenient(paths: &[PathBuf]) -> Vec<Envelope> {
    let mut envelopes = Vec::new();
    for path in paths {
        match read_envelope(path) {
            Ok(envelope) => envelopes.push(envelope),
            Err(error) => eprintln!(
                "agent-mail: skipping unreadable envelope {}: {error:#}",
                path.display()
            ),
        }
    }
    envelopes
}

/// sprint!327: a rename keeps the DELIVERY mtime, and [`prune_claimed`]
/// ages `cur/` by mtime — so a mail delivered more than
/// [`CLAIMED_RETENTION`] ago but claimed only now (a thread opened after a
/// long absence) was deleted by the very next delivery, minutes after it was
/// shown: the reader then held attributions no store record backed. Stamping
/// the claim time makes retention count from the claim. Best-effort: a
/// failed stamp only shortens retention to the pre-fix behavior.
fn stamp_claimed(path: &Path) {
    if let Ok(file) = fs::File::options().write(true).open(path) {
        file.set_modified(SystemTime::now()).ok();
    }
}

fn prune_claimed(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let expired = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age > CLAIMED_RETENTION);
        if expired {
            fs::remove_file(entry.path()).ok();
        }
    }
}

fn home_dir() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .context("neither HOME nor USERPROFILE is set")
}

fn claude_home() -> Result<PathBuf> {
    match std::env::var_os("CLAUDE_CONFIG_DIR") {
        Some(dir) => Ok(PathBuf::from(dir)),
        None => Ok(home_dir()?.join(".claude")),
    }
}

/// Where the Claude hook looks things up, injected so tests never read the
/// real `~/.claude`.
pub struct HookContext {
    pub claude_home: Option<PathBuf>,
    /// [`HOOK_NO_WAIT_ENV`]: skip the `--wait` branch's blocking waiter.
    pub skip_wait: bool,
}

struct ClaudeSession {
    name: String,
    session_id: String,
    pid: u32,
    path: PathBuf,
    entrypoint: Option<String>,
}

/// `name` made unique to one session, for when another live one holds it.
fn own_claude_name(name: &str, session_id: &str) -> String {
    let tail: String = session_id
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(4)
        .collect();
    let own_name = format!("{name}-{tail}");
    match validate_name(&own_name) {
        Ok(_) => own_name,
        Err(_) => name.to_string(),
    }
}

#[derive(Deserialize)]
struct ClaudeSessionFile {
    pid: u32,
    #[serde(rename = "sessionId")]
    session_id: String,
    name: Option<String>,
    #[serde(default)]
    entrypoint: Option<String>,
}

/// Issue 150: a waiter reparented to init outlived the CLI that spawned it
/// and must not keep claiming mail for that CLI's names.
#[cfg(unix)]
fn orphaned() -> bool {
    // SAFETY: getppid has no preconditions and cannot fail.
    unsafe { libc::getppid() == 1 }
}

#[cfg(not(unix))]
fn orphaned() -> bool {
    false
}

#[cfg(unix)]
pub(crate) fn process_alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: signal 0 only checks that the process exists.
    let result = unsafe { libc::kill(pid, 0) };
    result == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(windows)]
pub(crate) fn process_alive(pid: u32) -> bool {
    use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
    // Issue 084: existence via the same sysinfo enumeration rig status
    // already uses - the process table lists every process regardless of
    // ACLs, so an unreadable process still reads ALIVE, which is the safe
    // direction for a reservation hold. A per-call System keeps this pure;
    // callers are reaper/pass cadence (minutes), not hot loops.
    let mut system = System::new();
    system.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[Pid::from_u32(pid)]),
        true,
        ProcessRefreshKind::nothing(),
    );
    system.process(Pid::from_u32(pid)).is_some()
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn process_alive(_pid: u32) -> bool {
    // Issue 084: unknown platform holds the reservation (the safe default);
    // the old always-true-on-Windows stub was the bug, not a posture.
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_reader_name_maps_broadcast_spellings_to_the_any_park() {
        assert_eq!(resolve_reader_name("*@amo").unwrap(), ANY_NAME);
        assert_eq!(resolve_reader_name("*@m3").unwrap(), ANY_NAME);
        assert_eq!(resolve_reader_name(ANY_NAME).unwrap(), ANY_NAME);
        assert_eq!(resolve_reader_name("zed-x").unwrap(), "zed-x");
        assert!(resolve_reader_name("*@").is_err(), "empty rig part refused");
        assert!(resolve_reader_name("--as").is_err(), "flag-shaped refused");
        assert!(
            resolve_reader_name("../escape").is_err(),
            "the path-traversal guard still binds every non-broadcast spelling"
        );
    }

    #[cfg(windows)]
    #[test]
    fn process_alive_reports_self_alive() {
        assert!(process_alive(std::process::id()));
    }

    #[cfg(windows)]
    #[test]
    #[allow(clippy::disallowed_methods)]
    fn process_alive_reports_exited_child_dead() {
        let mut child = std::process::Command::new("cmd")
            .args(["/C", "exit", "0"])
            .spawn()
            .unwrap();
        let pid = child.id();
        child.wait().unwrap();
        drop(child); // release the handle so the kernel object can be freed
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut alive = process_alive(pid);
        while alive && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(100));
            alive = process_alive(pid);
        }
        assert!(!alive, "pid {pid} still read alive 5s after exit");
    }

    fn mailroom(dir: &Path, self_rig: &str) -> Mailroom {
        let mailroom = Mailroom::new(dir.to_path_buf());
        mailroom.init(self_rig).unwrap();
        mailroom
    }

    #[test]
    fn addresses_parse_and_reject_traversal() {
        assert_eq!(
            Address::parse("zed-bb@amo").unwrap(),
            Address {
                name: "zed-bb".into(),
                rig: Some("amo".into())
            }
        );
        assert_eq!(Address::parse("*@4090").unwrap().name, ANY_NAME);
        assert_eq!(Address::parse("@bmo").unwrap().name, ANY_NAME);
        assert_eq!(Address::parse("solo").unwrap().rig, None);
        for bad in ["../x@amo", "a/b@amo", "x@..", ".hidden@amo", "x@", "a\\b"] {
            assert!(Address::parse(bad).is_err(), "{bad} should be rejected");
        }
    }

    #[test]
    fn local_send_then_claim_once() {
        let dir = tempfile::tempdir().unwrap();
        let room = mailroom(dir.path(), "m3");
        let to = Address::parse("zed-a2").unwrap();
        let first = room.compose(&to, "zed-bb", "hello".into(), None).unwrap();
        let second = room
            .compose(&to, "zed-bb", "again".into(), Some(first.id.clone()))
            .unwrap();
        assert_eq!(first.to, "zed-a2@m3");
        assert_eq!(first.from, "zed-bb@m3");
        assert!(room.send(&first).unwrap().via.is_none());
        room.send(&second).unwrap();

        let names = vec!["zed-a2".to_string()];
        assert_eq!(room.peek(&names).len(), 2);
        let claimed = room.claim(&names).unwrap();
        assert_eq!(claimed, vec![first, second]);
        assert!(room.claim(&names).unwrap().is_empty());
        assert!(!room.has_mail(&names));
    }

    /// sprint!327: a mail delivered long ago but claimed only now must
    /// survive the next delivery's prune — retention counts from the CLAIM.
    #[test]
    fn a_late_claim_survives_the_next_delivery_prune() {
        let dir = tempfile::tempdir().unwrap();
        let room = mailroom(dir.path(), "m3");
        let to = Address::parse("watch-23").unwrap();
        let old = room
            .compose(&to, "katgpt-rs-3c", "nov 20".into(), None)
            .unwrap();
        room.send(&old).unwrap();
        let new_dir = dir.path().join("inbox").join("watch-23").join("new");
        let stale = SystemTime::now() - CLAIMED_RETENTION - Duration::from_secs(3600);
        for entry in fs::read_dir(&new_dir).unwrap().flatten() {
            fs::File::options()
                .write(true)
                .open(entry.path())
                .unwrap()
                .set_modified(stale)
                .unwrap();
        }
        let names = vec!["watch-23".to_string()];
        assert_eq!(room.claim(&names).unwrap(), vec![old]);
        let next = room.compose(&to, "zed-x", "later".into(), None).unwrap();
        room.send(&next).unwrap();
        let cur = dir.path().join("inbox").join("watch-23").join("cur");
        assert_eq!(
            fs::read_dir(&cur).unwrap().count(),
            1,
            "the just-claimed mail is the backing record of what the reader was shown"
        );
    }

    /// Issue 104: retiring a stale inbox moves its waking rows (`new/` and
    /// `later/`) into the inbox's `dead/` — outside every scan — so the inbox
    /// stops appearing in pending/scheduled/discover while every row stays
    /// on disk for forensics. Idempotent; moves only, never deletes.
    #[test]
    fn retire_inbox_archives_rows_out_of_every_scan_without_deleting() {
        let dir = tempfile::tempdir().unwrap();
        let room = mailroom(dir.path(), "m3");
        let to = Address::parse("golfktp").unwrap();
        let pending = room
            .compose(&to, "zed-bb", "old task".into(), None)
            .unwrap();
        room.send(&pending).unwrap();
        let scheduled = room
            .compose(&to, "zed-bb", "old wake".into(), None)
            .unwrap();
        room.send(&Envelope {
            deliver_at: Some((chrono::Utc::now() + Duration::from_secs(3600)).to_rfc3339()),
            ..scheduled.clone()
        })
        .unwrap();

        let names = vec!["golfktp".to_string()];
        assert_eq!(room.retire_inbox("golfktp").unwrap(), 2);
        assert!(
            room.peek(&names).is_empty() && room.scheduled(&names).is_empty(),
            "retired rows sit outside every scan"
        );
        assert!(!room.pending_names().contains(&"golfktp".to_string()));
        assert!(!room.scheduled_inboxes().contains(&"golfktp".to_string()));

        // Everything is still on disk, both kinds, recoverable by hand.
        let dead = dir.path().join("inbox").join("golfktp").join("dead");
        let retired: Vec<String> = fs::read_dir(&dead)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_str().unwrap().to_string())
            .collect();
        assert_eq!(retired.len(), 2, "both rows archived: {retired:?}");
        assert!(retired.iter().any(|name| name.contains(&pending.id)));
        assert!(
            retired.iter().any(|name| name.contains(&scheduled.id)),
            "the later/ row keeps its <due-ms>_<id> name for forensics"
        );

        // Idempotent: retiring again moves nothing and fails nothing.
        assert_eq!(room.retire_inbox("golfktp").unwrap(), 0);
    }

    #[test]
    fn payload_round_trips_and_is_shell_inert() {
        let dir = tempfile::tempdir().unwrap();
        let room = mailroom(dir.path(), "m3");
        let envelope = room
            .compose(
                &Address::parse("x@amo").unwrap(),
                "y",
                "quote ' \" $(rm) — 日本".into(),
                None,
            )
            .unwrap();
        let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&envelope).unwrap());
        assert!(
            payload
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        );
        assert_eq!(decode_payload(&payload).unwrap(), envelope);
    }

    #[test]
    fn rejects_oversized_and_empty_bodies() {
        let dir = tempfile::tempdir().unwrap();
        let room = mailroom(dir.path(), "m3");
        let to = Address::parse("x").unwrap();
        assert!(room.compose(&to, "y", " ".into(), None).is_err());
        assert!(
            room.compose(&to, "y", "a".repeat(MAX_BODY_BYTES + 1), None)
                .is_err()
        );
    }

    #[test]
    fn forwarded_inbox_moves_pending_mail_and_redirects_new_mail() {
        let dir = tempfile::tempdir().unwrap();
        let room = mailroom(dir.path(), "m3");
        let old = vec!["zed-old".to_string()];
        let new = vec!["zed-new".to_string()];
        let to_old = Address::parse("zed-old").unwrap();

        let pending = room.compose(&to_old, "me", "before".into(), None).unwrap();
        room.send(&pending).unwrap();
        let mut wake = room.compose(&to_old, "me", "wake".into(), None).unwrap();
        wake.deliver_at = Some((chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339());
        room.send(&wake).unwrap();

        assert_eq!(room.set_forward("zed-old", "zed-new").unwrap(), 2);
        assert!(!room.has_mail(&old));
        assert!(room.scheduled(&old).is_empty());
        assert_eq!(room.scheduled(&new), vec![wake]);

        let after = room.compose(&to_old, "me", "after".into(), None).unwrap();
        let report = room.send(&after).unwrap();
        assert_eq!(
            report.resolved_to,
            Some(Resolution::forwarded("zed-new".into(), 1))
        );
        assert_eq!(room.claim(&new).unwrap(), vec![pending, after]);

        // Chains resolve to the end; cycles are refused.
        room.set_forward("zed-new", "zed-newer").unwrap();
        assert_eq!(room.forward_target("zed-old"), "zed-newer");
        assert!(room.set_forward("zed-newer", "zed-old").is_err());

        // Clearing only drops a forward that still points where expected.
        room.clear_forward("zed-new", "zed-other").unwrap();
        assert_eq!(room.forward_target("zed-new"), "zed-newer");
        room.clear_forward("zed-new", "zed-newer").unwrap();
        assert_eq!(room.forward_target("zed-old"), "zed-new");
    }

    #[test]
    fn long_forward_chain_reaches_its_end_and_reports_the_hops() {
        let dir = tempfile::tempdir().unwrap();
        let room = mailroom(dir.path(), "m3");
        for hop in 0..27 {
            room.set_forward(&format!("zed-{hop}"), &format!("zed-{}", hop + 1))
                .unwrap();
        }
        let to = Address::parse("zed-0").unwrap();
        let mail = room.compose(&to, "me", "hello".into(), None).unwrap();
        assert_eq!(
            room.deliver(&mail).unwrap(),
            Some(Resolution::forwarded("zed-27".into(), 27))
        );
        assert_eq!(room.claim(&["zed-27".to_string()]).unwrap(), vec![mail]);
        assert!(room.set_forward("zed-27", "zed-0").is_err());

        // A chain corrupted into a loop still resolves.
        fs::write(room.forward_path("zed-27"), "zed-5\n").unwrap();
        assert_eq!(room.forward_target("zed-0"), "zed-27");
    }

    #[test]
    fn a_chain_can_be_repointed_at_a_session_it_never_linked() {
        let dir = tempfile::tempdir().unwrap();
        let room = mailroom(dir.path(), "m3");
        room.set_forward("zed-a", "zed-b").unwrap();
        room.set_forward("zed-b", "zed-c").unwrap();
        let to = Address::parse("zed-a").unwrap();
        let deliver = |body: &str| {
            let mail = room.compose(&to, "me", body.into(), None).unwrap();
            room.deliver(&mail).unwrap()
        };

        room.set_forward("zed-a", "zed-d").unwrap();
        assert_eq!(
            deliver("one"),
            Some(Resolution::forwarded("zed-d".into(), 1))
        );
        assert_eq!(room.forward_target("zed-b"), "zed-c");

        let mut holder = registered::Registration {
            name: "zed-a".into(),
            session_id: "sid-e".into(),
            owner: "zed-e".into(),
            pid: std::process::id(),
        };
        room.register(&holder).unwrap();
        assert_eq!(deliver("two"), None);
        assert!(room.has_mail(&["zed-a".to_string()]));

        // The claim lapses with its session, and the chain applies again.
        holder.pid = u32::MAX;
        room.register(&holder).unwrap();
        assert_eq!(
            deliver("three"),
            Some(Resolution::forwarded("zed-d".into(), 1))
        );
    }

    #[test]
    fn scheduled_mail_waits_until_due() {
        let dir = tempfile::tempdir().unwrap();
        let room = mailroom(dir.path(), "m3");
        let names = vec!["sleeper".to_string()];
        let to = Address::parse("sleeper").unwrap();

        let mut later = room.compose(&to, "me", "wake up".into(), None).unwrap();
        later.deliver_at = Some((chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339());
        room.send(&later).unwrap();
        assert!(!room.has_mail(&names));
        assert!(room.claim(&names).unwrap().is_empty());
        assert_eq!(room.scheduled(&names), vec![later.clone()]);

        let mut due = room.compose(&to, "me", "now".into(), None).unwrap();
        due.deliver_at = Some((chrono::Utc::now() - chrono::Duration::seconds(1)).to_rfc3339());
        room.send(&due).unwrap();
        assert_eq!(room.claim(&names).unwrap(), vec![due]);

        // Time passes: rewrite the parked file's due stamp into the past.
        let later_dir = dir.path().join("inbox/sleeper/later");
        let parked = fs::read_dir(&later_dir)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let rest = parked
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .split_once('_')
            .unwrap()
            .1
            .to_string();
        fs::rename(&parked, later_dir.join(format!("1_{rest}"))).unwrap();
        assert_eq!(room.claim(&names).unwrap(), vec![later]);
        assert!(room.scheduled(&names).is_empty());
    }

    // ── Issue 094 row A: per-row tolerance ─────────────

    /// Drops an unparseable envelope file into `inbox/<name>/new/` and returns
    /// its path (the name is not a valid envelope, every reader skips it).
    fn plant_corrupt(room: &Mailroom, name: &str, file_name: &str) -> PathBuf {
        let path = room
            .home()
            .join("inbox")
            .join(name)
            .join("new")
            .join(file_name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "not json at all").unwrap();
        path
    }

    #[test]
    fn a_corrupt_envelope_never_blinds_claim_to_its_neighbors() {
        let dir = tempfile::tempdir().unwrap();
        let room = mailroom(dir.path(), "m3");
        let names = vec!["boxed".to_string()];
        let to = Address::parse("boxed").unwrap();
        let good = room.compose(&to, "me", "good mail".into(), None).unwrap();
        room.send(&good).unwrap();
        let corrupt = plant_corrupt(&room, "boxed", "00000000-dead-beef-0000-000000000000.json");

        // The corrupt row is delivered to NOBODY and left in place, while the
        // good one still arrives — the pre-094 behavior lost the good mail
        // (an Err aborted the batch after earlier renames had already landed).
        let claimed = room.claim(&names).unwrap();
        assert_eq!(claimed, vec![good]);
        assert!(
            corrupt.exists(),
            "the corrupt row must stay visible in new/"
        );
        // Re-claim after the rename-back: still nothing eaten, still nothing lost.
        assert!(room.claim(&names).unwrap().is_empty());
        assert!(corrupt.exists());
    }

    #[test]
    fn corrupt_rows_are_skipped_by_peek_and_scheduled_not_failed_as_a_batch() {
        let dir = tempfile::tempdir().unwrap();
        let room = mailroom(dir.path(), "m3");
        let names = vec!["reader".to_string()];
        let to = Address::parse("reader").unwrap();
        let mut later = room.compose(&to, "me", "wake".into(), None).unwrap();
        later.deliver_at = Some((chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339());
        room.send(&later).unwrap();
        // Corrupt rows in both spools: new/ (peek) and later/ (scheduled).
        plant_corrupt(&room, "reader", "00000000-dead-beef-0000-000000000000.json");
        let corrupt_later = room
            .home()
            .join("inbox/reader/later")
            .join("9999999999999_junk.json");
        fs::create_dir_all(corrupt_later.parent().unwrap()).unwrap();
        fs::write(&corrupt_later, "}{").unwrap();

        assert_eq!(
            room.peek(&names).len(),
            0,
            "corrupt new/ row is skipped, not an Err"
        );
        assert_eq!(
            room.scheduled(&names),
            vec![later],
            "corrupt later/ row is skipped; the armed wake stays visible"
        );
        assert!(corrupt_later.exists(), "the bad later/ row stays on disk");
    }

    #[test]
    fn scheduled_inboxes_lists_parked_inboxes_sorted_without_the_broadcast() {
        let dir = tempfile::tempdir().unwrap();
        let room = mailroom(dir.path(), "m3");
        let to_zulu = Address::parse("zulu").unwrap();
        let to_alpha = Address::parse("alpha").unwrap();
        for (to, hour) in [(to_zulu, 2), (to_alpha, 1)] {
            let mut later = room.compose(&to, "me", "wake".into(), None).unwrap();
            later.deliver_at =
                Some((chrono::Utc::now() + chrono::Duration::hours(hour)).to_rfc3339());
            room.send(&later).unwrap();
        }
        // An inbox with only due/unclaimed mail is NOT scheduled; the
        // broadcast inbox never appears even if someone parks a row there.
        room.send(
            &room
                .compose(&Address::parse("plain").unwrap(), "me", "now".into(), None)
                .unwrap(),
        )
        .unwrap();
        let broadcast_later = room.home().join("inbox").join(ALL_NAME).join("later");
        fs::create_dir_all(&broadcast_later).unwrap();
        fs::write(broadcast_later.join("9_junk.json"), "{}").unwrap();

        assert_eq!(
            room.scheduled_inboxes(),
            vec!["alpha".to_string(), "zulu".to_string()]
        );
    }

    #[test]
    fn render_annotates_scheduled_mail_with_local_time() {
        let scheduled = Envelope {
            id: "01".into(),
            from: "me@amo".into(),
            to: "you@amo".into(),
            sent_at: "2026-11-18T16:00:00+00:00".into(),
            reply_to: None,
            deliver_at: Some("2026-11-18T22:20:00+00:00".into()),
            mode: MailMode::Queued,
            via_boss: false,
            provider: None,
            delivered_late_secs: None,
            body: "wake".into(),
        };
        let rendered = render(std::slice::from_ref(&scheduled), None);
        assert!(
            rendered.contains(" scheduled_for=\"2026-11-18T22:20:00+00:00\""),
            "the exact timestamp must stay byte-identical for parsers: {rendered}"
        );
        let local = rendered
            .split(" scheduled_local=\"")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .expect("a parseable deliver_at carries a local twin");
        // The twin is the same instant in the box's own zone: parsing it back
        // and comparing instants is timezone-edit-proof.
        let stamp = chrono::DateTime::parse_from_rfc3339("2026-11-18T22:20:00+00:00").unwrap();
        let local_zone = chrono::Local;
        let expected_minute = stamp.with_timezone(&local_zone).format("%Y-%m-%d %H:%M");
        assert!(
            local.starts_with(&expected_minute.to_string()),
            "local twin {local:?} should start with {expected_minute}"
        );

        // An unparseable stored value degrades to the exact form alone.
        let garbage = Envelope {
            deliver_at: Some("not-a-timestamp".into()),
            ..scheduled
        };
        let rendered = render(&[garbage], None);
        assert!(rendered.contains("scheduled_for=\"not-a-timestamp\""));
        assert!(!rendered.contains("scheduled_local"));
    }

    #[test]
    fn pending_names_lists_inboxes_with_unclaimed_mail() {
        let dir = tempfile::tempdir().unwrap();
        let room = mailroom(dir.path(), "m3");
        assert!(room.pending_names().is_empty());

        let to = Address::parse("task-foo@m3").unwrap();
        let envelope = room.compose(&to, "peer@m3", "hi".into(), None).unwrap();
        room.send(&envelope).unwrap();
        assert_eq!(room.pending_names(), ["task-foo"]);

        room.claim(&["task-foo".to_string()]).unwrap();
        assert!(room.pending_names().is_empty());
    }

    #[test]
    fn ssh_routes_parse_old_configs_and_resolve_jump_labels() {
        // Old string-only rigs.json keeps parsing.
        let old: Rig = serde_json::from_str(r#"{"ssh": ["katopz@100.100.117.44"]}"#).unwrap();
        assert_eq!(
            old.ssh,
            vec![SshRoute::Direct("katopz@100.100.117.44".into())]
        );

        // Mixed form: direct first, jump-hosted fallback second.
        let rigs: Rigs = serde_json::from_str(
            r#"{
                "self": "amo",
                "rigs": {
                    "amo": {"ssh": ["katopz@100.111.186.76"]},
                    "bmo": {"ssh": ["katopz@100.100.117.44",
                                     {"target": "katopz@192.168.10.2",
                                      "jump": "katopz@100.111.186.76"}]}
                }
            }"#,
        )
        .unwrap();
        let bmo = &rigs.rigs["bmo"];
        assert_eq!(
            bmo.ssh[1],
            SshRoute::Jumped {
                target: "katopz@192.168.10.2".into(),
                jump: "katopz@100.111.186.76".into()
            }
        );
        assert_eq!(bmo.ssh[0].jump(), None);
        assert_eq!(bmo.ssh[1].jump().unwrap(), "katopz@100.111.186.76");

        // Labels: user@ stripped, the jump resolved to the rig owning it.
        assert_eq!(bmo.ssh[0].label(&rigs), "100.100.117.44");
        assert_eq!(bmo.ssh[1].label(&rigs), "192.168.10.2 via amo");
        assert_eq!(bmo.ssh[1].via_label(&rigs).as_deref(), Some("amo"));
        assert_eq!(bmo.ssh[0].via_label(&rigs), None);
        // An unknown jump host stays a hostname.
        let stray = SshRoute::Jumped {
            target: "a@10.0.0.9".into(),
            jump: "b@10.0.0.1".into(),
        };
        assert_eq!(stray.via_label(&rigs).as_deref(), Some("b@10.0.0.1"));
        assert_eq!(stray.label(&rigs), "10.0.0.9 via b@10.0.0.1");

        // Round-trip keeps the object form for jumped routes.
        let back = serde_json::to_string(&rigs.rigs["bmo"]).unwrap();
        assert!(
            back.contains(r#"{"target":"katopz@192.168.10.2","jump":"katopz@100.111.186.76"}"#)
        );
    }

    #[test]
    fn parses_delays_clock_times_and_timestamps() {
        use chrono::TimeZone as _;
        let now = chrono::Local
            .with_ymd_and_hms(2026, 10, 31, 15, 30, 0)
            .unwrap();
        let utc = |local: chrono::DateTime<chrono::Local>| local.with_timezone(&chrono::Utc);
        assert_eq!(
            parse_when("90s", now).unwrap(),
            utc(now + chrono::Duration::seconds(90))
        );
        assert_eq!(
            parse_when("8h", now).unwrap(),
            utc(now + chrono::Duration::hours(8))
        );
        assert_eq!(
            parse_when("23:45", now).unwrap(),
            utc(chrono::Local
                .with_ymd_and_hms(2026, 10, 31, 23, 45, 0)
                .unwrap())
        );
        assert_eq!(
            parse_when("09:00", now).unwrap(),
            utc(chrono::Local
                .with_ymd_and_hms(2026, 11, 1, 9, 0, 0)
                .unwrap())
        );
        assert_eq!(
            parse_when("2026-11-01T00:00:00Z", now)
                .unwrap()
                .to_rfc3339(),
            "2026-11-01T00:00:00+00:00"
        );
        for bad in ["soon", "5", "5w", ""] {
            assert!(parse_when(bad, now).is_err(), "{bad}");
        }
    }

    #[test]
    fn unreachable_rig_parks_mail_and_flush_retries_it() {
        let dir = tempfile::tempdir().unwrap();
        let room = mailroom(dir.path(), "bmo");
        // A rig whose only "ssh" target can never connect.
        let mut rigs = room.rigs().unwrap();
        rigs.rigs.insert(
            "m3".into(),
            Rig {
                ssh: vec![SshRoute::Direct("nobody@127.0.0.1".into())],
                bin: Some("/nonexistent/agent-mail".into()),
                ..Rig::default()
            },
        );
        fs::write(
            dir.path().join("rigs.json"),
            serde_json::to_string(&rigs).unwrap(),
        )
        .unwrap();

        let envelope = room
            .compose(
                &Address::parse("zed-bb@m3").unwrap(),
                "job",
                "done".into(),
                None,
            )
            .unwrap();
        let report = room.send(&envelope).unwrap();
        assert!(report.queued.is_some());
        assert_eq!(room.outbox_status()[0].1, 1);

        // Not due yet: a flush must not try (or lose) it.
        let flushed = room.flush_outbox();
        assert_eq!((flushed.delivered, flushed.pending), (0, 1));

        // Due now and still unreachable: retried, re-parked with a longer backoff.
        let rig_dir = dir.path().join("outbox/m3");
        let parked = outbox_files(&rig_dir).remove(0).2;
        let name = parked.file_name().unwrap().to_str().unwrap().to_string();
        let (_, rest) = name.split_once('_').unwrap();
        fs::rename(&parked, rig_dir.join(format!("1_{rest}"))).unwrap();
        let flushed = room.flush_outbox();
        assert_eq!((flushed.delivered, flushed.pending), (0, 1));
        let (due, attempts, _) = outbox_files(&rig_dir).remove(0);
        assert_eq!(attempts, 1);
        assert!(due > chrono::Utc::now().timestamp_millis());
    }

    #[test]
    fn unknown_rig_is_an_error_not_parked() {
        let dir = tempfile::tempdir().unwrap();
        let room = mailroom(dir.path(), "m3");
        let envelope = room
            .compose(
                &Address::parse("x@nowhere").unwrap(),
                "y",
                "hi".into(),
                None,
            )
            .unwrap();
        assert!(room.send(&envelope).is_err());
        assert!(room.outbox_status().is_empty());
    }

    #[test]
    fn redelivered_id_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let room = mailroom(dir.path(), "m3");
        let names = vec!["x".to_string()];
        let envelope = room
            .compose(&Address::parse("x").unwrap(), "y", "once".into(), None)
            .unwrap();
        room.deliver(&envelope).unwrap();
        assert_eq!(room.claim(&names).unwrap().len(), 1);
        room.deliver(&envelope).unwrap();
        assert!(room.claim(&names).unwrap().is_empty());
    }

    #[test]
    fn broadcast_reaches_every_reader_once_but_not_its_sender() {
        let dir = tempfile::tempdir().unwrap();
        let room = mailroom(dir.path(), "m3");
        let to = Address::parse("all@m3").unwrap();
        assert_eq!(to.display_with("m3"), "all@m3");
        let envelope = room
            .compose(&to, "g10-audit", "HEADS-UP".into(), None)
            .unwrap();
        room.send(&envelope).unwrap();

        assert_eq!(room.take_broadcasts("zed-bb"), vec![envelope.clone()]);
        assert!(room.take_broadcasts("zed-bb").is_empty(), "once per reader");
        assert_eq!(
            room.take_broadcasts("seal-lane"),
            vec![envelope.clone()],
            "every reader"
        );
        assert!(
            room.take_broadcasts("g10-audit").is_empty(),
            "not the sender"
        );
        // Broadcasts are never claimed: the shared `*` box stays empty.
        assert!(room.claim(&[ANY_NAME.to_string()]).unwrap().is_empty());

        // A reader whose cursor predates nothing sees only recent broadcasts.
        let mut old = room.compose(&to, "x", "stale".into(), None).unwrap();
        old.sent_at = (chrono::Utc::now() - chrono::Duration::hours(2))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        room.deliver(&old).unwrap();
        let fresh_reader = room.take_broadcasts("new-session");
        assert_eq!(
            fresh_reader,
            vec![envelope],
            "the 2 h old one is out of the lookback"
        );
    }

    #[test]
    fn hook_delivers_broadcasts_with_direct_mail() {
        let dir = tempfile::tempdir().unwrap();
        let room = mailroom(dir.path(), "m3");
        room.send(
            &room
                .compose(
                    &Address::parse("all").unwrap(),
                    "peer@amo",
                    "to everyone".into(),
                    None,
                )
                .unwrap(),
        )
        .unwrap();
        let outcome = room
            .claude_hook(
                r#"{"session_id":"s9","hook_event_name":"PostToolUse"}"#,
                false,
            )
            .unwrap();
        assert!(outcome.stdout.unwrap().contains("to everyone"));
        let again = room
            .claude_hook(
                r#"{"session_id":"s9","hook_event_name":"PostToolUse"}"#,
                false,
            )
            .unwrap();
        assert_eq!(again, HookOutcome::default());
    }

    #[test]
    fn fyi_mode_round_trips() {
        let mode = MailMode::parse("fyi").unwrap();
        assert_eq!(mode, MailMode::Fyi);
        assert_eq!(mode.as_str(), "fyi");
        let mut envelope = Envelope {
            id: "id".into(),
            from: "a".into(),
            to: "b".into(),
            sent_at: chrono::Utc::now().to_rfc3339(),
            reply_to: None,
            deliver_at: None,
            mode: MailMode::Fyi,
            via_boss: false,
            provider: None,
            delivered_late_secs: None,
            body: "hi".into(),
        };
        let text = serde_json::to_string(&envelope).unwrap();
        assert!(text.contains("fyi"), "{text}");
        envelope.mode = MailMode::parse("fyi").unwrap();
        assert_eq!(serde_json::from_str::<Envelope>(&text).unwrap(), envelope);
    }

    #[test]
    fn broadcast_gate_refuses_default_queued_but_allows_fyi_and_wake_modes() {
        let all = Address::parse("all@m3").unwrap();
        assert!(all.is_broadcast());
        let one = Address::parse("zed-bb@m3").unwrap();
        assert!(!one.is_broadcast());

        assert!(ensure_broadcast_mode(&all, MailMode::Queued).is_err());
        assert!(ensure_broadcast_mode(&all, MailMode::Fyi).is_ok());
        assert!(ensure_broadcast_mode(&all, MailMode::Urgent).is_ok());
        assert!(ensure_broadcast_mode(&all, MailMode::Steering).is_ok());
        // Non-broadcast targets keep the default.
        assert!(ensure_broadcast_mode(&one, MailMode::Queued).is_ok());
    }

    #[test]
    fn take_broadcasts_since_skips_older_blasts_but_marks_them_seen() {
        let dir = tempfile::tempdir().unwrap();
        let room = mailroom(dir.path(), "m3");
        let to = Address::parse("all@m3").unwrap();
        let mut old = room
            .compose(&to, "watch@amo", "old blast".into(), None)
            .unwrap();
        old.sent_at = (chrono::Utc::now() - chrono::Duration::minutes(5)).to_rfc3339();
        room.send(&old).unwrap();
        let fresh = room
            .compose(&to, "watch@amo", "fresh blast".into(), None)
            .unwrap();
        room.send(&fresh).unwrap();

        let cutoff = chrono::Utc::now() - chrono::Duration::minutes(1);
        let taken = room.take_broadcasts_since("zed-bb", cutoff);
        assert_eq!(
            taken
                .iter()
                .map(|envelope| envelope.body.as_str())
                .collect::<Vec<_>>(),
            vec!["fresh blast"],
            "only the blast at or after the cutoff is delivered"
        );
        // The cursor advanced past both, so the skipped one is gone for good.
        assert!(room.take_broadcasts("zed-bb").is_empty());
        assert!(
            room.peek_broadcasts("zed-cc").len() == 2,
            "other readers unaffected"
        );
    }

    #[test]
    fn stop_hook_leaves_fyi_only_mail_parked() {
        let dir = tempfile::tempdir().unwrap();
        let room = mailroom(dir.path(), "m3");
        let to = Address::parse("all@m3").unwrap();
        let mut advisory = room
            .compose(&to, "watch@amo", "advisory only".into(), None)
            .unwrap();
        advisory.mode = MailMode::Fyi;
        room.send(&advisory).unwrap();

        // A Stop hook must not block (force a turn) for an advisory.
        let outcome = room
            .claude_hook(r#"{"session_id":"s1","hook_event_name":"Stop"}"#, false)
            .unwrap();
        assert_eq!(outcome, HookOutcome::default());
        // It stays parked: the next working boundary delivers it as context.
        let outcome = room
            .claude_hook(
                r#"{"session_id":"s1","hook_event_name":"PostToolUse"}"#,
                false,
            )
            .unwrap();
        let stdout = outcome.stdout.expect("fyi rides the working boundary");
        assert!(stdout.contains("advisory only"), "{stdout}");
        assert!(stdout.contains("no reply expected"), "{stdout}");
    }

    #[test]
    fn stop_hook_still_blocks_on_wake_capable_mail() {
        let dir = tempfile::tempdir().unwrap();
        let room = mailroom(dir.path(), "m3");
        room.send(
            &room
                .compose(
                    &Address::parse("s1@m3").unwrap(),
                    "peer@amo",
                    "need you now".into(),
                    None,
                )
                .unwrap(),
        )
        .unwrap();
        let outcome = room
            .claude_hook(r#"{"session_id":"s1","hook_event_name":"Stop"}"#, false)
            .unwrap();
        assert!(outcome.stderr.is_none());
        let stdout = outcome
            .stdout
            .expect("wake-capable mail still blocks at Stop");
        assert!(stdout.contains("decision"), "{stdout}");
    }

    #[test]
    fn unknown_mode_falls_back_to_queued_instead_of_dropping() {
        let older_sender = serde_json::json!({
            "id": "i", "from": "a@m3", "to": "b@m3",
            "sent_at": "2026-01-01T00:00:00Z", "body": "hi",
            "mode": "a-mode-this-binary-never-learned"
        });
        let envelope: Envelope = serde_json::from_value(older_sender).unwrap();
        assert_eq!(envelope.mode, MailMode::Queued);
    }

    #[test]
    fn render_of_fyi_batch_says_no_reply_expected() {
        let envelope = Envelope {
            id: "i".into(),
            from: "watch@amo".into(),
            to: "all@m3".into(),
            sent_at: chrono::Utc::now().to_rfc3339(),
            reply_to: None,
            deliver_at: None,
            mode: MailMode::Fyi,
            via_boss: false,
            provider: None,
            delivered_late_secs: None,
            body: "advisory".into(),
        };
        let text = render(&[envelope], Some("zed-bb"));
        assert!(text.contains("no reply expected"), "{text}");
        assert!(!text.contains("Reply with"), "{text}");
    }

    #[test]
    fn resumed_session_still_reads_mail_sent_to_its_old_name() {
        let dir = tempfile::tempdir().unwrap();
        let room = mailroom(dir.path(), "m3");
        assert_eq!(
            room.session_aliases("89d491c7", Some("zed-bb")),
            vec!["zed-bb"]
        );
        // A job notifies the old name while the session is away.
        room.send(
            &room
                .compose(
                    &Address::parse("zed-bb").unwrap(),
                    "jobs",
                    "job DONE".into(),
                    None,
                )
                .unwrap(),
        )
        .unwrap();
        // Resumed with a new name, same id: the hook reads both inboxes.
        assert_eq!(
            room.session_aliases("89d491c7", Some("zed-77")),
            vec!["zed-bb", "zed-77"]
        );
        let outcome = room
            .claude_hook(
                r#"{"session_id":"89d491c7","hook_event_name":"PostToolUse"}"#,
                false,
            )
            .unwrap();
        assert!(outcome.stdout.unwrap().contains("job DONE"));
    }

    #[test]
    fn deliver_rejects_hostile_ids() {
        let dir = tempfile::tempdir().unwrap();
        let room = mailroom(dir.path(), "m3");
        let mut envelope = room
            .compose(&Address::parse("x").unwrap(), "y", "hi".into(), None)
            .unwrap();
        envelope.id = "../../escape".into();
        assert!(room.deliver(&envelope).is_err());
    }

    #[test]
    fn hook_injects_any_mail_as_context_or_stop_block() {
        let dir = tempfile::tempdir().unwrap();
        let room = mailroom(dir.path(), "m3");
        let empty = room
            .claude_hook(
                r#"{"session_id":"nope","hook_event_name":"PostToolUse"}"#,
                false,
            )
            .unwrap();
        assert_eq!(empty, HookOutcome::default());

        let envelope = room
            .compose(
                &Address::parse("*").unwrap(),
                "peer@amo",
                "ping".into(),
                None,
            )
            .unwrap();
        room.send(&envelope).unwrap();
        let outcome = room
            .claude_hook(
                r#"{"session_id":"nope","hook_event_name":"PostToolUse"}"#,
                false,
            )
            .unwrap();
        let json: serde_json::Value = serde_json::from_str(&outcome.stdout.unwrap()).unwrap();
        let context = json["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert!(context.contains("from=\"peer@amo\"") && context.contains("ping"));
        assert_eq!(json["hookSpecificOutput"]["hookEventName"], "PostToolUse");

        room.send(
            &room
                .compose(
                    &Address::parse("*").unwrap(),
                    "peer@amo",
                    "late".into(),
                    None,
                )
                .unwrap(),
        )
        .unwrap();
        let stop = room
            .claude_hook(r#"{"session_id":"nope","hook_event_name":"Stop"}"#, false)
            .unwrap();
        let json: serde_json::Value = serde_json::from_str(&stop.stdout.unwrap()).unwrap();
        assert_eq!(json["decision"], "block");
    }

    #[test]
    fn waiter_wakes_with_exit_two() {
        let dir = tempfile::tempdir().unwrap();
        let room = mailroom(dir.path(), "m3");
        room.send(
            &room
                .compose(
                    &Address::parse("@m3").unwrap(),
                    "peer@4090",
                    "wake".into(),
                    None,
                )
                .unwrap(),
        )
        .unwrap();
        let outcome = room
            .claude_hook(r#"{"session_id":"s1","hook_event_name":"Stop"}"#, true)
            .unwrap();
        assert_eq!(outcome.exit_code, 2);
        assert!(outcome.stderr.unwrap().contains("wake"));
        assert!(!dir.path().join("waiters/s1.lock").exists());
    }

    #[test]
    fn wait_hook_records_the_session_and_the_no_wait_flag_skips_only_the_waiter() {
        let dir = tempfile::tempdir().unwrap();
        let room = mailroom(&dir.path().join("mail"), "m3");
        let claude_home = dir.path().join("claude");
        fs::create_dir_all(claude_home.join("sessions")).unwrap();
        let pid = std::process::id();
        fs::write(
            claude_home.join("sessions").join(format!("{pid}.json")),
            format!(
                r#"{{"pid":{pid},"sessionId":"sid-hook","name":"zed-hook","entrypoint":"cli"}}"#
            ),
        )
        .unwrap();
        let context = HookContext {
            claude_home: Some(claude_home),
            skip_wait: true,
        };
        let start = r#"{"session_id":"sid-hook","hook_event_name":"SessionStart","cwd":"/work/repo","source":"resume"}"#;
        assert_eq!(
            room.claude_hook_in(start, true, &context).unwrap(),
            HookOutcome::default(),
            "the flag returns before the waiter blocks"
        );
        assert!(!room.home().join("waiters").exists(), "no waiter armed");
        let store = session_record::SessionStore::for_mailroom(&room);
        let record = store.load("sid-hook").unwrap();
        assert_eq!(record.names, vec!["zed-hook".to_string()]);
        assert_eq!(record.cwd, "/work/repo");
        assert_eq!(record.entrypoint.as_deref(), Some("cli"));
        assert_eq!(record.pid, Some(pid));
        assert!(record.last_start_at.is_some() && record.last_stop_at.is_none());

        // The injecting (non-wait) hooks still claim mail under the flag.
        room.send(
            &room
                .compose(
                    &Address::parse("zed-hook@m3").unwrap(),
                    "zed-hook@m3",
                    "scheduled wake".into(),
                    None,
                )
                .unwrap(),
        )
        .unwrap();
        let injected = room
            .claude_hook_in(
                r#"{"session_id":"sid-hook","hook_event_name":"UserPromptSubmit"}"#,
                false,
                &context,
            )
            .unwrap();
        assert!(injected.stdout.unwrap().contains("scheduled wake"));
        let stop = r#"{"session_id":"sid-hook","hook_event_name":"Stop","cwd":"/work/repo"}"#;
        room.claude_hook_in(stop, true, &context).unwrap();
        assert!(store.load("sid-hook").unwrap().last_stop_at.is_some());
    }

    #[test]
    fn auto_titled_claude_session_keeps_its_first_mail_name() {
        let dir = tempfile::tempdir().unwrap();
        let room = mailroom(&dir.path().join("mail"), "m3");
        let claude_home = dir.path().join("claude");
        fs::create_dir_all(claude_home.join("sessions")).unwrap();
        let pid = std::process::id();
        let session_file = claude_home.join("sessions").join(format!("{pid}.json"));
        let write_name = |name: &str| {
            fs::write(
                &session_file,
                format!(r#"{{"pid":{pid},"sessionId":"sid-title","name":"{name}"}}"#),
            )
            .unwrap();
        };
        let context = HookContext {
            claude_home: Some(claude_home),
            skip_wait: true,
        };
        let prompt = r#"{"session_id":"sid-title","hook_event_name":"UserPromptSubmit"}"#;
        write_name("zed-83");
        room.claude_hook_in(prompt, false, &context).unwrap();
        // Claude Code's auto-title is not a valid inbox name.
        write_name("4090 zed build wake closeout");
        assert_eq!(
            room.read_claude_session(&session_file).unwrap().name,
            "zed-83"
        );
        room.send(
            &room
                .compose(
                    &Address::parse("zed-83@m3").unwrap(),
                    "zed-83@m3",
                    "after the rename".into(),
                    None,
                )
                .unwrap(),
        )
        .unwrap();
        let injected = room.claude_hook_in(prompt, false, &context).unwrap();
        let stdout = injected.stdout.unwrap();
        assert!(stdout.contains("after the rename"));
        assert!(stdout.contains("your address is zed-83@"));

        // A registered name's mail reaches the session that holds it.
        room.register(&registered::Registration {
            name: "zed".into(),
            session_id: "sid-title".into(),
            owner: "zed-83".into(),
            pid,
        })
        .unwrap();
        room.send(
            &room
                .compose(
                    &Address::parse("zed@m3").unwrap(),
                    "peer@m3",
                    "to the stable name".into(),
                    None,
                )
                .unwrap(),
        )
        .unwrap();
        let injected = room.claude_hook_in(prompt, false, &context).unwrap();
        assert!(injected.stdout.unwrap().contains("to the stable name"));

        // A session titled before any valid name was recorded has none.
        fs::write(
            &session_file,
            format!(r#"{{"pid":{pid},"sessionId":"sid-fresh","name":"A title"}}"#),
        )
        .unwrap();
        assert!(room.read_claude_session(&session_file).is_err());
    }

    /// Issue 150: the waiter's exit 2 may land nowhere (CLI respawned,
    /// rewake dropped). Its claim must survive until the transcript shows
    /// the mail, and a dead CLI's claim must return to `new/`.
    #[test]
    // A synchronous `true` child gives a pid known to be dead.
    #[allow(clippy::disallowed_methods)]
    fn a_rewake_that_never_lands_is_redelivered_not_lost() {
        let dir = tempfile::tempdir().unwrap();
        let room = mailroom(&dir.path().join("mail"), "m3");
        let claude_home = dir.path().join("claude");
        fs::create_dir_all(claude_home.join("sessions")).unwrap();
        let pid = std::process::id();
        fs::write(
            claude_home.join("sessions").join(format!("{pid}.json")),
            format!(r#"{{"pid":{pid},"sessionId":"sid-wake","name":"zed-wk"}}"#),
        )
        .unwrap();
        let waiting = HookContext {
            claude_home: Some(claude_home.clone()),
            skip_wait: false,
        };
        let injecting = HookContext {
            claude_home: Some(claude_home),
            skip_wait: true,
        };
        let inbox = room.home().join("inbox").join("zed-wk");
        let send_self = |body: &str| {
            let envelope = room
                .compose(
                    &Address::parse("zed-wk@m3").unwrap(),
                    "zed-wk@m3",
                    body.into(),
                    None,
                )
                .unwrap();
            room.send(&envelope).unwrap();
            envelope.id
        };
        let age = |path: &Path| {
            fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(SystemTime::now() - DELIVERY_CONFIRM_GRACE * 2)
                .unwrap();
        };
        let transcript = dir.path().join("transcript.jsonl");
        // The thread's own `send` output names the id, which is no delivery.
        let lost = send_self("self-wake one");
        fs::write(
            &transcript,
            format!("{{\"text\":\"sent {lost} to zed-wk@m3\"}}\n"),
        )
        .unwrap();
        let stop = format!(
            r#"{{"session_id":"sid-wake","hook_event_name":"Stop","transcript_path":"{}"}}"#,
            transcript.display()
        );
        let prompt = format!(
            r#"{{"session_id":"sid-wake","hook_event_name":"UserPromptSubmit","transcript_path":"{}"}}"#,
            transcript.display()
        );

        let woke = room.claude_hook_in(&stop, true, &waiting).unwrap();
        assert_eq!(woke.exit_code, 2);
        let spooled = inbox
            .join(DELIVERING_DIR)
            .join(format!("{pid}_{lost}.json"));
        assert!(
            spooled.exists(),
            "the waiter claims into delivering/, not cur/"
        );
        assert!(!inbox.join("cur").join(format!("{lost}.json")).exists());

        // Within the grace the row waits for the rewake's turn.
        assert_eq!(
            room.claude_hook_in(&prompt, false, &injecting).unwrap(),
            HookOutcome::default()
        );
        assert!(spooled.exists());

        // Past the grace with no delivery in the transcript: back to new/,
        // and this very hook re-claims it through the delivery path (issue
        // 1284 routing: the injecting hook has the session + transcript) and
        // delivers it again — the row re-spools awaiting the next hook's
        // transcript proof instead of moving to cur/ unverified.
        age(&spooled);
        let replayed = room.claude_hook_in(&prompt, false, &injecting).unwrap();
        assert!(replayed.stdout.unwrap().contains("self-wake one"));
        assert!(
            spooled.exists(),
            "the redelivered row re-spools for its proof"
        );
        assert!(!inbox.join("cur").join(format!("{lost}.json")).exists());

        // The next hook with the transcript showing the id settles it.
        fs::write(
            &transcript,
            format!("{{\"text\":\"<agent_mail from=\\\"zed-wk@m3\\\" id=\\\"{lost}\\\">\"}}\n"),
        )
        .unwrap();
        assert_eq!(
            room.claude_hook_in(&prompt, false, &injecting).unwrap(),
            HookOutcome::default(),
            "a confirmed delivery is never replayed"
        );
        assert!(!spooled.exists());
        assert!(inbox.join("cur").join(format!("{lost}.json")).exists());

        // A rewake the transcript shows (JSON-escaped) settles to cur/ once.
        let landed = send_self("self-wake two");
        let woke = room.claude_hook_in(&stop, true, &waiting).unwrap();
        assert!(woke.stderr.unwrap().contains(&format!("id=\"{landed}\"")));
        let spooled = inbox
            .join(DELIVERING_DIR)
            .join(format!("{pid}_{landed}.json"));
        age(&spooled);
        fs::write(
            &transcript,
            format!("{{\"text\":\"<agent_mail from=\\\"zed-wk@m3\\\" id=\\\"{landed}\\\">\"}}\n"),
        )
        .unwrap();
        assert_eq!(
            room.claude_hook_in(&prompt, false, &injecting).unwrap(),
            HookOutcome::default(),
            "a confirmed delivery is never replayed"
        );
        assert!(inbox.join("cur").join(format!("{landed}.json")).exists());

        // A claim held for a CLI that has exited returns to new/ rig-wide,
        // and a redelivered copy of a spooled id is dropped.
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let dead_pid = child.id();
        child.wait().unwrap();
        let orphan = send_self("self-wake three");
        let orphan_path = inbox.join("new").join(format!("{orphan}.json"));
        let orphan_spooled = inbox
            .join(DELIVERING_DIR)
            .join(format!("{dead_pid}_{orphan}.json"));
        fs::rename(&orphan_path, &orphan_spooled).unwrap();
        let resent: Envelope = read_envelope(&orphan_spooled).unwrap();
        room.send(&resent).unwrap();
        assert!(!orphan_path.exists(), "a spooled id counts as held");
        assert_eq!(room.recover_orphaned_deliveries(), 1);
        assert!(orphan_path.exists());
        assert!(!orphan_spooled.exists());
    }

    /// Issue 152, the Claude path: a delivered wake stayed `deliver_at`-bearing
    /// in `cur/` and was delivered again a day later. Only a wake the
    /// transcript shows is acked, and listing an armed wake is not showing it.
    #[test]
    fn a_wake_the_transcript_shows_is_acked_and_a_listed_one_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let room = mailroom(dir.path(), "m3");
        let mut wake = room
            .compose(
                &Address::parse("sid-ack@m3").unwrap(),
                "me",
                "self-wake".into(),
                None,
            )
            .unwrap();
        wake.deliver_at = Some("2026-12-21T16:30:00Z".into());
        room.send(&wake).unwrap();
        let context = HookContext {
            claude_home: None,
            skip_wait: true,
        };
        let transcript = dir.path().join("transcript.jsonl");
        let hook = format!(
            r#"{{"session_id":"sid-ack","hook_event_name":"PostToolUse","transcript_path":"{}"}}"#,
            transcript.display()
        );
        let record = |text: &str| {
            fs::write(&transcript, serde_json::json!({ "text": text }).to_string()).unwrap();
        };
        let row = room
            .inbox("sid-ack")
            .join("cur")
            .join(format!("{}.json", wake.id));
        let acked = || read_envelope(&row).unwrap().deliver_at.is_none();

        record(&render_listing(std::slice::from_ref(&wake), None));
        let shown = room.claude_hook_in(&hook, false, &context).unwrap();
        assert!(shown.stdout.unwrap().contains("self-wake"));
        room.claude_hook_in(&hook, false, &context).unwrap();
        assert!(!acked(), "a listing is not a delivery");

        record(&render(std::slice::from_ref(&wake), None));
        room.claude_hook_in(&hook, false, &context).unwrap();
        assert!(acked(), "the transcript shows the delivered wake");
    }

    /// Issue 1284: the non-wait hook routes its claim through the per-claim
    /// delivery path when the session and transcript are known — the row
    /// spools instead of the plain claim's unverifiable `cur/` move, the
    /// next hook settles it on the transcript signal, and a transcript-
    /// proven settle of a wake acks it at the proof site (deliver_at
    /// cleared, the deliver-once atom).
    #[test]
    fn non_wait_hook_routes_claims_through_the_delivery_path_and_settles_on_the_transcript() {
        let dir = tempfile::tempdir().unwrap();
        let room = mailroom(dir.path(), "m3");
        let claude_home = dir.path().join("claude");
        fs::create_dir_all(claude_home.join("sessions")).unwrap();
        let pid = std::process::id();
        fs::write(
            claude_home.join("sessions").join(format!("{pid}.json")),
            format!(
                r#"{{"pid":{pid},"sessionId":"sid-route","name":"zed-route","entrypoint":"cli"}}"#
            ),
        )
        .unwrap();
        let context = HookContext {
            claude_home: Some(claude_home),
            skip_wait: true,
        };
        let transcript = dir.path().join("transcript.jsonl");
        let hook = format!(
            r#"{{"session_id":"sid-route","hook_event_name":"PostToolUse","transcript_path":"{}"}}"#,
            transcript.display()
        );
        let mut wake = room
            .compose(
                &Address::parse("zed-route@m3").unwrap(),
                "peer@amo",
                "routed wake".into(),
                None,
            )
            .unwrap();
        wake.deliver_at = Some("2026-12-21T16:30:00Z".into());
        room.send(&wake).unwrap();
        let inbox = room.inbox("zed-route");

        // The routed claim spools; it does not move to cur/ unverified.
        let injected = room.claude_hook_in(&hook, false, &context).unwrap();
        assert!(injected.stdout.unwrap().contains("routed wake"));
        let spooled = inbox
            .join(DELIVERING_DIR)
            .join(format!("{pid}_{}.json", wake.id));
        assert!(spooled.exists(), "the routed claim waits in delivering/");
        assert!(!inbox.join("cur").join(format!("{}.json", wake.id)).exists());

        // The next hook with the transcript showing the id settles it to
        // cur/ AND acks the wake at the proof site.
        fs::write(
            &transcript,
            format!(
                "{{\"text\":\"<agent_mail from=\\\"peer@amo\\\" id=\\\"{}\\\" sent_at=\\\"x\\\">\"}}\n",
                wake.id
            ),
        )
        .unwrap();
        assert_eq!(
            room.claude_hook_in(&hook, false, &context).unwrap(),
            HookOutcome::default(),
            "a confirmed delivery is never replayed"
        );
        let settled = read_envelope(&inbox.join("cur").join(format!("{}.json", wake.id))).unwrap();
        assert!(
            settled.deliver_at.is_none(),
            "a transcript-proven settle acks the wake (deliver-once)"
        );
        assert!(
            settled.delivered_late_secs.is_some(),
            "the ack-time staleness stamp rides the settle-site ack"
        );
    }

    /// Issue 1284: a routed claim whose transcript never shows the id
    /// redelivers at the next past-grace hook (per-claim redelivery instead
    /// of the 24 h heartbeat), and a hook without a session record keeps the
    /// plain claim's incumbent `cur/` move.
    #[test]
    fn a_routed_claim_the_transcript_never_shows_redelivers_and_no_session_keeps_the_plain_claim() {
        let dir = tempfile::tempdir().unwrap();
        let room = mailroom(dir.path(), "m3");
        let claude_home = dir.path().join("claude");
        fs::create_dir_all(claude_home.join("sessions")).unwrap();
        let pid = std::process::id();
        fs::write(
            claude_home.join("sessions").join(format!("{pid}.json")),
            format!(
                r#"{{"pid":{pid},"sessionId":"sid-bounce","name":"zed-bounce","entrypoint":"cli"}}"#
            ),
        )
        .unwrap();
        let routed = HookContext {
            claude_home: Some(claude_home),
            skip_wait: true,
        };
        let plain = HookContext {
            claude_home: None,
            skip_wait: true,
        };
        let transcript = dir.path().join("transcript.jsonl");
        let hook = format!(
            r#"{{"session_id":"sid-bounce","hook_event_name":"PostToolUse","transcript_path":"{}"}}"#,
            transcript.display()
        );
        let mail = room
            .compose(
                &Address::parse("zed-bounce@m3").unwrap(),
                "peer@amo",
                "bounce probe".into(),
                None,
            )
            .unwrap();
        room.send(&mail).unwrap();
        let inbox = room.inbox("zed-bounce");
        let spooled = |id: &str| inbox.join(DELIVERING_DIR).join(format!("{pid}_{id}.json"));

        // First hook: spooled, rendered.
        let injected = room.claude_hook_in(&hook, false, &routed).unwrap();
        assert!(injected.stdout.unwrap().contains("bounce probe"));
        assert!(spooled(&mail.id).exists());

        // Past the grace with the transcript still silent: back to new/, and
        // this very hook re-claims it through the delivery path and renders
        // it again — bounded redelivery, never a silent strand.
        fs::File::options()
            .write(true)
            .open(spooled(&mail.id))
            .unwrap()
            .set_modified(SystemTime::now() - DELIVERY_CONFIRM_GRACE * 2)
            .unwrap();
        let replayed = room.claude_hook_in(&hook, false, &routed).unwrap();
        assert!(replayed.stdout.unwrap().contains("bounce probe"));
        assert!(spooled(&mail.id).exists(), "re-spooled awaiting proof");
        assert!(!inbox.join("cur").join(format!("{}.json", mail.id)).exists());

        // The transcript shows it: settled once, never replayed again.
        fs::write(
            &transcript,
            format!("{{\"text\":\"<agent_mail id=\\\"{}\\\">\"}}\n", mail.id),
        )
        .unwrap();
        assert_eq!(
            room.claude_hook_in(&hook, false, &routed).unwrap(),
            HookOutcome::default()
        );
        assert!(inbox.join("cur").join(format!("{}.json", mail.id)).exists());
        assert_eq!(
            room.claude_hook_in(&hook, false, &routed).unwrap(),
            HookOutcome::default(),
            "no third delivery"
        );

        // Without a session record there is no pid to spool under: the plain
        // claim moves straight to cur/ (the incumbent shape).
        let other = room
            .compose(
                &Address::parse("zed-bounce@m3").unwrap(),
                "peer@amo",
                "plain probe".into(),
                None,
            )
            .unwrap();
        room.send(&other).unwrap();
        let injected = room.claude_hook_in(&hook, false, &plain).unwrap();
        assert!(injected.stdout.unwrap().contains("plain probe"));
        assert!(
            inbox
                .join("cur")
                .join(format!("{}.json", other.id))
                .exists(),
            "the plain claim keeps its cur/ move"
        );
    }

    /// Issue 1284: `scheduled` is the delivery-ack view — armed rows render
    /// as mail, and claimed-but-unconfirmed / dead-lettered wakes are named
    /// state rows instead of vanishing. Ordinary claimed mail is not a wake
    /// and stays out of the view.
    #[test]
    fn scheduled_states_name_the_claimed_and_dead_wakes() {
        let dir = tempfile::tempdir().unwrap();
        let room = mailroom(dir.path(), "m3");
        let inbox = dir.path().join("inbox").join("sleeper");
        // Scheduled rows land in later/; grab each row by id from wherever
        // the spool put it.
        let row_of = |id: &str| {
            let mut hit = None;
            for sub in ["new", "later"] {
                for entry in fs::read_dir(inbox.join(sub)).unwrap().flatten() {
                    if entry.file_name().to_string_lossy().contains(id) {
                        hit = Some(entry.path());
                    }
                }
            }
            hit.expect("the row exists in the spool")
        };
        let move_to = |sub: &str, id: &str| {
            let from = row_of(id);
            fs::create_dir_all(inbox.join(sub)).unwrap();
            let file_name = from.file_name().unwrap().to_owned();
            fs::rename(&from, inbox.join(sub).join(file_name)).unwrap();
        };
        let send_wake = |body: &str| {
            let mut envelope = room
                .compose(&Address::parse("sleeper").unwrap(), "me", body.into(), None)
                .unwrap();
            envelope.deliver_at = Some("2030-01-01T00:00:00Z".into());
            room.send(&envelope).unwrap();
            envelope
        };
        let armed = send_wake("future wake");
        let mut claimed = send_wake("claimed wake");
        claimed.deliver_at = Some("2026-12-21T16:30:00Z".into());
        // Simulate the plain-claim black hole: a scheduled row sitting in
        // cur/ (witness 01a29885), plus one a waiter still holds, plus one
        // dead-lettered, beside an ordinary claimed message.
        move_to("cur", &claimed.id);
        let held = send_wake("held wake");
        move_to("delivering", &held.id);
        let dead = send_wake("dead wake");
        move_to("dead", &dead.id);
        let ordinary = room
            .compose(
                &Address::parse("sleeper").unwrap(),
                "me",
                "not a wake".into(),
                None,
            )
            .unwrap();
        room.send(&ordinary).unwrap();
        move_to("cur", &ordinary.id);

        let states = room.scheduled_states(&["sleeper".to_string()]);
        assert_eq!(states.armed, vec![armed]);
        let claimed_ids: Vec<&str> = states.claimed.iter().map(|row| row.id.as_str()).collect();
        assert_eq!(claimed_ids, vec![claimed.id.as_str(), held.id.as_str()]);
        assert_eq!(states.dead, vec![dead]);
    }

    /// Issue 1284: a scheduled wake claimed into `cur/` and abandoned past
    /// the stale threshold re-queues loudly instead of sitting forever (the
    /// witness wake `01a29885` sat claimed for days past its due). Fresh
    /// claims and ordinary claimed mail stay put.
    #[test]
    fn a_stale_claimed_wake_requeues_loudly() {
        let dir = tempfile::tempdir().unwrap();
        let room = mailroom(dir.path(), "m3");
        let send_wake = |body: &str| {
            let mut envelope = room
                .compose(&Address::parse("sleeper").unwrap(), "me", body.into(), None)
                .unwrap();
            envelope.deliver_at = Some("2026-12-21T16:30:00Z".into());
            room.send(&envelope).unwrap();
            envelope.id
        };
        let inbox = dir.path().join("inbox").join("sleeper");
        let row_of = |id: &str| {
            let mut hit = None;
            for sub in ["new", "later", "cur"] {
                for entry in fs::read_dir(inbox.join(sub)).unwrap().flatten() {
                    if entry.file_name().to_string_lossy().contains(id) {
                        hit = Some(entry.path());
                    }
                }
            }
            hit.expect("the row exists in the spool")
        };
        let move_to_cur = |id: &str| {
            let from = row_of(id);
            fs::create_dir_all(inbox.join("cur")).unwrap();
            let file_name = from.file_name().unwrap().to_owned();
            fs::rename(&from, inbox.join("cur").join(file_name)).unwrap();
        };
        let stale = send_wake("stale claimed wake");
        move_to_cur(&stale);
        let fresh = send_wake("fresh claimed wake");
        move_to_cur(&fresh);
        let ordinary = room
            .compose(
                &Address::parse("sleeper").unwrap(),
                "me",
                "not a wake".into(),
                None,
            )
            .unwrap();
        room.send(&ordinary).unwrap();
        fs::rename(
            inbox.join("new").join(format!("{}.json", ordinary.id)),
            inbox.join("cur").join(format!("{}.json", ordinary.id)),
        )
        .unwrap();
        let backdate = |path: &Path, age: Duration| {
            fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(SystemTime::now() - age)
                .unwrap();
        };
        let stale_cur = row_of(&stale);
        let stale_cur = inbox.join("cur").join(stale_cur.file_name().unwrap());
        let ordinary_cur = inbox.join("cur").join(format!("{}.json", ordinary.id));
        backdate(&stale_cur, CLAIMED_WAKE_STALE * 2);
        backdate(&ordinary_cur, CLAIMED_WAKE_STALE * 2);

        assert_eq!(room.recover_orphaned_deliveries(), 1);
        let requeued = row_of(&stale);
        assert!(
            requeued.parent() == Some(inbox.join("new").as_path()),
            "the stale claimed wake is back in new/, visible to every scan"
        );
        assert!(
            row_of(&fresh).parent() == Some(inbox.join("cur").as_path()),
            "a fresh claim is not touched"
        );
        assert!(
            ordinary_cur.exists(),
            "ordinary claimed mail is never requeued"
        );
    }

    /// Issue 1284: the ack-time staleness classification — an ack of a wake
    /// served after its due time stamps how late it was; an on-time (or
    /// early) ack stamps nothing.
    #[test]
    fn an_ack_stamps_lateness_and_an_on_time_ack_stamps_none() {
        let dir = tempfile::tempdir().unwrap();
        let room = mailroom(dir.path(), "m3");
        let inbox = dir.path().join("inbox").join("sleeper");
        let send_wake = |due: chrono::DateTime<chrono::Utc>| {
            let mut envelope = room
                .compose(
                    &Address::parse("sleeper").unwrap(),
                    "me",
                    "wake".into(),
                    None,
                )
                .unwrap();
            envelope.deliver_at = Some(due.to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
            room.send(&envelope).unwrap();
            envelope.id
        };
        let claim = |id: &str| {
            // A due wake lands in `new/` (delivered on send); an armed one
            // in `later/`. The test claims whichever spool holds the row.
            fs::create_dir_all(inbox.join("cur")).unwrap();
            // `later/` rows carry the due-millis prefix (`<millis>_<id>.json`).
            let plain = format!("{id}.json");
            let prefixed = format!("_{plain}");
            let mut from = None;
            for sub in ["new", "later"] {
                for entry in fs::read_dir(inbox.join(sub)).unwrap().flatten() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if name == plain || name.ends_with(&prefixed) {
                        from = Some(inbox.join(sub).join(name));
                        break;
                    }
                }
                if from.is_some() {
                    break;
                }
            }
            fs::rename(
                from.expect("the wake row exists in new/ or later/"),
                inbox.join("cur").join(plain),
            )
            .unwrap();
        };
        let read_row = |id: &str| {
            let bytes = fs::read(inbox.join("cur").join(format!("{id}.json"))).unwrap();
            serde_json::from_slice::<Envelope>(&bytes).unwrap()
        };

        let now = chrono::Utc::now();
        let late_id = send_wake(now - chrono::Duration::hours(3));
        claim(&late_id);
        assert_eq!(
            room.mark_wake_delivered("sleeper", std::slice::from_ref(&late_id)),
            1
        );
        let late = read_row(&late_id);
        assert!(late.deliver_at.is_none(), "the ack cleared the armed stamp");
        let late_secs = late
            .delivered_late_secs
            .expect("a late ack carries the staleness classification");
        assert!(
            (10_800..=11_400).contains(&late_secs),
            "3h late recorded as seconds, got {late_secs}"
        );

        let early_id = send_wake(now + chrono::Duration::hours(1));
        claim(&early_id);
        assert_eq!(
            room.mark_wake_delivered("sleeper", std::slice::from_ref(&early_id)),
            1
        );
        let early = read_row(&early_id);
        assert!(
            early.delivered_late_secs.is_none(),
            "an on-time ack stamps no lateness"
        );
    }

    /// Issue 1284: the delivery-ack view surfaces fresh late acks as a
    /// `delivered-late` state row; ordinary delivered mail and stale late
    /// rows (past the bounded window) stay out of the view.
    #[test]
    fn the_view_surfaces_fresh_late_acks_and_bounds_them() {
        let dir = tempfile::tempdir().unwrap();
        let room = mailroom(dir.path(), "m3");
        let inbox = dir.path().join("inbox").join("sleeper");
        let send_wake = |body: &str, due: chrono::DateTime<chrono::Utc>| {
            let mut envelope = room
                .compose(&Address::parse("sleeper").unwrap(), "me", body.into(), None)
                .unwrap();
            envelope.deliver_at = Some(due.to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
            room.send(&envelope).unwrap();
            envelope.id
        };
        let claim = |id: &str| {
            fs::create_dir_all(inbox.join("cur")).unwrap();
            // `later/` rows carry the due-millis prefix (`<millis>_<id>.json`).
            let plain = format!("{id}.json");
            let prefixed = format!("_{plain}");
            let mut from = None;
            for sub in ["new", "later"] {
                for entry in fs::read_dir(inbox.join(sub)).unwrap().flatten() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if name == plain || name.ends_with(&prefixed) {
                        from = Some(inbox.join(sub).join(name));
                        break;
                    }
                }
                if from.is_some() {
                    break;
                }
            }
            fs::rename(
                from.expect("the wake row exists in new/ or later/"),
                inbox.join("cur").join(plain),
            )
            .unwrap();
        };

        let now = chrono::Utc::now();
        let late_id = send_wake("late wake", now - chrono::Duration::hours(3));
        claim(&late_id);
        room.mark_wake_delivered("sleeper", std::slice::from_ref(&late_id));

        let on_time_id = send_wake("on-time wake", now + chrono::Duration::hours(1));
        claim(&on_time_id);
        room.mark_wake_delivered("sleeper", &[on_time_id]);

        let states = room.scheduled_states(&["sleeper".to_string()]);
        let late_ids: Vec<&str> = states
            .delivered_late
            .iter()
            .map(|row| row.id.as_str())
            .collect();
        assert_eq!(late_ids, vec![late_id.as_str()]);
        assert!(
            states.claimed.iter().all(|row| row.id != late_id),
            "an acked row leaves the claimed-unconfirmed bucket"
        );

        // The bound: a late ack older than the stale window leaves the view
        // (the delivered pile keeps the row; the view stays bounded).
        let late_path = inbox.join("cur").join(format!("{late_id}.json"));
        fs::File::options()
            .write(true)
            .open(&late_path)
            .unwrap()
            .set_modified(SystemTime::now() - CLAIMED_WAKE_STALE * 2)
            .unwrap();
        let states = room.scheduled_states(&["sleeper".to_string()]);
        assert!(
            states.delivered_late.is_empty(),
            "a stale late ack leaves the bounded view"
        );
    }

    #[test]
    fn a_wake_read_with_recv_is_not_delivered_again() {
        let dir = tempfile::tempdir().unwrap();
        let room = mailroom(dir.path(), "m3");
        let names = ["reader".to_string()];
        let send_wake = |body: &str| {
            let mut envelope = room
                .compose(&Address::parse("reader").unwrap(), "me", body.into(), None)
                .unwrap();
            envelope.deliver_at = Some("2026-12-21T16:30:00Z".into());
            room.send(&envelope).unwrap();
            envelope.id
        };
        let read = send_wake("printed by recv");
        let mail = room.claim(&names).unwrap();
        assert_eq!(room.ack_read_wakes(&names, &mail), 1);
        let unprinted = send_wake("claimed but never printed");
        room.claim(&names).unwrap();

        let cur = dir.path().join("inbox/reader/cur");
        for id in [&read, &unprinted] {
            fs::File::options()
                .write(true)
                .open(cur.join(format!("{id}.json")))
                .unwrap()
                .set_modified(SystemTime::now() - CLAIMED_WAKE_STALE * 2)
                .unwrap();
        }
        room.recover_orphaned_deliveries();
        let redelivered = room.claim(&names).unwrap();
        assert_eq!(
            redelivered
                .iter()
                .map(|envelope| envelope.id.as_str())
                .collect::<Vec<_>>(),
            [unprinted.as_str()]
        );
    }

    /// Issue 152: a claimed wake the bridge stamped as delivered is never
    /// re-queued — the ack (clearing `deliver_at`) is what separates a
    /// handled wake from the plain-claim black hole. The stamped row keeps
    /// its id and stays in `cur/`.
    #[test]
    fn a_delivered_wake_is_never_requeued() {
        let dir = tempfile::tempdir().unwrap();
        let room = mailroom(dir.path(), "m3");
        let send_wake = |body: &str| {
            let mut envelope = room
                .compose(&Address::parse("sleeper").unwrap(), "me", body.into(), None)
                .unwrap();
            envelope.deliver_at = Some("2026-12-21T16:30:00Z".into());
            room.send(&envelope).unwrap();
            envelope.id
        };
        let inbox = dir.path().join("inbox").join("sleeper");
        let row_of = |id: &str| {
            let mut hit = None;
            for sub in ["new", "later", "cur"] {
                for entry in fs::read_dir(inbox.join(sub)).unwrap().flatten() {
                    if entry.file_name().to_string_lossy().contains(id) {
                        hit = Some(entry.path());
                    }
                }
            }
            hit.expect("the row exists in the spool")
        };
        let handled = send_wake("handled wake");
        let abandoned = send_wake("abandoned wake");
        for id in [&handled, &abandoned] {
            let from = row_of(id);
            fs::create_dir_all(inbox.join("cur")).unwrap();
            let file_name = from.file_name().unwrap().to_owned();
            fs::rename(&from, inbox.join("cur").join(file_name)).unwrap();
        }
        let backdate = |path: &Path, age: Duration| {
            fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(SystemTime::now() - age)
                .unwrap();
        };
        for id in [&handled, &abandoned] {
            backdate(
                &inbox.join("cur").join(format!("{id}.json")),
                CLAIMED_WAKE_STALE * 2,
            );
        }
        // The bridge posts both rows into a live thread's mailbox: stamp the
        // ack on the handled one only.
        assert_eq!(
            room.mark_wake_delivered("sleeper", std::slice::from_ref(&handled)),
            1,
            "the stamp writes once"
        );
        assert_eq!(
            room.mark_wake_delivered("sleeper", std::slice::from_ref(&handled)),
            0,
            "the stamp is idempotent"
        );
        let stamped = serde_json::from_slice::<Envelope>(
            &fs::read(inbox.join("cur").join(format!("{handled}.json"))).unwrap(),
        )
        .unwrap();
        assert!(
            stamped.deliver_at.is_none(),
            "the ack cleared the wake's due time"
        );
        assert_eq!(
            room.recover_orphaned_deliveries(),
            1,
            "only the unstamped wake requeues"
        );
        assert!(
            row_of(&handled).parent() == Some(inbox.join("cur").as_path()),
            "the handled wake stays in cur/, off every recovery scan"
        );
        assert!(
            row_of(&abandoned).parent() == Some(inbox.join("new").as_path()),
            "the abandoned wake still recovers loudly"
        );
    }

    /// Issue 150: an old 2-hex alias that another live session now holds
    /// as its current name belongs to that session.
    #[test]
    fn an_alias_another_live_session_holds_is_not_claimed() {
        let dir = tempfile::tempdir().unwrap();
        let room = mailroom(&dir.path().join("mail"), "m3");
        let claude_home = dir.path().join("claude");
        let sessions = claude_home.join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        let pid = std::process::id();
        room.session_aliases("sid-mine", Some("repo-7a"));
        room.session_aliases("sid-mine", Some("repo-0c"));
        fs::write(
            sessions.join("mine.json"),
            format!(r#"{{"pid":{pid},"sessionId":"sid-mine","name":"repo-0c"}}"#),
        )
        .unwrap();
        let context = HookContext {
            claude_home: Some(claude_home),
            skip_wait: true,
        };
        let prompt = r#"{"session_id":"sid-mine","hook_event_name":"UserPromptSubmit"}"#;
        let send_to = |name: &str, body: &str| {
            room.send(
                &room
                    .compose(
                        &Address::parse(&format!("{name}@m3")).unwrap(),
                        "peer@m3",
                        body.into(),
                        None,
                    )
                    .unwrap(),
            )
            .unwrap();
        };
        send_to("repo-7a", "to the old alias");
        let injected = room.claude_hook_in(prompt, false, &context).unwrap();
        assert!(injected.stdout.unwrap().contains("to the old alias"));

        fs::write(
            sessions.join("other.json"),
            format!(r#"{{"pid":{pid},"sessionId":"sid-other","name":"repo-7a"}}"#),
        )
        .unwrap();
        send_to("repo-7a", "for the other session");
        assert_eq!(
            room.claude_hook_in(prompt, false, &context).unwrap(),
            HookOutcome::default()
        );
        assert!(room.has_mail(&["repo-7a".to_string()]));
    }

    /// Issue 159: once a session is titled, Claude Code hands its generated
    /// name to a new session while the first one still reads its mail.
    #[test]
    fn a_name_a_titled_live_session_still_holds_is_not_shared() {
        let dir = tempfile::tempdir().unwrap();
        let room = mailroom(&dir.path().join("mail"), "m3");
        let claude_home = dir.path().join("claude");
        let sessions = claude_home.join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        let session_file = |file: &str, pid: u32, session_id: &str, name: &str| {
            let path = sessions.join(file);
            fs::write(
                &path,
                serde_json::json!({"pid": pid, "sessionId": session_id, "name": name}).to_string(),
            )
            .unwrap();
            path
        };
        let hook = |session_id: &str| {
            let context = HookContext {
                claude_home: Some(claude_home.clone()),
                skip_wait: true,
            };
            let input = serde_json::json!({
                "session_id": session_id, "hook_event_name": "UserPromptSubmit",
            });
            room.claude_hook_in(&input.to_string(), false, &context)
                .unwrap()
        };
        let name_of = |path: &Path| room.read_claude_session(path).unwrap().name;
        let pid = std::process::id();

        let first = session_file("first.json", pid, "aaaa-1", "repo-e2");
        hook("aaaa-1");
        session_file("first.json", pid, "aaaa-1", "Seal side coordination");
        assert_eq!(name_of(&first), "repo-e2");

        let second = session_file("second.json", pid, "bbbb-2", "repo-e2");
        hook("bbbb-2");
        assert_eq!(name_of(&second), "repo-e2-bbbb");
        let envelope = room
            .compose(
                &Address::parse("repo-e2@m3").unwrap(),
                "peer@m3",
                "for the first".into(),
                None,
            )
            .unwrap();
        room.send(&envelope).unwrap();
        assert_eq!(hook("bbbb-2"), HookOutcome::default());
        assert!(hook("aaaa-1").stdout.unwrap().contains("for the first"));

        // The name it settled on outlives both its own title and the holder.
        session_file("first.json", u32::MAX, "aaaa-1", "Seal side coordination");
        assert_eq!(name_of(&second), "repo-e2-bbbb");
        session_file("second.json", pid, "bbbb-2", "Batch mining");
        assert_eq!(name_of(&second), "repo-e2-bbbb");

        // A dead holder does not keep a name from anyone.
        let third = session_file("third.json", pid, "cccc-3", "repo-e2");
        assert_eq!(name_of(&third), "repo-e2");
    }

    #[test]
    fn mail_mode_parses_and_defaults_to_queued() {
        assert_eq!(MailMode::parse("urgent").unwrap(), MailMode::Urgent);
        assert_eq!(MailMode::parse(" Steering ").unwrap(), MailMode::Steering);
        assert_eq!(MailMode::parse("queued").unwrap(), MailMode::Queued);
        assert!(MailMode::parse("nudge").is_err());
        // A payload from an older sender (no mode field) reads as queued.
        let legacy = serde_json::json!({
            "id": "i", "from": "a@m3", "to": "b@m3",
            "sent_at": "2026-01-01T00:00:00Z", "body": "hi"
        });
        let envelope: Envelope = serde_json::from_value(legacy).unwrap();
        assert_eq!(envelope.mode, MailMode::Queued);
        // Queued is not serialized; urgent is.
        let mut envelope = envelope;
        envelope.mode = MailMode::Queued;
        assert!(
            !serde_json::to_string(&envelope)
                .unwrap()
                .contains("\"mode\"")
        );
        envelope.mode = MailMode::Urgent;
        assert!(
            serde_json::to_string(&envelope)
                .unwrap()
                .contains("\"mode\":\"urgent\"")
        );
    }

    fn live_entry(room: &Mailroom, name: &str, status: &str, kind: &str) {
        room.write_live_entry(name, status, kind, census::Provider::Glm);
    }

    #[test]
    fn any_address_resolves_by_rank_and_falls_back_to_shared_inbox() {
        let dir = tempfile::tempdir().unwrap();
        let room = mailroom(dir.path(), "m3");
        let any = Address::parse("*@m3").unwrap();

        // No registry: mail parks in the shared `_any` inbox, and the
        // receipt says so instead of promising a wake (issue 146).
        let envelope = room.compose(&any, "peer@m3", "first".into(), None).unwrap();
        let parked = room.deliver(&envelope).unwrap().unwrap();
        assert_eq!(parked.inbox, ANY_NAME);
        assert_eq!(parked.reason.as_deref(), Some(NO_WAKEABLE_CANDIDATE));
        assert_eq!(parked.wake_path(), None);
        assert!(dir.path().join("inbox/_any/new").exists());

        // Stale entries are ignored (a dead Zed must not resolve): an entry
        // whose written timestamp is past LIVE_FRESH is not a candidate.
        std::fs::create_dir_all(dir.path().join("live")).unwrap();
        std::fs::write(
            dir.path().join("live/zed-stale.json"),
            serde_json::to_vec(&LiveAgent {
                name: "zed-stale".into(),
                status: "idle".into(),
                kind: "thread".into(),
                updated_at: (chrono::Utc::now() - chrono::Duration::seconds(60)).to_rfc3339(),
                provider: census::Provider::Glm,
            })
            .unwrap(),
        )
        .unwrap();

        // Rank: idle thread > idle subagent > busy thread > busy subagent,
        // newest first within a class.
        live_entry(&room, "zed-busy-sub", "generating", "subagent");
        live_entry(&room, "zed-busy", "generating", "thread");
        live_entry(&room, "zed-idle-sub", "idle", "subagent");
        live_entry(&room, "zed-idle", "idle", "thread");

        let envelope = room
            .compose(&any, "peer@m3", "second".into(), None)
            .unwrap();
        let resolved = room.deliver(&envelope).unwrap().unwrap();
        assert_eq!(resolved.inbox, "zed-idle");
        assert_eq!(resolved.provider, Some(census::Provider::Glm));
        assert_eq!(resolved.reason, None);
        assert_eq!(resolved.wake_path(), Some("zed-native mail bridge"));
        let claimed = room.claim(&["zed-idle".to_string()]).unwrap();
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].body, "second");

        // A directly-addressed send never reports resolution.
        let direct = room
            .compose(
                &Address::parse("zed-busy@m3").unwrap(),
                "peer@m3",
                "hey".into(),
                None,
            )
            .unwrap();
        assert_eq!(room.deliver(&direct).unwrap(), None);
    }

    #[test]
    fn any_delivery_prefers_codex_then_claude_while_75_left_then_glm() {
        // Issue 143: boss re-fires used to land on GLM threads only. Issue
        // 144: the default gate is 75 % left (0.25 used).
        let dir = tempfile::tempdir().unwrap();
        let room = mailroom(dir.path(), "m3");
        let any = Address::parse("*@m3").unwrap();
        let publish = |codex: Option<f32>, claude: Option<f32>| {
            provider_route::write_usage(
                dir.path(),
                &provider_route::ProviderUsage {
                    codex,
                    claude,
                    route_threshold_used: None,
                    at: chrono::Utc::now().timestamp(),
                },
            )
            .unwrap();
        };
        let resolve = |body: &str| {
            let envelope = room.compose(&any, "boss@m3", body.into(), None).unwrap();
            room.deliver(&envelope)
                .unwrap()
                .map(|resolution| resolution.inbox)
        };
        live_entry(&room, "zed-glm", "idle", "thread");
        room.write_live_entry("claude-a", "idle", "thread", census::Provider::Claude);
        room.write_live_entry("codex-b", "generating", "thread", census::Provider::Codex);

        // No usage reading: neither subscription is known to have room.
        assert_eq!(resolve("1").as_deref(), Some("zed-glm"));

        publish(Some(0.20), Some(0.10));
        // A busy Codex thread still beats an idle GLM one: it takes the mail
        // at its turn end.
        assert_eq!(resolve("2").as_deref(), Some("codex-b"));

        publish(Some(0.60), Some(0.10));
        assert_eq!(resolve("3").as_deref(), Some("claude-a"));

        publish(Some(0.90), Some(0.75));
        assert_eq!(resolve("4").as_deref(), Some("zed-glm"));
    }

    #[test]
    fn via_boss_sends_unclaimable_any_mail_to_the_boss_inbox() {
        let dir = tempfile::tempdir().unwrap();
        let room = mailroom(dir.path(), "m3");
        let any = Address::parse("*@m3").unwrap();
        let mut envelope = room
            .compose(&any, "peer@m3", "route me".into(), None)
            .unwrap();
        envelope.via_boss = true;
        let resolution = room.deliver(&envelope).unwrap().unwrap();
        assert_eq!(resolution.inbox, BOSS_INBOX);
        assert_eq!(resolution.reason.as_deref(), Some(NO_WAKEABLE_CANDIDATE));
        assert_eq!(room.claim(&[BOSS_INBOX.to_string()]).unwrap().len(), 1);

        // A live candidate still takes it: the flag only reroutes the park.
        live_entry(&room, "zed-live", "idle", "thread");
        let mut envelope = room
            .compose(&any, "peer@m3", "take me".into(), None)
            .unwrap();
        envelope.via_boss = true;
        assert_eq!(room.deliver(&envelope).unwrap().unwrap().inbox, "zed-live");

        // The flag stays off the wire unless set, so old receivers decode it.
        envelope.via_boss = false;
        assert!(
            !serde_json::to_string(&envelope)
                .unwrap()
                .contains("via_boss")
        );
    }

    #[test]
    fn provider_qualified_any_takes_only_that_provider() {
        let dir = tempfile::tempdir().unwrap();
        let room = mailroom(dir.path(), "m3");
        let any = Address::parse("*@m3").unwrap();
        live_entry(&room, "zed-glm", "idle", "thread");
        room.write_live_entry("claude-a", "idle", "thread", census::Provider::Claude);
        let send = |provider| {
            let mut envelope = room.compose(&any, "peer@m3", "work".into(), None).unwrap();
            envelope.provider = provider;
            room.deliver(&envelope).unwrap().unwrap()
        };
        let claude = send(Some(census::Provider::Claude));
        assert_eq!(claude.inbox, "claude-a");
        assert_eq!(claude.wake_path(), Some("claude waiter hook"));
        let codex = send(Some(census::Provider::Codex));
        assert_eq!(codex.inbox, ANY_NAME);
        assert_eq!(codex.reason.as_deref(), Some(NO_WAKEABLE_CANDIDATE));
    }

    #[test]
    fn mail_to_a_registered_name_reports_a_dead_holder_and_reaches_a_live_one() {
        let dir = tempfile::tempdir().unwrap();
        let room = mailroom(dir.path(), "m3");
        let to = Address::parse("zed@m3").unwrap();
        let mut holder = registered::Registration {
            name: "zed".into(),
            session_id: "sid-a".into(),
            owner: "zed-83".into(),
            pid: std::process::id(),
        };
        room.register(&holder).unwrap();
        let envelope = room.compose(&to, "peer@m3", "one".into(), None).unwrap();
        assert_eq!(room.deliver(&envelope).unwrap(), None);

        holder.pid = u32::MAX;
        room.register(&holder).unwrap();
        let envelope = room.compose(&to, "peer@m3", "two".into(), None).unwrap();
        let resolution = room.deliver(&envelope).unwrap().unwrap();
        assert_eq!(resolution.inbox, "zed");
        assert_eq!(
            resolution.reason.as_deref(),
            Some(registered::REGISTERED_OWNER_NOT_LIVE)
        );
        assert_eq!(room.claim(&["zed".to_string()]).unwrap().len(), 2);
    }

    #[test]
    fn resolution_receipt_round_trips_and_reads_old_receivers() {
        let resolution = Resolution {
            inbox: "claude-a".into(),
            provider: Some(census::Provider::Claude),
            reason: None,
            forward_hops: 0,
        };
        let mut lines = resolution.wire_lines();
        lines.push("delivered 01".into());
        assert_eq!(resolution_from_lines(&lines), Some(resolution));

        let parked = Resolution {
            inbox: ANY_NAME.into(),
            provider: None,
            reason: Some(NO_WAKEABLE_CANDIDATE.into()),
            forward_hops: 0,
        };
        assert_eq!(resolution_from_lines(&parked.wire_lines()), Some(parked));

        let forwarded = Resolution::forwarded("zed-x".into(), 3);
        assert_eq!(
            resolution_from_lines(&forwarded.wire_lines()),
            Some(forwarded)
        );

        // A receiver that predates issue 146 prints only `resolved-to`.
        assert_eq!(
            resolution_from_lines(&["resolved-to zed-x".into()]),
            Some(Resolution::forwarded("zed-x".into(), 0))
        );
        assert_eq!(resolution_from_lines(&["delivered 01".into()]), None);
    }

    #[test]
    fn any_delivery_dedups_across_inboxes_on_retry() {
        let dir = tempfile::tempdir().unwrap();
        let room = mailroom(dir.path(), "m3");
        let any = Address::parse("*@m3").unwrap();
        live_entry(&room, "zed-one", "idle", "thread");

        let mut envelope = room
            .compose(&any, "peer@m3", "once only".into(), None)
            .unwrap();
        assert_eq!(
            room.deliver(&envelope)
                .unwrap()
                .map(|resolution| resolution.inbox)
                .as_deref(),
            Some("zed-one")
        );

        // The outbox retry re-sends the same id after the recipient's status
        // changed: it must not land in a second inbox.
        room.write_live_entry("zed-two", "idle", "thread", census::Provider::Glm);
        envelope.mode = MailMode::Steering;
        room.deliver(&envelope).unwrap();
        assert!(room.claim(&["zed-two".to_string()]).unwrap().is_empty());
        // Exactly one copy, still in the first recipient's inbox.
        let held = room.claim(&["zed-one".to_string()]).unwrap();
        assert_eq!(held.len(), 1);
        assert_eq!(held[0].body, "once only");
    }
}
