//! Per-rig job queue (plan 047 P1/P2). No daemon: `rig run` enqueues, every
//! probe (each `rig status`, each watchdog tick) and every finishing job runs
//! [`Mailroom::schedule_jobs`], which reaps dead jobs and starts what fits;
//! each job runs under a detached `agent-mail rig exec` that labels poisoning
//! and mails its submitter when it starts and ends.
//!
//! Lanes: `shared` jobs run side by side when the rig's free resources cover
//! what they declared; an `exclusive` job waits for an empty, quiet rig and
//! then holds it alone. Once an exclusive job is first in line nothing starts
//! behind it, so benchmarks cannot be starved by a stream of builds.

use crate::executor_driver::{self, ExecutorViaDriver};
use crate::mirror;
use crate::rig::{self, Contention};
use crate::verify::{
    RunEnvironment, VerifyLedgerRow, VerifyOutcome, VerifySpec, read_result_file,
    verify_against_baseline,
};
use crate::windows_task;
use crate::{Address, MailMode, Mailroom, validate_name};
use anyhow::{Context as _, Result, anyhow, bail};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

mod foreign;
mod shell;
mod worktree;

pub use shell::dead_relative_cd_refusal;
pub use shell::shell_operator_refusal;
use shell::{
    delete_windows_task, effective_cwd, end_windows_task, job_path, kill_tree, shell_command,
    shell_probe,
};
use worktree::mirror_column;

const POISON_PROBE_EVERY: Duration = Duration::from_secs(15);
/// sprint!326 T5: how long a notified agent has to answer a POISON mail
/// (`rig keep <rig> <id>` or `rig cancel <rig> <id>`) before the runner
/// auto-cancels the suspect run. Boss adjudication 2026-12-04.
const POISON_DECIDE_WINDOW_SECS: u64 = 600;
/// sprint!326 T6: how long a lone housekeeping-daemon contender may persist
/// before it stops being a blip and poisons. Shorter than that, it is the
/// macOS policy daemon or a Spotlight indexer spiking on the job's own file
/// storms (cargo-clean) — recorded, never poison (the amo-idle-i932
/// advisory).
const POISON_BLIP_GRACE_SECS: u64 = 60;
/// The lone-blip tolerance class (sprint!326 T6 + sprint!346 T5): macOS
/// housekeeping daemons that spike on a job's own file churn — `syspolicyd`
/// (policy checks over fresh binaries) and the Spotlight metadata indexers
/// `mds_stores`/`mds` (the cargo-clean churn class; attempt-36's ×1-sample
/// mds_stores poison was environmental, clean ten minutes later). Exact
/// process names, one row each; two rows of one name are real contention.
const POISON_BLIP_NAMES: &[&str] = &["syspolicyd", "mds_stores", "mds"];

fn is_blip_daemon(name: &str) -> bool {
    POISON_BLIP_NAMES.contains(&name)
}
/// Ends the orchestrator's key verdict output over SSH.
pub const KEY_VERDICT_END: &str = "key-verdict-end";
/// Ends `rig log-local` / `rig cancel-local` output over SSH.
pub const END_MARKER: &str = "agent-mail-end";

/// Issue 139: the seat half of a queued-job reclass (`rig set`/`set-local`
/// `--cores/--mem/--shared|--exclusive/--load-invariant/--gpu-serial`).
/// Every field is optional and absent by default, and the cross-rig wire
/// emits a flag ONLY for a field that is set — so an estimate-only `rig set`
/// stays byte-identical to what a pre-139 target binary parses, and a seat
/// reclass against a pre-139 target is refused loud (unknown flag), never
/// silently dropped.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SeatReclass {
    pub cores: Option<f64>,
    pub mem_gb: Option<f64>,
    pub lane: Option<Lane>,
    pub load_invariant: Option<bool>,
    pub isolated: Option<bool>,
    pub gpu_serial: Option<bool>,
}

impl SeatReclass {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// The `set-local` flags this reclass forwards over the wire.
    pub fn flags(&self) -> Vec<String> {
        let mut flags = Vec::new();
        if let Some(cores) = self.cores {
            flags.extend(["--cores".to_string(), cores.to_string()]);
        }
        if let Some(mem_gb) = self.mem_gb {
            flags.extend(["--mem".to_string(), mem_gb.to_string()]);
        }
        match self.lane {
            Some(Lane::Shared) => flags.push("--shared".into()),
            Some(Lane::Exclusive) => flags.push("--exclusive".into()),
            None => {}
        }
        if self.load_invariant == Some(true) {
            flags.push("--load-invariant".into());
        }
        if self.isolated == Some(true) {
            flags.push("--isolated".into());
        }
        if self.gpu_serial == Some(true) {
            flags.push("--gpu-serial".into());
        }
        flags
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum JobAction {
    Log(usize),
    /// sprint!548 T2 — the caller's `--as` inbox override. A console lane
    /// has no bound identity (`whoami` errors, so the actor would read the
    /// bare `unknown`); `rig cancel <rig> <id> --as NAME` names the caller
    /// explicitly instead. `None` keeps the whoami-then-unknown ladder.
    Cancel {
        as_name: Option<String>,
    },
    /// sprint!326 T5: answer a POISON mail's decide window with "keep" —
    /// the runner never auto-cancels the run. Poison stays in the ledger.
    Keep,
    /// Re-tier and/or re-seat a queued job in place: a new estimate, urgent
    /// flag, and the issue-139 seat asks. Id, key, command, notify all stay,
    /// so the submitter's bookkeeping survives the reordering.
    Set {
        est_secs: Option<u64>,
        urgent: Option<bool>,
        seats: SeatReclass,
    },
    /// Re-home a QUEUED job to another rig (issue 085). Id, key, notify,
    /// estimate, title and urgent flag all stay; `moved_from` records the
    /// old rig. Exclusive jobs refuse without `force` (a moved benchmark
    /// measures a different box); running jobs always refuse.
    Move {
        target: Box<str>,
        force: bool,
    },
}
const WAIT_POLL: Duration = Duration::from_secs(1);
const KICK_EVERY: Duration = Duration::from_secs(20);
/// sprint!326 T7(b): the kicker rewrites `kicker.pid` every pass
/// (~[`KICK_EVERY`]), so the file's mtime is a heartbeat. A pid file older
/// than this names a kicker that is dead, hung, or a PID Windows has since
/// reused for an unrelated process — `process_alive` alone reads the reused
/// PID as live and the queue stalls with nothing re-kicking it.
const KICKER_STALE: Duration = Duration::from_secs(5 * 60);
/// sprint!326 T7(c): the longest declared estimate a Shared job may carry to
/// backfill past an Exclusive head that waits on OUTSIDE contention. One
/// wave at most (see [`AdmitPolicy::contention_blocked`]), so the head's
/// delay is bounded by this.
pub const BACKFILL_MAX_EST_SECS: u64 = 30 * 60;
/// How long a `.starting` claim may sit unconsumed before the recovery
/// sweep treats it as stranded. The real executor reads and removes the
/// marker immediately on start; the window only has to cover process-spawn
/// latency, generously. It is also the stale-claim threshold for
/// `cancel_job`: past it a claim is abandoned, whatever `ps` says.
const STARTING_GRACE: Duration = Duration::from_secs(120);

/// True when some live process's command line claims to be this job's
/// executor (`rig exec {id}` anywhere in the args — the detached
/// `agent-mail rig exec` and a `zed rig exec` runner both match). Only
/// consulted inside the fresh-claim race window: the substring match also
/// fires for unrelated processes merely carrying those strings in their
/// argv, so a held claim past `STARTING_GRACE` is treated as abandoned
/// instead (see `recover_stranded_starting`).
fn holder_alive(lines: &[String], id: &str) -> bool {
    let needle = format!("rig exec {id}");
    lines.iter().any(|line| line.contains(&needle))
}
/// Memory a shared job must leave free for everything else on the rig.
const MEM_HEADROOM_GB: f64 = 2.0;

/// A runaway allocation fills a 96 GB rig in well under a minute, so this
/// polls far faster than the poison probe.
const MEMORY_PROBE_EVERY: Duration = Duration::from_secs(2);

/// Resident memory past which a job's own process tree is killed. `--mem` only
/// gates admission; a job that grew to 79% of bmo starved watchdogd and
/// kernel-panicked the rig twice on 2026-12-27, killing its neighbours too.
/// Free memory cannot be the trigger: macOS still counted 18 GB as inactive.
/// Declaring more raises the limit, never past what the OS needs to live.
fn memory_kill_limit_gb(declared_gb: f64, total_gb: f64) -> f64 {
    declared_gb.max(total_gb * 0.75).min(total_gb * 0.9)
}
/// Pause after an exclusive job before the next one starts, so a benchmark
/// does not measure the previous one's heat.
const EXCLUSIVE_COOLDOWN: Duration = Duration::from_secs(60);
const DONE_RETENTION: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const LOG_TAIL_CHARS: usize = 1500;
const SCHEDULE_LOCK_STALE: Duration = Duration::from_secs(60);
/// A duplicate key whose job has not reported back in this long is free again.
const KEY_STALE: chrono::Duration = chrono::Duration::days(2);
/// Marker under `jobs/`, written the first time a tenant job is enqueued on
/// this rig (issue 088). Its presence is what lets `job_summary` skip the
/// week-deep `done/` scan on every rig no tenant ever touched.
const TENANTS_SEEN: &str = "tenants.seen";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Lane {
    Shared,
    Exclusive,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Needs {
    #[serde(default)]
    pub cores: f64,
    #[serde(default)]
    pub mem_gb: f64,
    #[serde(default)]
    pub gpu_mem_gb: f64,
    /// Rig capabilities the job requires (`cuda`, `metal`, `zed`, ...).
    /// Job-side-only declarations (`vm`, issue 039) are stripped by
    /// [`Needs::rig_caps`] — every dev box can spawn a VM, so `vm` is an
    /// environment the job will itself occupy, never a rig capability.
    #[serde(default)]
    pub caps: Vec<String>,
}

/// Caps that describe the job's own environment, not a rig requirement.
pub const JOB_SIDE_CAPS: [&str; 1] = ["vm"];

impl Needs {
    /// The caps that gate rig selection: everything except the job-side
    /// declarations. Both cap gates (pick_rig and the named-rig check) go
    /// through this so `--needs vm` behaves the same on every path.
    pub fn rig_caps(&self) -> Vec<&str> {
        self.caps
            .iter()
            .filter(|cap| !JOB_SIDE_CAPS.contains(&cap.as_str()))
            .map(|cap| cap.as_str())
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JobSpec {
    pub id: String,
    pub lane: Lane,
    pub title: String,
    pub argv: Vec<String>,
    /// The submitter's own payload tokens (`rig run --payload TOKEN`,
    /// repeatable, i240 T2): joined into the affinity marker set so the
    /// job's own battery fan-out — whose children may carry a token the
    /// argv does not spell — is excluded from the poison probe instead of
    /// poisoning its own run (the POISONED ×447 own-battery class).
    #[serde(default)]
    pub payload_declared: Vec<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub needs: Needs,
    /// Duplicate-run key, refereed by the orchestrator rig.
    #[serde(default)]
    pub key: Option<String>,
    /// Who gets the lifecycle mail (`name@rig`).
    #[serde(default)]
    pub notify: Option<String>,
    /// How the recipient delivers mid-turn lifecycle mail (issue 046).
    #[serde(default)]
    pub notify_mode: MailMode,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    /// `repo@sha`: run in a fresh worktree of `~/git/<repo>` at `sha`, placed
    /// BESIDE the source repo (`<repo parent>/<repo>-job-<id8>`) so `../<sibling>`
    /// relative path deps resolve to the real sibling checkouts (issue 087),
    /// with its own target dir, so the job never builds a sibling agent's dirty
    /// tree. The job's cwd is the worktree ROOT — the repo tree itself: do not
    /// `cd <repo>` in the script; pass `--cwd DIR` (joined INSIDE the worktree)
    /// to reach a subdirectory. `CARGO_TARGET_DIR` is pre-set to
    /// `<worktree>.target` (an in-script export overrides it). Single-repo
    /// scope: only the named repo is worktree-added, so `cd <repo>` never
    /// resolves and sibling trees are the live checkouts (issue 093).
    ///
    /// With [`Self::mirror`] (issue 095) the layout CHANGES: see that field.
    #[serde(default)]
    pub worktree: Option<String>,
    /// `lib@sha2,render@sha3` (issue 095): pin every sibling the primary's
    /// path deps reach, instead of building against their live checkouts.
    /// Needs `worktree`. The primary AND each sibling are worktree-added under
    /// ONE per-job root as `<root>/<repo>` (`<repo parent>/.agent-mail-mirror-<id>`),
    /// so `../lib` resolves to the mirrored `lib`, never to a live tree. The
    /// job's cwd is the ROOT: `cd <repo>` works from it, and `--cwd DIR` joins
    /// under the root. `CARGO_TARGET_DIR` is the primary's `<worktree>.target`;
    /// every worktree has its own, listed in `AGENT_MAIL_MIRROR_TARGETS`
    /// (`repo=<dir>` pairs, primary first) beside `AGENT_MAIL_MIRROR_ROOT`.
    /// A path dep that leaves the root, or names an undeclared sibling, fails
    /// the job at start. Skipped on the wire when unset, so a plain spec is
    /// byte-identical to one written before mirrors existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mirror: Option<String>,
    /// Set on verifier-lane runs (issue 055): a re-measurement of another
    /// rig's claimed gain, forced exclusive, refused on the producing rig.
    #[serde(default)]
    pub verify: Option<VerifySpec>,
    /// JSON file (relative to the job's cwd) the command must write with its
    /// measured numbers; without it a verify run ends `no-result` — a gain
    /// whose cell is missing is not a result.
    #[serde(default)]
    pub result_path: Option<String>,
    /// The proposer's wall-clock estimate (`rig run --est 30m`), in seconds.
    /// It places the job in a queue tier and orders it inside the tier,
    /// shortest first, so a stream of probes never delays behind a days-long
    /// run that happened to be submitted earlier.
    #[serde(default)]
    pub est_secs: Option<u64>,
    /// Issue 144: the estimate a job carried BEFORE the boss's low-priority
    /// re-tier rewrote it (`--est 4h` demoted to the 24h days-tier target
    /// keeps `base_est_secs = Some(14400)`). The rewrite is information-
    /// destroying otherwise: an honest long estimate reads as a days/1d
    /// placeholder — the exact "est loss" signature issue 144 measured on
    /// three live cells. `None` on jobs never demoted. Restore: `rig set
    /// <rig> <id> --est <base>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_est_secs: Option<u64>,
    /// Jumps every tier; urgent jobs run FIFO among themselves, estimate
    /// ignored. Only `rig run --urgent` sets it, and that refuses any title
    /// without the human-approved `[urgent]` prefix.
    #[serde(default)]
    pub urgent: bool,
    /// The watchdog may re-home this QUEUED job to an idle rig that fits
    /// (issue 085). Default per [`jobs::default_movable`]: movable for `auto`
    /// submits and Shared jobs with no rig-specific path; `--pin` wins.
    /// Absent on specs written before 085 — decodes `false` (pinned), the
    /// safe side: nothing auto-moves a job whose submitter never opted in.
    #[serde(default)]
    pub movable: bool,
    /// Set by [`Mailroom::move_job_local`] when the job was re-homed: the rig
    /// it was queued on before (issue 085). The start mail carries it, so the
    /// notify address sees the re-home without reading the queue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub moved_from: Option<String>,
    /// Who the job runs for (issue 088, `rig run --tenant`): `None` is the
    /// owner's first-party traffic — no quota, no fairness rank, no join
    /// restriction. Skipped on the wire when unset, so a first-party spec is
    /// byte-identical to one written before tenancy existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant: Option<String>,
    /// Load-invariant declaration (issue 139): the products are provably
    /// unaffected by co-tenant contention (deterministic rows + digests).
    /// Meaningful ONLY on [`Lane::Exclusive`]: the booking KEEPS the
    /// exclusive seat (lane serialization + the foreign-poison auto-cancel
    /// defense) and DROPS the quiet requirement — managed Shared jobs admit
    /// beside it (lending) and it may start into the exclusive reserve
    /// beside them. A plain Exclusive ignores it; a Shared booking records
    /// it as an annotation with no admission effect. Absent on specs
    /// written before 139 — decodes `false`, the plain-Exclusive reading.
    /// DEPRECATED since the isolation flip: kept decoding old records;
    /// lending is now the default (`isolated != Some(true)`), so this flag
    /// no longer changes admission on its own.
    #[serde(default)]
    pub load_invariant: bool,
    /// Owner decree 2026-12-17 — the isolation contract, replacing the old
    /// plain-vs-LI default split. `Some(true)` (`--isolated`): the verbatim
    /// timing contract — full-box drain while it runs or waits, empty+quiet
    /// start, never thread-capped. `Some(false)`: the lending seat (the old
    /// LI behavior — lane serialization + foreign-poison defense, shared
    /// jobs admit beside it, thread-capped). `None` is a PRE-FLIP record and
    /// is grandfathered by position: a RUNNING `None` decodes isolated (a
    /// cell that started under the old contract keeps its silence regardless
    /// of binary-swap timing), a QUEUED `None` decodes lending (the flip the
    /// owner decreed, applied to already-queued jobs). New submits always
    /// write an explicit value; `None` therefore also marks an old binary's
    /// rewrite, which drops the field (serde keeps only known keys) — the
    /// same grandfathering then applies on both sides.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isolated: Option<bool>,
    /// GPU-serial class (issue 139): serialized among gpu-serial jobs (one
    /// at a time) while managed Shared CPU work admits beside it. Requires
    /// an explicit `needs.gpu_mem_gb > 0` at submit — a GPU job that omits
    /// the ask must not pile onto the GPU. GPU TIMING cells still book
    /// plain Exclusive. Never a [`Lane`] variant: [`Lane`] is a two-variant
    /// lowercase serde enum with no catch-all, so a new variant would be
    /// unreadable by any un-swapped binary — this field decodes absent.
    #[serde(default)]
    pub gpu_serial: bool,
    /// Thread-cap opt-out (issue 139): the executor injects thread-count
    /// env vars from `needs.cores` on Shared and load-invariant Exclusive
    /// bookings; `--no-cap` declines the injection. A cell that prices its
    /// own thread topology (or needs its own float reduction order) sets
    /// its own vars — which win over the injection regardless.
    #[serde(default)]
    pub no_cap: bool,
    /// Extra environment for the job process (issue 096 A(ii): the headless
    /// relaunch sets the hook no-wait flag portably — no `env` binary on
    /// Windows). Skipped on the wire when empty, so older specs are
    /// byte-identical.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub env: std::collections::BTreeMap<String, String>,
    pub submitted_at: String,
}

impl JobSpec {
    /// The `--key` the referee files this job under. Without a mirror it is
    /// the key verbatim; with one, the mirror set is folded in (issue 095's
    /// condition 6) so two jobs that differ only in a sibling sha never share
    /// a dedup run. Every referee touchpoint — claim, release, cancel, re-home
    /// — derives the key from here; going around it orphans the record.
    pub fn referee_key(&self) -> Option<String> {
        let key = self.key.as_deref()?;
        // No mirror: the key verbatim — byte-identical to a pre-095 job, so
        // records already claimed by older builds still match.
        let Some(mirror) = self.mirror.as_deref() else {
            return Some(key.to_string());
        };
        match crate::mirror::referee_suffix(mirror) {
            Ok(suffix) => {
                // The referee's file name keeps 120 chars; reserve room for
                // the suffix so it is the KEY that gives way, never the digest
                // that tells two mirror sets apart.
                let key: String = key.chars().take(REFEREE_KEY_CHARS).collect();
                Some(format!("{key}{suffix}"))
            }
            // An unparseable mirror never passes submit; if one is on the queue
            // anyway, dedup on the bare key rather than inventing an identity.
            Err(_) => Some(key.to_string()),
        }
    }
}

impl JobSpec {
    /// sprint!463 T2 — every address the lifecycle mail fans out to. The
    /// comma form is the multi-target booking (`--notify a@x,b@x`), which
    /// the pre-463 runner silently collapsed to its first element: a
    /// two-target booking's record carried ONE target and incident #1's
    /// failure mail reached neither lane. A single address stays a
    /// one-element list; an unparseable element is dropped LOUDLY (the
    /// issue's second remedy — the schema must never collapse silently).
    pub fn notify_targets(&self) -> Vec<Address> {
        let Some(notify) = self.notify.as_deref() else {
            return Vec::new();
        };
        let mut targets = Vec::new();
        for element in notify.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            match Address::parse(element) {
                Ok(address) => targets.push(address),
                Err(error) => {
                    eprintln!(
                        "[jobs] notify target {element:?} did not parse ({error:#}) — \
                         dropped from the fan-out (sprint!463 T2)"
                    );
                }
            }
        }
        targets
    }
}

/// Chars of a user key kept ahead of a mirror suffix: `key_file_name` keeps
/// 120 and the suffix (`|mirror:` + 16 hex) is 24.
const REFEREE_KEY_CHARS: usize = 96;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Poison {
    pub at: String,
    pub pid: u32,
    pub name: String,
    #[serde(default)]
    pub command: Option<String>,
    /// Remote-source attribution (i240 T2): `from <peer-ip>` when the
    /// poisoner descended from an `sshd` session whose TCP peer resolved;
    /// `None` otherwise. Old records deserialize with None.
    #[serde(default)]
    pub source: Option<String>,
    /// Issue 110: the sshd-to-poisoner parent chain, captured live.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ancestry: Option<String>,
}

/// sprint!463 T1 — WHO cancelled, recorded on the cancel marker and
/// folded into the finished record. A `cancelled` outcome with no actor
/// is indistinguishable from an unattributed kill: the 01a262ea arc (a
/// 9.2 h-clean exclusive cancelled with three lanes categorically
/// excluded) stayed unresolvable because the schema could not name the
/// canceller. `name` carries the full identity (`inbox@rig`, `unknown`
/// when no identity is bound — the bare-shell console class).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CancelActor {
    /// `inbox@rig` of the canceller, or `unknown`.
    pub name: String,
    /// Which surface issued it: `cli` (a `rig cancel` from a lane or a
    /// human) or a runner-side reason (`runner: poison policy — ...`,
    /// `runner-side: ...` for markers with no actor row).
    pub how: String,
    /// When the cancel was issued (RFC 3339). Absent on the fallback row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
}

impl CancelActor {
    /// The end-mail rendering: `name (how)`.
    pub fn display(&self) -> String {
        format!("{} ({})", self.name, self.how)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JobRecord {
    pub spec: JobSpec,
    pub executor_pid: u32,
    #[serde(default)]
    pub child_pid: Option<u32>,
    pub started_at: String,
    #[serde(default)]
    pub ended_at: Option<String>,
    /// `done`, `failed`, `timeout`, `cancelled`, `executor-died`, `no-result`.
    #[serde(default)]
    pub outcome: Option<String>,
    #[serde(default)]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub poisoned: Vec<Poison>,
    /// sprint!463 T1 — who cancelled a `cancelled` run (None on every
    /// other outcome; records written before the field existed decode
    /// with None, and the wire skips it while unset).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancel_actor: Option<CancelActor>,
    /// sprint!326 T5: when the FIRST poison was mailed — the notified
    /// agent's decide window opens here and expires into an auto-cancel.
    #[serde(default)]
    pub poison_first_at: Option<String>,
    /// sprint!326 T5: the notified agent answered keep (`rig keep <rig> <id>`);
    /// the window never expires into an auto-cancel. The poison stays in the
    /// ledger and the end mail either way.
    #[serde(default)]
    pub decide_kept: bool,
    /// sprint!326 T6 + sprint!346 T5: lone housekeeping-daemon contenders
    /// under watch (syspolicyd, the Spotlight indexers) — poison only if one
    /// persists past the grace; a blip never does.
    #[serde(default)]
    pub poison_blips: Vec<Poison>,
    /// sprint!326 T6: blips that never persisted — end-mail evidence only,
    /// never poison.
    #[serde(default)]
    pub poison_tolerated: Vec<Poison>,
    /// Last probe that saw ANY poisoner — a fresh pid or a recorded one still
    /// running (sprint!087 F2). `Poison::at` is first sight only, so a
    /// foreign build lasting an hour registers once; this is what proves the
    /// later part of a long exclusive run clean ("clean since").
    #[serde(default)]
    pub poison_last_seen: Option<String>,
    /// VM-infrastructure processes born after this job started, while the
    /// job declared `vm` (issue 039): treated as the job's own. Recorded,
    /// never poison, never mailed per-probe.
    #[serde(default)]
    pub vm_exempt: Vec<Poison>,
    /// VM-infrastructure processes that already existed at job start of a
    /// `vm`-declaring job: the job's containers may run inside them, so
    /// their load cannot be told apart from foreign docker work. Recorded,
    /// never poison — but the end mail carries the bucket so the
    /// adjudicator sees the run lost its foreign-load guarantee.
    #[serde(default)]
    pub vm_shared: Vec<Poison>,
    /// Issue 139 T8: set once an Exclusive or GPU-serial booking ran past
    /// [`MISCLASSIFICATION_AFTER`] at a low mean CPU — the seat may be
    /// mis-classified. Advisory only; never changes admission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub misclassification_hint: Option<String>,
    /// Isolation flip (owner decree 2026-12-17): the peak number of managed
    /// Shared co-tenants the scheduler admitted beside a LENDING exclusive
    /// while it ran, sampled at each poison probe. `None` on isolated seats
    /// (they never lend) and on records written before the flip — the end
    /// mail carries the `LENT` line only when this is set, so a lending
    /// cell's numbers are loudly not-timing-grade.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub co_tenants_peak: Option<usize>,
    /// Provenance of the machine that ran the job (issue 055).
    #[serde(default)]
    pub environment: Option<RunEnvironment>,
    /// Measured numbers read from `result_path` before the worktree is
    /// cleaned up (a verify run's counted cell).
    #[serde(default)]
    pub measured: Option<BTreeMap<String, f64>>,
    /// Ratio-to-baseline verdicts, set when a verify run finished.
    #[serde(default)]
    pub verify_outcome: Option<VerifyOutcome>,
    /// The launch context the executor was born into, named by its parent
    /// chain's top ancestor (issue 158 T1): `launchd` on a good GUI-domain
    /// birth, `launchd (sshd-rooted)` when an sshd login sits anywhere in
    /// the chain — the class that loses local-network access once the login
    /// ends. `None` when the process table cannot answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launcher: Option<String>,
}

/// The one field the tenant census reads from a finished job's record. A
/// projection, not [`JobRecord`]: deserializing the whole record costs ~7x
/// more, and the census only needs who the job ran for.
#[derive(Deserialize)]
struct DoneTenant {
    spec: DoneTenantSpec,
}

#[derive(Deserialize)]
struct DoneTenantSpec {
    #[serde(default)]
    tenant: Option<String>,
}

/// One line of `rig status` for a managed job. `text` is the preformatted
/// CLI rendering; the rest is structured for UIs that split title and
/// metadata. Structured fields are `#[serde(default)]` so probes from older
/// builds — which send only `id` and `text` — still decode.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct JobLine {
    pub id: String,
    pub text: String,
    /// The job's title/command, without the id, lane, or target prefixes.
    #[serde(default)]
    pub title: Option<String>,
    /// `Shared` or `Exclusive`.
    #[serde(default)]
    pub lane: Option<String>,
    /// Queue position (1-based), for waiting jobs.
    #[serde(default)]
    pub position: Option<usize>,
    /// Elapsed minutes, for running jobs.
    #[serde(default)]
    pub minutes: Option<i64>,
    /// Who gets the lifecycle mail.
    #[serde(default)]
    pub notify: Option<String>,
    /// Poison-probe strikes against an exclusive run.
    #[serde(default)]
    pub poisoned: usize,
    /// When a poisoner was last seen on the rig (RFC 3339; sprint!087 F2) —
    /// a poisoned run that went clean shows how long it has been clean.
    #[serde(default)]
    pub poison_last_seen: Option<String>,
    /// Proposed wall-clock estimate in seconds (`rig run --est 30m`).
    #[serde(default)]
    pub est_secs: Option<u64>,
    /// Issue 144: the estimate before a low-priority demote rewrote it —
    /// `None` unless the job was demoted. Display + the restore path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_est_secs: Option<u64>,
    /// Queue-tier jump, human-approved (`[urgent]` title prefix).
    #[serde(default)]
    pub urgent: bool,
    /// The job's resource ask (`needs.cores`), for the watchdog's idle-rig
    /// fit check (issue 085). `None` on probes from older builds — no fit
    /// can be asserted, so those jobs never fire the incident.
    #[serde(default)]
    pub needs_cores: Option<f64>,
    /// Rig capabilities the job requires, same purpose.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub needs_caps: Vec<String>,
    /// Whether the watchdog may auto-move this job (issue 085). Absent on
    /// older probes — decodes `false`, mail-only.
    #[serde(default)]
    pub movable: bool,
    /// Who the job runs for (issue 088). Absent on first-party jobs and on
    /// probes from older builds — the `text` line carries it too, so a viewer
    /// that only reads `text` still sees who holds the box.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant: Option<String>,
    /// Issue 139: load-invariant exclusive (the lending seat) — `false` on
    /// probes from older builds, which read every exclusive as plain.
    #[serde(default)]
    pub load_invariant: bool,
    /// The isolation contract (see [`JobSpec::isolated`]). `None` on probes
    /// from older builds AND on pre-flip records; the queue render and the
    /// drain read treat a queued `None` as lending and an explicit
    /// `Some(true)` as the isolated timing contract.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isolated: Option<bool>,
    /// Issue 139: GPU-serial seat. `false` on older probes.
    #[serde(default)]
    pub gpu_serial: bool,
}

impl JobLine {
    /// The honest duration: the pre-demote estimate when the low-priority
    /// decree rewrote `est_secs` to the days-tier placeholder (issue 144).
    pub fn honest_est_secs(&self) -> Option<u64> {
        honest_est_secs(self.est_secs, self.base_est_secs)
    }

    /// A RUNNING job past its honest estimate (see [`overran`]).
    pub fn overran(&self) -> bool {
        self.minutes
            .is_some_and(|minutes| overran(minutes, self.honest_est_secs()))
    }
}

/// See [`JobLine::honest_est_secs`]. A demote never changes how long the
/// work takes, so overrun checks read the base estimate when one exists —
/// the 2026-12-18 bmo seat sat 53 min past its real 4h behind a "3d" label.
pub fn honest_est_secs(est_secs: Option<u64>, base_est_secs: Option<u64>) -> Option<u64> {
    base_est_secs.or(est_secs)
}

/// Whether `elapsed_minutes` of running exceeds the honest estimate.
/// Un-estimated jobs never overrun (no proposal to exceed).
pub fn overran(elapsed_minutes: i64, honest_est_secs: Option<u64>) -> bool {
    honest_est_secs.is_some_and(|secs| {
        elapsed_minutes.saturating_mul(60) > i64::try_from(secs).unwrap_or(i64::MAX)
    })
}

pub struct JobSummary {
    pub running: Vec<JobLine>,
    pub queued: Vec<JobLine>,
    /// Executor + child pids of running jobs: their trees are not contenders.
    pub managed_pids: Vec<u32>,
    /// The running jobs' own payload commands (riir-ai 1263): the marker
    /// source for the broken-parentage affinity arm in `rig::job_tree`.
    pub payload_argv: Vec<String>,
    /// The running jobs' declared payload tokens (`--payload`, i240 T2):
    /// joined into the same marker set beside `payload_argv`.
    pub payload_declared: Vec<String>,
    /// The standing per-tenant waited-vs-ran census (issue 088); empty on a
    /// rig no tenant has ever touched.
    pub tenants: Vec<crate::tenant::TenantCensus>,
}

/// Picks the rig for `rig run auto`: takes jobs, online, has the required
/// capabilities; an exclusive job prefers a quiet rig with nothing managed
/// running, a shared one the most free cores; fewer waiting jobs first.
/// `exclude` names rigs the job may not run on (a verify run never lands on
/// the rig that produced the gain it re-measures, issue 055).
pub fn pick_rig(
    results: &[(String, Result<rig::RigProbe>, Duration)],
    rigs: &crate::Rigs,
    needs: &Needs,
    lane: Lane,
    exclude: &[String],
) -> Result<String> {
    let mut candidates: Vec<(usize, i64, String)> = results
        .iter()
        .filter_map(|(name, outcome, _)| {
            let probe = outcome.as_ref().ok()?;
            if exclude.iter().any(|rig| rig == name) {
                return None;
            }
            let rig = rigs.rigs.get(name)?;
            if !rig.accepts_jobs
                || needs
                    .rig_caps()
                    .iter()
                    .any(|cap| !rig.caps.iter().any(|own| own == cap))
            {
                return None;
            }
            let free = probe.cores as f64 - probe.load1.unwrap_or(0.0);
            // Issue 139: the target's Shared-only reserve is assumed
            // ARMED at pick time (the lane state there is unknown) — the
            // conservative read, so `auto` never lands a job the seat
            // math would refuse.
            let free = match lane {
                Lane::Shared => free - exclusive_reserve(probe.cores as f64),
                Lane::Exclusive => free,
            };
            let unfit = match lane {
                Lane::Exclusive => usize::from(!(probe.quiet && probe.running.is_empty())),
                Lane::Shared => usize::from(free < needs.cores),
            };
            Some((
                unfit * 1000 + probe.queued.len() + probe.running.len(),
                -(free as i64),
                name.clone(),
            ))
        })
        .collect();
    candidates.sort();
    candidates
        .into_iter()
        .next()
        .map(|(_, _, name)| name)
        .with_context(|| format!("no online rig takes this job (needs caps {:?})", needs.caps))
}

/// Paths that name one rig's private layout — a command carrying one cannot
/// run (or measure honestly) on another box. The [`default_movable`] heuristic
/// pins on these; everything else moves.
const RIG_SPECIFIC_MARKERS: [&str; 9] = [
    "/Users/", // a macOS home path (per-rig)
    "C:\\\\",  // a Windows drive (the 4090)
    "E:/", "E:\\\\", // the 4090's data volume
    "/tmp/",  // per-rig scratch (`/tmp/<plan>` build dirs)
    "bmo", "4090", "amo", "m3", // a rig named in the command itself
];

/// The `--movable`/`--pin` default for a submission (issue 085): movable for
/// `auto` submits and Shared jobs with no rig-specific path in the command;
/// pinned otherwise. An explicit `--movable`/`--pin` wins over this — the
/// submitter knows their command better than the heuristic does.
/// Verify runs always pin (a re-measurement is bound to its cell + baseline;
/// the moved-run numbers would not answer the same question).
#[must_use]
pub fn default_movable(
    target_auto: bool,
    lane: Lane,
    argv: &[String],
    cwd: Option<&str>,
    worktree: Option<&str>,
    verify: bool,
) -> bool {
    if verify {
        return false;
    }
    let rig_specific = cwd
        .into_iter()
        .chain(argv.iter().map(String::as_str))
        .any(|text| {
            RIG_SPECIFIC_MARKERS
                .iter()
                .any(|marker| text.contains(marker))
        });
    if rig_specific {
        return false;
    }
    // A worktree spec (`repo@sha`) is fleet-portable in principle — the move
    // re-verifies resolvability on the target before committing — so it does
    // not pin by itself; the lane rule decides.
    let _ = worktree;
    target_auto || lane == Lane::Shared
}

/// Parses a duration like `90s`, `30m`, `2h`, `1d`.
pub fn parse_duration(text: &str) -> Result<Duration> {
    let text = text.trim();
    let mut rest = text;
    let mut seconds = 0u64;
    loop {
        let split = rest
            .find(|character: char| !character.is_ascii_digit())
            .with_context(|| format!("{text:?}: add a unit, e.g. {text}m"))?;
        let (amount, tail) = rest.split_at(split);
        let amount: u64 = amount
            .parse()
            .with_context(|| format!("invalid duration {text:?}"))?;
        let unit_len = tail
            .find(|character: char| character.is_ascii_digit())
            .unwrap_or(tail.len());
        let (unit, tail) = tail.split_at(unit_len);
        let scale = match unit {
            "s" => 1,
            "m" => 60,
            "h" => 3600,
            "d" => 86_400,
            _ => bail!("invalid duration {text:?}: use 90s, 30m, 2h, 1h30m or 1d"),
        };
        seconds = amount
            .checked_mul(scale)
            .and_then(|segment| seconds.checked_add(segment))
            .with_context(|| format!("duration {text:?} is too long"))?;
        if tail.is_empty() {
            return Ok(Duration::from_secs(seconds));
        }
        rest = tail;
    }
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

fn short(id: &str) -> &str {
    id.get(id.len().saturating_sub(8)..).unwrap_or(id)
}

/// The time a run was last seen poisoned: the explicit last sighting, else
/// (records from builds before sprint!087) the newest first-sight stamp.
fn poison_last_seen<'a>(poisoned: &'a [Poison], last_seen: Option<&'a str>) -> Option<&'a str> {
    last_seen.or_else(|| poisoned.iter().map(|poison| poison.at.as_str()).max())
}

/// Whole minutes from `from` to `to` (RFC 3339), floored at 0.
fn minutes_between(from: &str, to: &str) -> Option<i64> {
    let from = chrono::DateTime::parse_from_rfc3339(from).ok()?;
    let to = chrono::DateTime::parse_from_rfc3339(to).ok()?;
    Some(to.signed_duration_since(from).num_minutes().max(0))
}

/// Whole seconds from `from` to `to` (RFC 3339), floored at 0. An unusable
/// stamp reads as "older than any grace" — the caller's fail-safe direction.
fn elapsed_secs(from: &str, to: &str) -> u64 {
    match (
        chrono::DateTime::parse_from_rfc3339(from),
        chrono::DateTime::parse_from_rfc3339(to),
    ) {
        (Ok(from), Ok(to)) => to.signed_duration_since(from).num_seconds().max(0) as u64,
        _ => u64::MAX,
    }
}

/// The `rig status` poison tag (sprint!087 F2): the count alone conflated
/// "poisoned once in hour one" with "poisoned now"; the tag carries the last
/// sighting and how long the rig has been clean since, so an adjudicator can
/// tell the clean measurement windows of a long exclusive run. Empty when
/// the run was never poisoned.
pub fn poison_tag(
    count: usize,
    last_seen: Option<&str>,
    now: &str,
    source: Option<&str>,
) -> String {
    if count == 0 {
        return String::new();
    }
    let from = source
        .map(|source| format!(", {source}"))
        .unwrap_or_default();
    let Some(last) = last_seen else {
        return format!(" · POISONED ×{count}{from}");
    };
    let clock = chrono::DateTime::parse_from_rfc3339(last)
        .map(|at| at.with_timezone(&chrono::Utc).format("%H:%MZ").to_string())
        .unwrap_or_else(|_| last.to_string());
    match minutes_between(last, now) {
        Some(clean) if clean >= 1 => {
            format!(" · POISONED ×{count}{from}, last {clock}, clean {clean} min since")
        }
        _ => format!(" · POISONED ×{count}{from}, last {clock} (live)"),
    }
}

/// The end-mail poison window (sprint!087 F2): first and last sighting plus
/// the clean tail, so the verdict separates an early taint from a run
/// measured poisoned to its end. Empty when the run was never poisoned.
pub fn poison_window(poisoned: &[Poison], last_seen: Option<&str>, ended_at: &str) -> String {
    let Some(first) = poisoned.iter().map(|poison| poison.at.as_str()).min() else {
        return String::new();
    };
    let last = poison_last_seen(poisoned, last_seen).unwrap_or(first);
    let tail = match minutes_between(last, ended_at) {
        Some(clean) if clean >= 1 => format!("clean for the final {clean} min of the run"),
        _ => "poisoned to the end of the run".to_string(),
    };
    format!(
        "\nPOISON WINDOW: ×{} first {first}, last seen {last}; {tail} (ended {ended_at})",
        poisoned.len()
    )
}

/// Whether a job's process group still has members (sprint!087 F1). The job
/// child leads its own group, so an executor that died while its child ran
/// leaves a live group: the rig is NOT empty and the reservation must hold.
#[cfg(unix)]
fn group_alive(pgid: u32) -> bool {
    let Ok(group) = libc::pid_t::try_from(pgid) else {
        return false;
    };
    // SAFETY: signal 0 to a process group only checks that it exists.
    let result = unsafe { libc::kill(-group, 0) };
    result == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(not(unix))]
fn group_alive(pgid: u32) -> bool {
    // Issue 084 T2: the sysinfo table has no process-group column on
    // Windows, so the child-group hold degrades to child-pid liveness -
    // reachable and real now that process_alive is no longer a stub.
    crate::process_alive(pgid)
}

/// sprint!060: `rig status` renders `short(&id)` (the last 8 hex chars), but
/// `rig cancel`/`log`/`set` used to key file lookups on the literal id, so a
/// short id answered a false "no such job here" - a non-answer about the
/// world, reproduced 4x in one hour across two routes. Resolve it: when the
/// id is short (not a full uuid), scan the job dirs for the unique record
/// whose stem ENDS WITH the id (exactly `short()`'s rendering rule) and
/// return the full id. Ambiguous and unknown both refuse - naming what the
/// caller should pass - never a false absence.
fn resolve_job_id(jobs_root: &Path, id: &str) -> Result<String> {
    let looks_full = id.contains('-') && id.len() >= 32;
    if looks_full {
        return Ok(id.to_string());
    }
    let mut hits: Vec<String> = Vec::new();
    let mut scan = |sub: &str, suffix: &str| {
        if let Ok(entries) = fs::read_dir(jobs_root.join(sub)) {
            for entry in entries.flatten() {
                let name_os = entry.file_name();
                let stem = name_os.to_str();
                if let Some(stem) = stem {
                    if let Some(stem) = stem.strip_suffix(suffix) {
                        if stem.len() >= id.len() && stem.ends_with(id) {
                            hits.push(stem.to_string());
                        }
                    }
                }
            }
        }
    };
    scan("queue", ".json");
    scan("running", ".json");
    scan("running", ".starting");
    scan("running", ".cancel");
    scan("done", ".json");
    scan("logs", ".log");
    hits.sort();
    hits.dedup();
    match hits.as_slice() {
        [one] => Ok(one.clone()),
        [] => anyhow::bail!(
            "no job matching {id} here (short ids resolve against queue/running/done/logs - pass the full uuid from `rig status <rig>` or the end mail)"
        ),
        many => anyhow::bail!(
            "short id {id} matches {} jobs ({}) - pass the full uuid from `rig status <rig>`",
            many.len(),
            many.iter().map(|m| short(m)).collect::<Vec<_>>().join(", ")
        ),
    }
}

/// sprint!463 T1 — the running cancel marker for `id`, written by
/// [`Mailroom::cancel_job_with_actor`].
fn cancel_marker(running_dir: &Path, id: &str) -> PathBuf {
    running_dir.join(format!("{id}.cancel"))
}

/// sprint!463 T1 — the actor sidecar beside the cancel marker: one JSON
/// [`CancelActor`], folded into the record by `finish` and removed there.
fn cancel_actor_path(running_dir: &Path, id: &str) -> PathBuf {
    running_dir.join(format!("{id}.cancel.actor"))
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Option<T> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let staged = path.with_extension("tmp");
    fs::write(&staged, serde_json::to_vec_pretty(value)?)?;
    fs::rename(&staged, path)?;
    Ok(())
}

fn json_files(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| {
                    path.extension()
                        .is_some_and(|extension| extension == "json")
                })
                .collect()
        })
        .unwrap_or_default();
    // UUIDv7 names sort by submission time: the queue is FIFO.
    files.sort();
    files
}

/// Held while scheduling; a crashed holder is ignored after a minute.
struct FileLock(PathBuf);

impl FileLock {
    fn acquire(path: &Path) -> Option<Self> {
        let stale = fs::metadata(path)
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age > SCHEDULE_LOCK_STALE);
        if stale {
            fs::remove_file(path).ok();
        }
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .ok()
            .map(|_| Self(path.to_path_buf()))
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        fs::remove_file(&self.0).ok();
    }
}

/// What the scheduler knows about free capacity right now.
#[derive(Debug, Clone)]
pub struct Capacity {
    pub cores: f64,
    pub load1: Option<f64>,
    pub mem_free_gb: Option<f64>,
    pub gpu_free_gb: Option<f64>,
}

/// Issue 139: the per-rig Shared-only reserve — the last slice of the box
/// Shared admission may never touch, so an Exclusive can start without
/// waiting for a shared drain. Scales down on small rigs so the default
/// 5-core ask never starves a rig under 10 cores (bmo: 5.0 of 30; a
/// 12-core rig: 2.4; a 6-core rig: 1.2).
pub const EXCLUSIVE_RESERVE_CORES: f64 = 5.0;

pub fn exclusive_reserve(cores: f64) -> f64 {
    (cores * 0.2).min(EXCLUSIVE_RESERVE_CORES)
}

/// Whether a shared job fits next to the running ones. Both the measured load
/// and the declared reservations must leave room: load lags a just-started
/// job, and reservations miss work nobody declared.
///
/// `exclusive_running` gates the Shared-only reserve (issue 139): it applies
/// ONLY while the exclusive lane is free — an Exclusive consumes the reserve
/// (that is what makes its start instant), and re-applying it while one runs
/// would double-count its ask (bmo would lend Shared 20 cores instead of 25).
pub fn fits(needs: &Needs, capacity: &Capacity, reserved: &Needs, exclusive_running: bool) -> bool {
    let busy_cores = capacity.load1.unwrap_or(0.0).max(reserved.cores);
    let reserve = if exclusive_running {
        0.0
    } else {
        exclusive_reserve(capacity.cores)
    };
    let cores_ok = needs.cores <= (capacity.cores - reserve - busy_cores).max(0.0);
    let mem_ok = capacity
        .mem_free_gb
        .is_none_or(|free| needs.mem_gb + MEM_HEADROOM_GB <= free);
    let gpu_ok = needs.gpu_mem_gb <= 0.0
        || capacity
            .gpu_free_gb
            .is_some_and(|free| needs.gpu_mem_gb <= free - reserved.gpu_mem_gb);
    cores_ok && mem_ok && gpu_ok
}

/// The capacity the queue-head render reads (issue 079). The scheduler
/// builds the same struct at admit time; one constructor keeps the render
/// and the admission honest about the same box.
fn render_capacity() -> Capacity {
    Capacity {
        cores: std::thread::available_parallelism().map_or(1.0, |cores| cores.get() as f64),
        load1: rig::load_average(),
        mem_free_gb: rig::memory_free_gb(),
        gpu_free_gb: rig::gpu_free_gb(),
    }
}

/// Issue 079 — which axis of [`fits`] fails first, for the queue-head
/// render. Pure; the scheduler admits, this only names the blocker.
pub fn blocking_axis(
    needs: &Needs,
    capacity: &Capacity,
    reserved: &Needs,
    exclusive_running: bool,
) -> Option<&'static str> {
    let busy_cores = capacity.load1.unwrap_or(0.0).max(reserved.cores);
    let reserve = if exclusive_running {
        0.0
    } else {
        exclusive_reserve(capacity.cores)
    };
    if needs.cores > (capacity.cores - reserve - busy_cores).max(0.0) {
        return Some("cores");
    }
    if capacity
        .mem_free_gb
        .is_some_and(|free| needs.mem_gb + MEM_HEADROOM_GB > free)
    {
        return Some("memory");
    }
    if needs.gpu_mem_gb > 0.0
        && capacity
            .gpu_free_gb
            .is_none_or(|free| needs.gpu_mem_gb > free - reserved.gpu_mem_gb)
    {
        return Some("gpu-memory");
    }
    None
}

/// Issue 079 — the enqueue-side loud refusal. A rig that can never report
/// GPU capacity (not macOS, no nvidia-smi on PATH) cannot serve a
/// `--gpu-mem` ask: refuse at submission with the reason, never queue it
/// into a silent forever-wait. A `None` from a probe HICCUP on a capable
/// rig is not this case — `gpu_capable()` checks presence, not health.
pub fn ensure_gpu_ask_servable(gpu_mem_gb: f64, gpu_capable: bool) -> Result<()> {
    if gpu_mem_gb > 0.0 && !gpu_capable {
        bail!(
            "rig reports no GPU capacity (not macOS unified memory, no nvidia-smi on PATH) — \
             a --gpu-mem ask would wait forever; submit to a rig that has one"
        );
    }
    Ok(())
}

/// Issue 139: per-rig servability for the reserve era — a Shared (or
/// A LENDING booking (Shared, or a lending Exclusive) that asks bigger than
/// `cores - reserve` can never be packed beside the Shared-only reserve, so
/// refuse at submit naming both numbers instead of queueing a forever-wait.
/// An ISOLATED exclusive is exempt (it takes the whole box and needs no
/// seat math).
pub fn reserve_servability_refusal(
    rig_cores: usize,
    needs_cores: f64,
    lane: Lane,
    lends: bool,
) -> Option<String> {
    let seat_ask = match lane {
        Lane::Exclusive => lends,
        Lane::Shared => true,
    };
    if !seat_ask || needs_cores <= 0.0 {
        return None;
    }
    let free = rig_cores as f64 - exclusive_reserve(rig_cores as f64);
    (needs_cores > free).then(|| {
        format!(
            "rig has {rig_cores} cores and keeps {:.1} reserved for exclusive starts — \
             an ask of {needs_cores} cores can never be packed beside it (issue 139); \
             lower --cores or use a bigger rig",
            exclusive_reserve(rig_cores as f64)
        )
    })
}

/// Issue 139 T8: how long a seat-holding booking runs before its mean CPU
/// is judged.
pub const MISCLASSIFICATION_AFTER: Duration = Duration::from_secs(60 * 60);
/// Issue 139 T8: mean job-tree CPU (percent of one core) below which a
/// seat-holding booking looks idle to the CPU axis.
pub const MISCLASSIFICATION_LOW_CPU_PCT: f64 = 50.0;

/// Issue 139 T8, the mis-classification hint: an Exclusive (either kind) or
/// GPU-serial booking that has run at least [`MISCLASSIFICATION_AFTER`] with
/// a mean job-tree CPU under [`MISCLASSIFICATION_LOW_CPU_PCT`] holds a seat
/// its load does not show. Pure; `None` when the job is not seat-holding,
/// too young, unsampled, or busy. CPU-ONLY: macOS exposes no sudo-free
/// per-process GPU utilisation, so a GPU-bound job reads idle here — the
/// hint says so instead of guessing.
pub fn misclassification_hint(
    spec: &JobSpec,
    elapsed: Duration,
    mean_cpu_pct: Option<f64>,
) -> Option<String> {
    let seat_holding = spec.lane == Lane::Exclusive || spec.gpu_serial;
    let mean_cpu_pct = mean_cpu_pct?;
    if !seat_holding
        || elapsed < MISCLASSIFICATION_AFTER
        || mean_cpu_pct >= MISCLASSIFICATION_LOW_CPU_PCT
    {
        return None;
    }
    let advice = match (spec.lane, spec.load_invariant) {
        (Lane::Exclusive, false) => {
            "if it is not a timing cell, book --shared (or --exclusive --load-invariant to keep the \
             seat and its poison defense while lending the box)"
        }
        (Lane::Exclusive, true) => "if it needs no lane serialization, book --shared",
        (Lane::Shared, _) => "if it does not need the GPU-serial seat, drop --gpu-serial",
    };
    Some(format!(
        "{} held its {} seat {} min at a mean {mean_cpu_pct:.0}% CPU (< {MISCLASSIFICATION_LOW_CPU_PCT:.0}%): \
         {advice}. CPU-only read — macOS has no sudo-free per-process GPU probe, so GPU-bound \
         work looks idle here; ignore if the job is GPU work (issue 139 T8)",
        short(&spec.id),
        seat_label(spec),
        elapsed.as_secs() / 60,
    ))
}

/// Issue 139: the seat a booking holds, for the queue render and the
/// reclass verdict — `Exclusive 5c lend`, `Exclusive 5c ISO`,
/// `Shared 3c gpu-serial`.
pub fn seat_label(spec: &JobSpec) -> String {
    let tag = match (spec.lane, spec.isolated, spec.gpu_serial) {
        (Lane::Exclusive, Some(true), _) => " ISO",
        (Lane::Exclusive, _, _) => " lend",
        (Lane::Shared, _, true) => " gpu-serial",
        _ => "",
    };
    format!("{:?} {}c{tag}", spec.lane, spec.needs.cores)
}

/// Whether an exclusive booking holds the LENDING seat (shared jobs admit
/// beside it, thread-capped) as opposed to the isolated timing contract
/// (full-box drain, never capped). For QUEUED and starting specs: absent
/// means lending — the owner's 2026-12-17 flip applies to pre-flip queued
/// records. See [`JobSpec::isolated`] for the full `None` trifurcation.
pub fn lends(spec: &JobSpec) -> bool {
    spec.isolated != Some(true)
}

/// The same read for a RUNNING spec, where `None` is grandfathered the
/// other way: a cell that started before the flip (and was not an explicit
/// LI booking) keeps its full-box silence regardless of when the binary
/// swap lands. An explicit `Some(false)` is the post-flip lending seat; a
/// legacy LI record keeps lending too.
pub fn lends_running(spec: &JobSpec) -> bool {
    match spec.isolated {
        Some(false) => true,
        Some(true) => false,
        None => spec.load_invariant,
    }
}

/// Issue 139: the declared-ask thread caps injected at spawn for Shared and
/// lending Exclusive bookings — NEVER an isolated Exclusive (the timing
/// contract keeps its default thread environment verbatim). Only vars the
/// submitter did NOT set: the injection lands before `spec.env` is applied,
/// and an argv `NAME=VALUE` env form wins over everything. Honest limit,
/// disclosed in the job log: a job whose libraries ignore these vars is NOT
/// capped, and a thread count can change float reduction order — a job that
/// needs its own order sets its own vars explicitly and wins.
pub fn thread_caps_for(spec: &JobSpec) -> Option<std::collections::BTreeMap<String, String>> {
    let inject = match spec.lane {
        Lane::Shared => !spec.no_cap,
        Lane::Exclusive => lends(spec) && !spec.no_cap,
    };
    if !inject {
        return None;
    }
    let threads = spec.needs.cores.floor().max(1.0);
    let n = format!("{threads}");
    let mut caps = std::collections::BTreeMap::new();
    for var in [
        "CARGO_BUILD_JOBS",
        "RAYON_NUM_THREADS",
        "OMP_NUM_THREADS",
        "VECLIB_MAXIMUM_THREADS",
        "OPENBLAS_NUM_THREADS",
        "MKL_NUM_THREADS",
    ] {
        if !spec.env.contains_key(var) {
            caps.insert(var.to_string(), n.clone());
        }
    }
    if !spec.env.contains_key("MAKEFLAGS") {
        caps.insert("MAKEFLAGS".to_string(), format!("-j{threads}"));
    }
    (!caps.is_empty()).then_some(caps)
}

/// Tier boundaries for the queue order: estimates under a minute, under a
/// day, and everything longer (owner decree 2026-11-12). Within a tier the
/// shortest estimate starts first; across tiers the shorter tier wins.
const TIER_MINUTES_SECS: u64 = 60;
/// Days-tier boundary (plan 057): an estimate at or above this is the days
/// tier. `pub(crate)` so the boss low-priority rule targets it exactly.
pub(crate) const TIER_DAYS_SECS: u64 = 24 * 60 * 60;
/// Sort value for an un-estimated job: it reads as an hour-tier job with a
/// mid-tier estimate, so omitting `--est` neither starves nor outranks an
/// honest estimate.
const EST_PLACEHOLDER_SECS: u64 = 60 * 60;

/// The queue tier [`JobSpec::est_secs`] places a job in. Pure, so the
/// scheduler, `rig status`, and the panel always agree on the order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum JobTier {
    Minutes,
    Hours,
    Days,
}

impl JobTier {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Minutes => "minutes",
            Self::Hours => "hours",
            Self::Days => "days",
        }
    }
}

/// The exec task's trigger-window size, a constant: the window is only the
/// START safety net (it must be alive at StartBoundary so a /run that
/// failed to take still fires); it never bounds the running instance —
/// deleting an expired registration does NOT stop a live instance
/// (measured 2026-12-09: a ping kept running after its window closed and
/// the registration was reaped). The instance answers to the PT72H
/// ExecutionTimeLimit, a separate setting. Thirty minutes bounds how long
/// a finished job's registration can linger — the 73 h blanket was the
/// 4090's 197-task flood.
pub fn exec_end_boundary() -> chrono::Duration {
    chrono::Duration::minutes(30)
}

pub fn job_tier(est_secs: Option<u64>) -> JobTier {
    match est_secs {
        None => JobTier::Hours,
        Some(secs) if secs < TIER_MINUTES_SECS => JobTier::Minutes,
        Some(secs) if secs < TIER_DAYS_SECS => JobTier::Hours,
        Some(_) => JobTier::Days,
    }
}

/// The human form of a seconds estimate ("45s", "30m", "2h", "3d") — what
/// `parse_duration` accepts back.
pub fn format_secs(secs: u64) -> String {
    if secs == 0 {
        return "0s".to_string();
    }
    let parts = [
        (secs / TIER_DAYS_SECS, "d"),
        (secs % TIER_DAYS_SECS / 3600, "h"),
        (secs % 3600 / 60, "m"),
        (secs % 60, "s"),
    ];
    parts
        .iter()
        .filter(|(amount, _)| *amount > 0)
        .map(|(amount, unit)| format!("{amount}{unit}"))
        .collect()
}

/// The effective queue order, applied everywhere the queue is read (the
/// scheduler, `rig status`, the panel): urgent jobs first — FIFO among
/// themselves, estimate ignored, since the human approval already ranked
/// them — then by tier, then by the per-tenant waiting-age rank (issue 088),
/// then shortest estimate first, then submission order. Pure, so it is
/// testable.
///
/// The rank sits UNDER the tier and ABOVE the estimate: inside a tier the
/// tenant whose oldest queued job has waited longest goes first, so a steady
/// stream from one submitter cannot starve another. It collapses to 0 for
/// every job when no tenant is set, which leaves the order byte-identical to
/// the pre-tenancy sort.
pub fn sort_queue(queue: &mut [JobSpec]) {
    let ranks = crate::tenant::fairness_ranks(queue);
    queue.sort_by(|left, right| {
        let key = |job: &JobSpec| {
            let rank = match job.urgent {
                true => 0,
                false => 1 + job_tier(job.est_secs) as u8,
            };
            let est = match job.urgent {
                true => 0,
                false => job.est_secs.unwrap_or(EST_PLACEHOLDER_SECS),
            };
            (
                rank,
                crate::tenant::rank_of(&ranks, job),
                est,
                job.submitted_at.clone(),
            )
        };
        key(left)
            .cmp(&key(right))
            .then_with(|| left.id.cmp(&right.id))
    });
}

/// Which queued jobs to start, in queue order. Pure, so it is testable. The
/// queue is expected pre-sorted by [`sort_queue`] — both the scheduler and
/// the callers that only display it read the same effective order.
///
/// `quotas` are this rig's per-tenant rows (issue 088): a `Shared` job of a
/// tenant at a cap WAITS — it is skipped, not a `break`, so the jobs behind it
/// still backfill — even when it fits. Exclusive jobs are quota-agnostic (they
/// take the whole box) and a job with no tenant is never limited.
pub fn admit(
    queue: &[JobSpec],
    running: &[JobSpec],
    capacity: &Capacity,
    quiet: bool,
    cooled: bool,
    quotas: &crate::tenant::TenantQuotas,
) -> Vec<String> {
    admit_with(
        queue,
        running,
        capacity,
        quiet,
        cooled,
        quotas,
        &AdmitPolicy::default(),
    )
}

/// sprint!326 T7 — the dispatcher tune's admission signals. The default is
/// the pre-T7 behavior (every test of [`admit`] pins it); the scheduler
/// passes both signals.
#[derive(Debug, Clone)]
pub struct AdmitPolicy {
    /// T7(c), the "kick swallowed on a non-quiet box" class: nothing managed
    /// runs, the cooldown has passed, and the rig is still not quiet — the
    /// Exclusive head is held by contention OUTSIDE the queue (an unmanaged
    /// trainer, a lane's bare cargo). Then Shared jobs behind the head with a
    /// DECLARED estimate ≤ [`BACKFILL_MAX_EST_SECS`] may start if they fit.
    /// One wave only: the next pass sees them running and the head's old
    /// rule applies, so the head waits at most one short wave, never a
    /// stream. Un-estimated jobs never backfill (their 1 h placeholder is a
    /// guess, not a bound).
    pub contention_blocked: bool,
    /// T7(a), the tier inversion: when set, a non-urgent Exclusive head
    /// yields to a Shared job in a strictly SHORTER tier that was skipped
    /// above it for capacity (not quota) — but only while that job has waited
    /// less than its own estimate (placeholder when un-estimated). The bound
    /// makes a job that can never fit cost the head at most its estimate,
    /// never a deadlock; an unreadable `submitted_at` never holds.
    pub now: Option<chrono::DateTime<chrono::Utc>>,
    /// Issue 139: the per-rig cap on concurrently-running Shared jobs.
    /// `Default` is 5 (with the 5-core default ask that bounds the shared
    /// pool at 25 cores on bmo — the Shared-only reserve's complement).
    /// Set from the rig's `max_shared_seats` (absent rigs.json key = 5).
    pub max_shared_seats: usize,
    /// The per-rig cap on concurrently-running LENDING exclusives (owner
    /// 2026-12-17: 5+5+5 cores for exclusives beside 5+5+5 for shared).
    /// Lending seats are co-tenant-tolerant by contract, so they lend to
    /// each other exactly as they lend to Shared. An ISOLATED exclusive
    /// still needs the empty box. Set from the rig's `max_exclusive_seats`.
    pub max_exclusive_seats: usize,
    /// The drain horizon: seconds until the LAST running job is expected to
    /// end (the largest of `est - elapsed`, placeholder when un-estimated,
    /// saturating at 0). While an isolated exclusive waits for the box to
    /// empty, a job behind it with a DECLARED estimate within the horizon
    /// backfills: it finishes before the drain does, so it never delays the
    /// isolated start (EASY backfill). `None` = unknown → no horizon
    /// backfill (the pre-horizon behavior).
    pub drain_horizon_secs: Option<u64>,
}

impl Default for AdmitPolicy {
    fn default() -> Self {
        Self {
            contention_blocked: false,
            now: None,
            max_shared_seats: DEFAULT_MAX_SHARED_SEATS,
            max_exclusive_seats: DEFAULT_MAX_EXCLUSIVE_SEATS,
            drain_horizon_secs: None,
        }
    }
}

/// The default per-rig lending-exclusive cap when `rigs.json` names none:
/// three 5-core seats, the exclusive half of a 30-core box.
pub const DEFAULT_MAX_EXCLUSIVE_SEATS: usize = 3;

/// The drain horizon over running jobs as `(est_secs, elapsed_secs)` —
/// see [`AdmitPolicy::drain_horizon_secs`]. Pure. An empty running set has
/// no horizon (nothing to drain).
pub fn drain_horizon(running: impl IntoIterator<Item = (Option<u64>, u64)>) -> Option<u64> {
    running
        .into_iter()
        .map(|(est, elapsed)| {
            let est = est.unwrap_or(EST_PLACEHOLDER_SECS);
            // A job past its estimate ends at an unknown time, not now: a
            // zero horizon froze every backfill behind one overrun 45 s job
            // (amo 2026-12-18). The floor bounds what a backfill can add to
            // the isolated start.
            if elapsed >= est {
                DRAIN_OVERRUN_HORIZON_SECS
            } else {
                est - elapsed
            }
        })
        .max()
}

/// The remaining time [`drain_horizon`] assumes for a running job already
/// past its estimate.
pub const DRAIN_OVERRUN_HORIZON_SECS: u64 = 15 * 60;

/// How long an isolated exclusive waiting on FOREIGN contention (processes
/// outside the managed queue) lets the queue flow instead of draining it.
/// It cannot start while the foreign load lasts, so draining managed work
/// only idles the box (amo 2026-12-18: one unmanaged 1-core process held
/// 14 queued jobs). Past the grace the drain arms anyway, so a box with
/// constant foreign churn cannot starve the isolated seat forever.
pub const ISOLATED_FOREIGN_GRACE_SECS: u64 = 60 * 60;

/// Whether an isolated exclusive blocked by foreign contention is still
/// inside [`ISOLATED_FOREIGN_GRACE_SECS`]. Unknown time or submission
/// keeps the drain (the conservative pre-grace rule).
fn in_foreign_grace(job: &JobSpec, now: Option<chrono::DateTime<chrono::Utc>>) -> bool {
    let Some(now) = now else {
        return false;
    };
    let Ok(submitted) = chrono::DateTime::parse_from_rfc3339(&job.submitted_at) else {
        return false;
    };
    let waited = now.signed_duration_since(submitted.with_timezone(&chrono::Utc));
    waited.num_seconds() < i64::try_from(ISOLATED_FOREIGN_GRACE_SECS).unwrap_or(i64::MAX)
}

/// Whether a job behind a waiting isolated exclusive finishes inside the
/// drain horizon — the EASY-backfill predicate. Un-estimated jobs never
/// qualify (their placeholder is a guess, not a bound).
fn within_horizon(job: &JobSpec, horizon: Option<u64>) -> bool {
    match (job.est_secs, horizon) {
        (Some(est), Some(horizon)) => est <= horizon,
        _ => false,
    }
}

/// Issue 139: the default per-rig Shared-seat cap when `rigs.json` does not
/// name one. With the 5-core default ask this bounds the shared pool at 25
/// cores on bmo — exactly the 5-core reserve's complement.
pub const DEFAULT_MAX_SHARED_SEATS: usize = 5;

/// Whether `job` (skipped above an Exclusive head for capacity) still holds
/// a longer-tier head at `now` — the T7(a) bound, pure.
fn holds_longer_head(job: &JobSpec, now: chrono::DateTime<chrono::Utc>) -> bool {
    let Ok(submitted) = chrono::DateTime::parse_from_rfc3339(&job.submitted_at) else {
        return false;
    };
    let waited = now.signed_duration_since(submitted.with_timezone(&chrono::Utc));
    let bound = job.est_secs.unwrap_or(EST_PLACEHOLDER_SECS);
    waited.num_seconds() < i64::try_from(bound).unwrap_or(i64::MAX)
}

/// [`admit`] with the T7 signals — see [`AdmitPolicy`].
pub fn admit_with(
    queue: &[JobSpec],
    running: &[JobSpec],
    capacity: &Capacity,
    quiet: bool,
    cooled: bool,
    quotas: &crate::tenant::TenantQuotas,
    policy: &AdmitPolicy,
) -> Vec<String> {
    let mut start = Vec::new();
    // Issue 139 + isolation flip (owner decree 2026-12-17): a RUNNING
    // ISOLATED exclusive still drains the whole box — nothing starts while
    // it runs, verbatim. A running LENDING seat keeps the lane (serialization
    // + foreign-poison defense) and lends the rest of the box: managed
    // Shared jobs admit beside it. A RUNNING pre-flip record (`isolated:
    // None`, not LI) is grandfathered isolated — the silence it booked at
    // submit survives the binary swap.
    if running
        .iter()
        .any(|job| job.lane == Lane::Exclusive && !lends_running(job))
    {
        return start;
    }
    let mut lane_held = running.iter().any(|job| job.lane == Lane::Exclusive);
    let mut exclusive_seats = running
        .iter()
        .filter(|job| job.lane == Lane::Exclusive)
        .count();
    // Set when the walk passed an isolated exclusive waiting for the box to
    // empty with the lane FREE: from then on only jobs that finish inside
    // the drain horizon start (EASY backfill), so the isolated start is
    // never pushed back. Without a horizon this is the old `break`.
    let mut horizon_only = false;
    // The drain rule (issue 139 T5, narrowed by the isolation flip): only a
    // queued ISOLATED exclusive arms it. Once the walk passes one that could
    // not start, long Shared jobs queued BEHIND it stop starting — running
    // ones FINISH, never killed (forward-only) — so the box is ready when
    // the lane frees. The short-estimate backfill wave stays armed. A
    // lending exclusive (the default since the flip, including pre-flip
    // queued records) arms NO drain: it is co-tenant-tolerant and the lane
    // serializes anyway. Mirrored by [`drain_reason`] for the status render.
    let mut draining = false;
    let mut reserved = Needs::default();
    for job in running {
        reserved.cores += job.needs.cores;
        reserved.mem_gb += job.needs.mem_gb;
        reserved.gpu_mem_gb += job.needs.gpu_mem_gb;
    }
    let mut shared_seats = running
        .iter()
        .filter(|job| job.lane == Lane::Shared)
        .count();
    let mut gpu_serial_busy = running.iter().any(|job| job.gpu_serial);
    // Running counts include what this pass has already admitted, so a tenant
    // at 0 running cannot start its whole queue in one sweep.
    let mut running_per_tenant: BTreeMap<&str, usize> = BTreeMap::new();
    for job in running {
        if job.lane == Lane::Shared
            && let Some(tenant) = job.tenant.as_deref()
        {
            *running_per_tenant.entry(tenant).or_default() += 1;
        }
    }
    let mut queued_per_tenant: BTreeMap<&str, usize> = BTreeMap::new();
    // T7(a): the shortest tier among Shared jobs skipped for capacity above
    // the head that still hold a longer-tier head (see `holds_longer_head`).
    let mut waiting_shorter: Option<JobTier> = None;
    // T7(c): set once an Exclusive head was passed over for outside
    // contention — from then on only short, estimated Shared jobs start.
    let mut backfilling = false;
    for job in queue {
        match job.lane {
            Lane::Exclusive if backfilling => continue,
            Lane::Exclusive => {
                let held = !job.urgent
                    && waiting_shorter.is_some_and(|tier| tier < job_tier(job.est_secs));
                if lends(job) {
                    // The lending seat (the default since the flip; the old
                    // `--load-invariant` records included). Starts beside
                    // managed AND foreign co-tenants (owner 2026-12-18: a
                    // lending seat promises no timing, so a 1-core foreign
                    // process must not idle 25 cores): the ask must fit the
                    // cores left after the reserve and the live load, which
                    // already counts the foreign work.
                    if !held
                        && exclusive_seats < policy.max_exclusive_seats
                        && (!horizon_only || within_horizon(job, policy.drain_horizon_secs))
                        && cooled
                        && job.needs.cores
                            <= (capacity.cores - capacity.load1.unwrap_or(0.0).max(reserved.cores))
                                .max(0.0)
                    {
                        start.push(job.id.clone());
                        reserved.cores += job.needs.cores;
                        reserved.mem_gb += job.needs.mem_gb;
                        reserved.gpu_mem_gb += job.needs.gpu_mem_gb;
                        // The seat count includes this walk's admissions:
                        // the pre-walk count is stale the moment a seat
                        // admits, and the reserve releases to Shared.
                        lane_held = true;
                        exclusive_seats += 1;
                    }
                    // Continue the walk either way: Shared queued behind a
                    // lending exclusive keep flowing (the old `break` stalled
                    // lending behind a waiting seat).
                    continue;
                }
                // Isolated exclusive: the timing contract, UNCHANGED — the
                // box empty, foreign-quiet, cooled. Everything behind waits.
                if !held && running.is_empty() && start.is_empty() && quiet && cooled {
                    start.push(job.id.clone());
                    return start;
                }
                if !quiet && !held && in_foreign_grace(job, policy.now) {
                    continue;
                }
                draining = true;
                if !held
                    && policy.contention_blocked
                    && running.is_empty()
                    && start.is_empty()
                    && cooled
                {
                    backfilling = true;
                    continue;
                }
                // Issue 139: the lane is held by a lending exclusive
                // — this isolated exclusive is serialized-waiting, not
                // blocking: the Shared arm's drain gate stops the long
                // starts, so the walk continues for the short backfill wave
                // instead of `break`-ing lending shut (round-3 fix). With the
                // lane FREE, the old `break` stands: the head blocks the line.
                if lane_held {
                    continue;
                }
                // Lane free, box not empty: the drain. Jobs that finish
                // before the running set does still start (EASY backfill);
                // with no horizon the head blocks the line, as before.
                if policy.drain_horizon_secs.is_some() {
                    horizon_only = true;
                    continue;
                }
                break;
            }
            Lane::Shared if horizon_only && !within_horizon(job, policy.drain_horizon_secs) => {
                continue;
            }
            Lane::Shared
                if backfilling
                    && !job
                        .est_secs
                        .is_some_and(|secs| secs <= BACKFILL_MAX_EST_SECS) =>
            {
                continue;
            }
            // Issue 139 T5: a plain-exclusive head stops LONG Shared starts
            // (drain before the timing cell); short estimates still flow —
            // the T7(c) backfill wave is kept, never deleted.
            Lane::Shared
                if draining
                    && !job
                        .est_secs
                        .is_some_and(|secs| secs <= BACKFILL_MAX_EST_SECS)
                    && !within_horizon(job, policy.drain_horizon_secs) =>
            {
                continue;
            }
            Lane::Shared => {
                // Issue 139: the GPU-serial seat is busy — exactly one
                // gpu-serial job at a time; Shared CPU work is unaffected.
                if job.gpu_serial && gpu_serial_busy {
                    continue;
                }
                // Issue 139: the per-rig Shared-seat cap.
                if shared_seats >= policy.max_shared_seats {
                    continue;
                }
                let running_of = job
                    .tenant
                    .as_deref()
                    .and_then(|tenant| running_per_tenant.get(tenant).copied())
                    .unwrap_or(0);
                let ahead_of = job
                    .tenant
                    .as_deref()
                    .and_then(|tenant| queued_per_tenant.get(tenant).copied())
                    .unwrap_or(0);
                // Every Shared job of a tenant occupies a slot of its queued
                // share, started or not: the share bounds how far the
                // tenant's stream reaches ahead of everyone else's.
                if let Some(tenant) = job.tenant.as_deref() {
                    *queued_per_tenant.entry(tenant).or_default() += 1;
                }
                if !crate::tenant::within_quota(quotas, job.tenant.as_deref(), running_of, ahead_of)
                {
                    continue;
                }
                if fits(&job.needs, capacity, &reserved, lane_held) {
                    reserved.cores += job.needs.cores;
                    reserved.mem_gb += job.needs.mem_gb;
                    reserved.gpu_mem_gb += job.needs.gpu_mem_gb;
                    if let Some(tenant) = job.tenant.as_deref() {
                        *running_per_tenant.entry(tenant).or_default() += 1;
                    }
                    if job.gpu_serial {
                        gpu_serial_busy = true;
                    }
                    shared_seats += 1;
                    start.push(job.id.clone());
                } else if let Some(now) = policy.now
                    && holds_longer_head(job, now)
                {
                    let tier = job_tier(job.est_secs);
                    waiting_shorter = Some(waiting_shorter.map_or(tier, |held| held.min(tier)));
                }
            }
        }
    }
    start
}

/// Sprint!346, the starvation read the falsifier needed six hand-collected
/// datums to learn: with nothing managed running and the rig not quiet, the
/// Exclusive head cannot start (it needs quiet) and the backfill wave admits
/// only short, ESTIMATED Shared jobs — so everything above the cap, and
/// every un-estimated job, is unservable until the contenders leave. Pure,
/// informational: names the head and the starved count so `rig status`
/// carries the reason instead of a bare "not quiet". Mirrors the skip
/// predicate in [`admit_with`] exactly; changes there must land here too.
pub fn starvation_reason(queued: &[JobLine], running_jobs: usize, quiet: bool) -> Option<String> {
    if quiet || running_jobs > 0 {
        return None;
    }
    let head = queued.first()?;
    let mut isolated_ahead = false;
    let starved = queued
        .iter()
        .filter(|job| {
            if job.lane.as_deref() == Some("Exclusive") && job.isolated == Some(true) {
                isolated_ahead = true;
            }
            starves_while_not_quiet(job, isolated_ahead)
        })
        .count();
    (starved > 0).then(|| {
        format!(
            "{} queued job(s) above the {}m backfill cap cannot start while the box is not quiet (head {} {} waits on quiet)",
            starved,
            BACKFILL_MAX_EST_SECS / 60,
            short(&head.id),
            head.lane.as_deref().unwrap_or("?"),
        )
    })
}

/// Issue 139 T5, the drain read for `rig status`: names the queued isolated
/// exclusive the box is draining for and how many long Shared jobs behind
/// it are held. Pure, informational; mirrors the `draining` gate in
/// [`admit_with`] (the first isolated exclusive in queue order arms it, and
/// only Shared jobs above the backfill cap behind it are held). Silent when
/// nothing runs — the exclusive then starts on quiet, or
/// [`starvation_reason`] names why it cannot.
pub fn drain_reason(queued: &[JobLine], running_jobs: usize, quiet: bool) -> Option<String> {
    if running_jobs == 0 {
        return None;
    }
    let mut from_exclusive = queued.iter().skip_while(|job| {
        !(job.lane.as_deref() == Some("Exclusive") && job.isolated == Some(true))
    });
    let exclusive = from_exclusive.next()?;
    if !quiet {
        return Some(format!(
            "isolated exclusive {} waits for foreign contenders to leave; the queue keeps flowing for its first {} min, then the drain arms",
            short(&exclusive.id),
            ISOLATED_FOREIGN_GRACE_SECS / 60,
        ));
    }
    let held = from_exclusive
        .filter(|job| {
            job.lane.as_deref() == Some("Shared")
                && !job
                    .est_secs
                    .is_some_and(|secs| secs <= BACKFILL_MAX_EST_SECS)
        })
        .count();
    Some(format!(
        "drain: isolated exclusive {} waits for {running_jobs} running job(s) to finish; {held} long Shared job(s) behind it hold (estimates ending before the running set still backfill)",
        short(&exclusive.id),
    ))
}

/// Whether a queued job cannot start while its rig is not quiet and nothing
/// managed runs: an ISOLATED exclusive waits on quiet (a lending exclusive
/// needs foreign quiet too, but it never holds the queue, so it is not a
/// starvation read), and once an isolated exclusive is queued AHEAD, the
/// drain holds every shared job above the backfill cap behind it. The skip
/// predicate of [`admit_with`], shared by [`starvation_reason`] and the
/// boss's starved-queue rule. `isolated_ahead` is the walk state — true
/// once an isolated exclusive has been passed in queue order.
pub fn starves_while_not_quiet(job: &JobLine, isolated_ahead: bool) -> bool {
    (job.lane.as_deref() == Some("Exclusive") && job.isolated == Some(true))
        || (isolated_ahead
            && !job
                .est_secs
                .is_some_and(|secs| secs <= BACKFILL_MAX_EST_SECS))
}

/// Marks this process as the standalone agent-mail binary. Called once at
/// the top of `main`, before subcommand dispatch, so `rig exec`/`rig kick`
/// executors are covered too. Embedded hosts (rig_panel, fleet_web inside
/// a GUI) never call this — and can never spawn executors as a result
/// (issue 040: the ghost `zed rig exec`/`zed rig kick` spawner).
pub fn mark_standalone_process() {
    STANDALONE_PROCESS.set(()).ok();
}

/// Whether this process is the standalone agent-mail binary (marker set).
pub fn is_standalone() -> bool {
    STANDALONE_PROCESS.get().is_some()
}

static STANDALONE_PROCESS: std::sync::OnceLock<()> = std::sync::OnceLock::new();

/// Pure core of the guard — takes the flag so tests stay independent of
/// the process-global marker.
fn require_standalone_in(flag: &std::sync::OnceLock<()>) -> Result<()> {
    if flag.get().is_some() {
        Ok(())
    } else {
        anyhow::bail!("embedded host; job starting is left to standalone agent-mail")
    }
}

pub fn require_standalone() -> Result<()> {
    require_standalone_in(&STANDALONE_PROCESS)
}

/// sprint!326 T7(b) — what `kicker.pid` says about the kicker, pure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KickerState {
    /// No pid file (or unreadable): spawn one, nothing to report.
    Absent,
    /// A live process that heartbeated within [`KICKER_STALE`].
    Live,
    /// The file names a dead process, or has not been rewritten within
    /// [`KICKER_STALE`] (hung kicker, or a PID Windows reused).
    Stale(&'static str),
}

/// `alive` = `None` when there is no readable pid; `age` = the pid file's
/// mtime age (`None` when unreadable — treated as fresh, the pre-T7 rule).
pub fn kicker_state(alive: Option<bool>, age: Option<Duration>) -> KickerState {
    match alive {
        None => KickerState::Absent,
        Some(false) => KickerState::Stale("the pid is dead"),
        Some(true) if age.is_some_and(|age| age >= KICKER_STALE) => {
            KickerState::Stale("no heartbeat within KICKER_STALE (hung, or a reused pid)")
        }
        Some(true) => KickerState::Live,
    }
}

impl Mailroom {
    fn jobs_dir(&self, sub: &str) -> PathBuf {
        self.home().join("jobs").join(sub)
    }

    /// Queues `spec` on this rig (refused where the rig takes no jobs) and
    /// starts whatever can run now.
    pub fn enqueue_job(&self, spec: &JobSpec) -> Result<()> {
        validate_name(&spec.id)?;
        // A spec can arrive over SSH (`rig enqueue`) from any build: the
        // tenant is validated here too, so a malformed one is refused at the
        // queue door instead of entering admission.
        if let Some(tenant) = &spec.tenant {
            crate::tenant::validate(tenant)?;
            // Arms the per-tenant census's `done/` scan (see `job_summary`):
            // a rig no tenant ever touched never pays for it.
            if !self.jobs_dir(TENANTS_SEEN).exists() {
                fs::write(self.jobs_dir(TENANTS_SEEN), b"\n").ok();
            }
        }
        let rigs = self.rigs()?;
        if rigs
            .rigs
            .get(&rigs.self_rig)
            .is_some_and(|rig| !rig.accepts_jobs)
        {
            bail!("rig {} takes no jobs", rigs.self_rig);
        }
        anyhow::ensure!(!spec.argv.is_empty(), "empty command");
        // Issue 095: the same door for `rig enqueue` payloads. The sibling cap
        // is deliberately NOT re-applied here — `--allow-big-mirror` is a
        // submit-side decision that does not travel on the wire.
        if let Some(mirror) = &spec.mirror {
            mirror::validate(spec.worktree.as_deref(), mirror, true)
                .context("refusing the job: malformed --mirror")?;
        }
        // The same door for the sprint!320 residual: a payload that reached
        // this rig from a submitter without the check is still refused here.
        if let Some(refusal) =
            dead_relative_cd_refusal(&spec.argv, spec.worktree.as_deref(), spec.mirror.as_deref())
        {
            bail!("refusing the job: {refusal}");
        }
        // sprint!326 T9's door: a spec built by an older submitter can still
        // carry the shell-split shapes — refuse at the queue like at submit.
        if let Some(refusal) = shell_operator_refusal(&spec.argv) {
            bail!("refusing the job: {refusal}");
        }
        // sprint!326 T10's door: an exclusive spec with nobody notified is
        // refused here too, so a pre-T10 submitter cannot orphan a run by
        // enqueueing straight onto the rig. Verify runs keep the pass: the
        // measured cell lands in the orchestrator's verify ledger either way.
        anyhow::ensure!(
            !(spec.lane == Lane::Exclusive && spec.notify.is_none() && spec.verify.is_none()),
            "refusing the job: an --exclusive spec with no notify runs to completion with \
             nobody mailed — if the log purges, the result is unrecoverable (sprint!326 T10). \
             Resubmit with --notify name@rig"
        );
        let queue = self.jobs_dir("queue");
        fs::create_dir_all(&queue)?;
        write_json(&queue.join(format!("{}.json", spec.id)), spec)?;
        self.schedule_jobs()?;
        Ok(())
    }

    /// Reaps jobs whose executor died, then starts what fits. STARTING is
    /// allowed only in the standalone binary — embedded hosts (the rig panel
    /// inside Zed) must call [`Self::reap_jobs_only`]: their `current_exe()`
    /// is the host binary, and every started job would fork a ghost of it
    /// (issue 040).
    pub fn schedule_jobs(&self) -> Result<Vec<String>> {
        self.schedule_jobs_inner(true, true)
    }

    /// The status-poller's sweep for embedded hosts: the same lock,
    /// stranded-claim recovery, and dead-executor reaping as
    /// [`Self::schedule_jobs`], but never starts a queued job. Starting
    /// stays with the standalone binary (`rig run`, the kicker, the
    /// watchdog, and `agent-mail rig probe`).
    pub fn reap_jobs_only(&self) -> Result<Vec<String>> {
        self.schedule_jobs_inner(false, false)
    }

    /// A `.starting` marker is a claim between `spawn_executor`'s rename and
    /// the executor's first read — normally milliseconds. A claim that
    /// outlives the grace window is stranded (spawn failed, executor died
    /// pre-read, kicker died between the two steps): requeue it so admission
    /// retries the job instead of losing it silently.
    ///
    /// Recovery is age-only. The claim file itself is the single-run lock —
    /// requeueing renames it away, so a stalled holder's later
    /// `execute_job` read fails harmlessly and a job can never run twice —
    /// which makes a liveness check unnecessary here and unsafe to trust:
    /// a substring `holder_alive` match also fires for stale processes
    /// merely carrying `rig exec <id>` in their argv (a `zed rig exec <id>`
    /// helper hung for a day held four claims while reporting "held"), so
    /// honoring holds past the grace window deadlocks recovery forever.
    fn recover_stranded_starting(&self, running_dir: &Path) -> usize {
        let Ok(entries) = fs::read_dir(running_dir) else {
            return 0;
        };
        let mut recovered = 0;
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let Some(id) = name.strip_suffix(".starting") else {
                continue;
            };
            if validate_name(id).is_err() {
                continue;
            }
            let past_grace = fs::metadata(&path)
                .and_then(|metadata| metadata.modified())
                .ok()
                .and_then(|modified| modified.elapsed().ok())
                .is_some_and(|age| age >= STARTING_GRACE);
            if !past_grace {
                continue;
            }
            let queued = self.jobs_dir("queue").join(format!("{id}.json"));
            if queued.exists() || read_json::<JobSpec>(&path).is_none() {
                // The queue already holds this id (a resubmit raced the
                // claim) or the marker is unreadable debris — drop it.
                fs::remove_file(&path).ok();
            } else {
                fs::rename(&path, &queued).ok();
            }
            recovered += 1;
        }
        recovered
    }

    fn schedule_jobs_inner(&self, may_spawn_kicker: bool, may_start: bool) -> Result<Vec<String>> {
        let queue_dir = self.jobs_dir("queue");
        if !queue_dir.exists() && !self.jobs_dir("running").exists() {
            return Ok(Vec::new());
        }
        fs::create_dir_all(self.jobs_dir("running"))?;
        let Some(_lock) = FileLock::acquire(&self.home().join("jobs").join("schedule.lock")) else {
            return Ok(Vec::new());
        };
        self.recover_stranded_starting(&self.jobs_dir("running"));
        let mut running = Vec::new();
        for path in json_files(&self.jobs_dir("running")) {
            let Some(record) = read_json::<JobRecord>(&path) else {
                continue;
            };
            if crate::process_alive(record.executor_pid) {
                running.push(record.spec);
                continue;
            }
            // sprint!087 F1: the executor died but its child's process group
            // still runs — the rig is not empty. Reaping here used to free
            // the reservation while the orphaned work kept going, so the next
            // admission started jobs beside a still-running exclusive cell.
            // Hold it until the group is gone; a cancel nobody else can now
            // serve (the executor read the cancel file) is served here.
            if let Some(child) = record.child_pid.filter(|child| group_alive(*child)) {
                let cancel = self
                    .jobs_dir("running")
                    .join(format!("{}.cancel", record.spec.id));
                if cancel.exists() {
                    kill_tree(child);
                    fs::remove_file(&cancel).ok();
                    self.finish(record, "cancelled", None, &path);
                } else {
                    running.push(record.spec);
                }
                continue;
            }
            // Issue 084: a cancel requested after the executor and every
            // child are already gone still deserves its truthful outcome -
            // the 1a6a9194 zombie arc wrote four markers nothing could
            // consume. Serve it here instead of leaving the marker orphaned
            // in running/ while the record reaps executor-died.
            let cancel = self
                .jobs_dir("running")
                .join(format!("{}.cancel", record.spec.id));
            if cancel.exists() {
                fs::remove_file(&cancel).ok();
                self.finish(record, "cancelled", None, &path);
                continue;
            }
            self.finish(record, "executor-died", None, &path);
        }
        // sprint!087 F1: a claimed job (`.starting`, between the claim and its
        // executor writing the record) is already running for admission — the
        // exclusive job that just left the queue reserves the rig from the
        // claim on, so a scheduler pass inside that window (a status probe, the
        // kicker) cannot start the shared jobs queued behind it.
        running.extend(starting_claims(&self.jobs_dir("running")));
        if !may_start {
            return Ok(Vec::new());
        }
        let mut queue: Vec<JobSpec> = json_files(&queue_dir)
            .iter()
            .filter_map(|path| read_json(path))
            .collect();
        // Submission order (UUIDv7 names) is only the tiebreak: admission
        // follows the tiered order (urgent, tier, shortest estimate), with the
        // per-tenant waiting-age rank inside each tier (issue 088).
        sort_queue(&mut queue);
        if queue.is_empty() {
            return Ok(Vec::new());
        }
        // A rig without a readable rigs.json has no quota rows: today's
        // behavior, not a scheduler that refuses to run.
        let quotas: crate::tenant::TenantQuotas = self
            .rigs()
            .ok()
            .and_then(|rigs| rigs.rigs.get(&rigs.self_rig).cloned())
            .map(|rig| rig.tenant_quotas)
            .unwrap_or_default();
        let needs_quiet = queue
            .iter()
            .find(|job| job.lane == Lane::Exclusive)
            .is_some();
        // One contention read serves both signals: `quiet` (the Exclusive
        // head may start) and T7(c)'s `contention_blocked` (it may not, for a
        // reason outside the queue).
        //
        // Issue 139: the read EXCLUDES the running managed trees (their
        // recorded roots) when any exist, so a load-invariant exclusive's
        // start test is FOREIGN-quiet only — managed Shared co-tenants are
        // the lending, not contention. With nothing managed running this is
        // byte-identical to the old `contention(&[], &[])`; a plain
        // Exclusive still requires `running.is_empty()` in `admit_with`, so
        // its semantics are unchanged.
        let quiet = if needs_quiet {
            let mut roots: Vec<u32> = Vec::new();
            for path in json_files(&self.jobs_dir("running")) {
                if let Some(record) = read_json::<JobRecord>(&path) {
                    roots.push(record.executor_pid);
                    roots.extend(record.child_pid);
                }
            }
            rig::contention(&roots, &[]).quiet()
        } else {
            false
        };
        let cooled = fs::metadata(self.jobs_dir("last_exclusive_end"))
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_none_or(|age| age >= EXCLUSIVE_COOLDOWN);
        let capacity = Capacity {
            cores: std::thread::available_parallelism().map_or(1.0, |cores| cores.get() as f64),
            load1: rig::load_average(),
            mem_free_gb: rig::memory_free_gb(),
            // Issue 079: macOS falls back to unified-memory free — a
            // `--gpu-mem` ask must not queue forever against `None`.
            gpu_free_gb: rig::gpu_free_gb(),
        };
        let contention_blocked = needs_quiet && running.is_empty() && !quiet;
        let policy = AdmitPolicy {
            contention_blocked,
            now: Some(chrono::Utc::now()),
            max_shared_seats: self.max_shared_seats(),
            max_exclusive_seats: self.max_exclusive_seats(),
            drain_horizon_secs: self.drain_horizon_secs(&running),
        };
        let start = admit_with(&queue, &running, &capacity, quiet, cooled, &quotas, &policy);
        for id in &start {
            self.spawn_executor(id)?;
        }
        if may_spawn_kicker && start.len() < queue.len() {
            // Jobs left waiting (rig busy, not quiet, cooling down): keep one
            // short-lived kicker re-checking until the queue drains, so a
            // waiting job starts within ~20 s of becoming admissible.
            self.ensure_kicker()?;
        }
        Ok(start)
    }

    // agent-mail is a runtime-free std binary; the smol-preferring lint targets async gpui code.
    #[allow(clippy::disallowed_methods)]
    fn ensure_kicker(&self) -> Result<()> {
        let pid_path = self.home().join("jobs").join("kicker.pid");
        let pid = fs::read_to_string(&pid_path)
            .ok()
            .and_then(|pid| pid.trim().parse::<u32>().ok());
        let age = fs::metadata(&pid_path)
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok());
        let state = kicker_state(pid.map(crate::process_alive), age);
        if state == KickerState::Live {
            return Ok(());
        }
        if let KickerState::Stale(reason) = state {
            // sprint!326 T7(b): the kicker died (or hung, or its PID was
            // reused) without cleaning up — never silent: one line per
            // replacement in the jobs log, read by `rig log`/humans.
            let logs = self.jobs_dir("logs");
            fs::create_dir_all(&logs).ok();
            if let Ok(mut log) = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(logs.join("kicker.respawn.log"))
            {
                use std::io::Write as _;
                writeln!(log, "{} replacing kicker pid {pid:?}: {reason}", now()).ok();
            }
            if cfg!(windows) {
                // A hung instance of the fixed-name task would swallow the
                // /run below (MultipleInstancesPolicy IgnoreNew).
                crate::command("schtasks")
                    .args(["/End", "/tn", "agent-mail-kicker"])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .ok();
            }
        }
        self.spawn_detached(&["rig", "kick"], "kicker")
    }

    /// Body of the kicker: re-run the scheduler until nothing is queued.
    /// This rig's Shared-seat cap (issue 139): its `rigs.json` row, or
    /// [`DEFAULT_MAX_SHARED_SEATS`] when unset.
    fn max_shared_seats(&self) -> usize {
        self.rigs()
            .ok()
            .and_then(|rigs| rigs.rigs.get(&rigs.self_rig).cloned())
            .and_then(|rig| rig.max_shared_seats)
            .unwrap_or(DEFAULT_MAX_SHARED_SEATS)
    }

    /// This rig's lending-exclusive cap: its `rigs.json` row, or
    /// [`DEFAULT_MAX_EXCLUSIVE_SEATS`] when unset.
    fn max_exclusive_seats(&self) -> usize {
        self.rigs()
            .ok()
            .and_then(|rigs| rigs.rigs.get(&rigs.self_rig).cloned())
            .and_then(|rig| rig.max_exclusive_seats)
            .unwrap_or(DEFAULT_MAX_EXCLUSIVE_SEATS)
    }

    /// The live [`drain_horizon`]: each running record's estimate against
    /// its `started_at`; a claim with no record yet (`.starting`) counts
    /// its full estimate.
    fn drain_horizon_secs(&self, running: &[JobSpec]) -> Option<u64> {
        let now = chrono::Utc::now();
        let mut elapsed_by_id: BTreeMap<String, u64> = BTreeMap::new();
        for path in json_files(&self.jobs_dir("running")) {
            let Some(record) = read_json::<JobRecord>(&path) else {
                continue;
            };
            let elapsed = chrono::DateTime::parse_from_rfc3339(&record.started_at)
                .ok()
                .map(|started| now.signed_duration_since(started.with_timezone(&chrono::Utc)))
                .and_then(|elapsed| u64::try_from(elapsed.num_seconds()).ok())
                .unwrap_or(0);
            elapsed_by_id.insert(record.spec.id, elapsed);
        }
        drain_horizon(running.iter().map(|job| {
            (
                job.est_secs,
                elapsed_by_id.get(&job.id).copied().unwrap_or(0),
            )
        }))
    }

    pub fn kick_until_drained(&self) -> Result<()> {
        let pid_path = self.home().join("jobs").join("kicker.pid");
        fs::write(&pid_path, std::process::id().to_string())?;
        loop {
            std::thread::sleep(KICK_EVERY);
            let still_ours = fs::read_to_string(&pid_path)
                .is_ok_and(|pid| pid.trim() == std::process::id().to_string());
            if !still_ours || json_files(&self.jobs_dir("queue")).is_empty() {
                break;
            }
            // Remove our pid first so the scheduler's own ensure_kicker call
            // does not see a live kicker and skip; we re-register right after.
            fs::remove_file(&pid_path).ok();
            if let Err(error) = self.schedule_jobs_inner(false, true) {
                eprintln!("agent-mail kicker: scheduling failed: {error:#}");
            }
            fs::write(&pid_path, std::process::id().to_string())?;
        }
        if fs::read_to_string(&pid_path)
            .is_ok_and(|pid| pid.trim() == std::process::id().to_string())
        {
            fs::remove_file(&pid_path).ok();
        }
        Ok(())
    }

    fn spawn_executor(&self, id: &str) -> Result<()> {
        // Claim before spawning so a second scheduler never starts it twice.
        let queued = self.jobs_dir("queue").join(format!("{id}.json"));
        let starting = self.jobs_dir("running").join(format!("{id}.starting"));
        fs::rename(&queued, &starting)?;
        if let Err(error) = self.spawn_detached(&["rig", "exec", id], id) {
            // Roll the claim back so the job returns to admission instead of
            // stranding in `.starting` — a marker no executor consumed is
            // invisible to the reaper, to `rig status`, and to `rig cancel`.
            // A failed rollback is fine: the recovery sweep below requeues it.
            // (issue 158, macOS: this error is the ExecutorViaDriver signal —
            // the spawn went through launchd's driver instead and the rollback
            // hands the job back to the admission the driver's own kick
            // drains; the kickstart already succeeded, so the job starts
            // within one driver pass.)
            fs::rename(&starting, &queued).ok();
            if error.is::<ExecutorViaDriver>() {
                executor_driver::kickstart(
                    &executor_driver::session_domain()?,
                    executor_driver::IfRunning::Keep,
                )?;
                return Ok(());
            }
            return Err(error);
        }
        Ok(())
    }

    /// Starts `agent-mail <args>` outside this process's lifetime.
    // agent-mail is a runtime-free std binary; the smol-preferring lint targets async gpui code.
    #[allow(clippy::disallowed_methods)]
    fn spawn_detached(&self, args: &[&str], label: &str) -> Result<()> {
        // The one gate every launch passes through (executors AND kickers):
        // an embedded host must never fork itself. Issue 040's ghost
        // `zed rig exec <id>` / `zed rig kick` spawner came from exactly this
        // call resolving `current_exe()` to the Zed binary inside the GUI.
        if let Err(error) = require_standalone() {
            anyhow::bail!("{error}; refusing to spawn `{label}`");
        }
        let binary = std::env::current_exe()?;
        let logs = self.jobs_dir("logs");
        fs::create_dir_all(&logs)?;
        if cfg!(windows) {
            // Processes started from an sshd session die with it on the 4090;
            // a one-shot scheduled task outlives the session. The XML shape
            // (issue 069) gives the task a trigger window with
            // DeleteExpiredTaskAfter, so the scheduler removes the
            // registration itself once the window closes. The /run below
            // starts the work immediately; the trigger is the safety net (a
            // stray re-fire of `rig exec <id>` on a job that already started
            // is a no-op — its `.starting` claim file is gone), and
            // StartBoundary stays beyond the run so the /run instance is
            // never doubled.
            let now = chrono::Utc::now();
            // The trigger window is the START safety net only
            // (exec_end_boundary): it never bounds the running instance, so a
            // finished job's registration lingers at most 30 minutes while
            // the PT72H ExecutionTimeLimit — a separate setting — governs the
            // run. `rig kick` loops until the queue drains (it is re-armed by
            // the next scheduler pass if the boundary ever catches it — the
            // task name is fixed, so each spawn overwrites the one entry).
            let end_boundary = match args.get(1) {
                Some(&"kick") => now + chrono::Duration::hours(8),
                _ => now + exec_end_boundary(),
            };
            let task = windows_task::OneShotTask {
                action: format!("\"{}\"", binary.display()),
                arguments: args.join(" "),
                start_boundary: now + chrono::Duration::minutes(5),
                end_boundary,
            };
            windows_task::create_task(&format!("agent-mail-{label}"), &task.xml())?;
            crate::command("schtasks")
                .args(["/run", "/tn", &format!("agent-mail-{label}")])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()?;
            return Ok(());
        }
        let log = fs::File::create(logs.join(format!("{label}.executor.log")))?;
        // Issue 158 (macOS): a scheduler born from an ended ssh login passes
        // its lost local-network context to every plain child, and the job
        // then cannot reach the boxes it was booked against (nehelper: no
        // bundle ID for com.apple.sshd-session). Both detached shapes — the
        // kicker and the per-job executor — therefore run in launchd's
        // context instead (`session_domain`): ensure the driver plist, then
        // kickstart it. For `rig exec` the just-made claim is rolled back
        // first so the launchd-context kicker admits the job itself through
        // the normal admission path (a fresh `.starting` marker would strand
        // it for STARTING_GRACE); a failed kickstart rolls back and surfaces
        // the error exactly like a failed spawn did. Windows keeps the
        // schtasks arm above; Linux keeps the direct spawn (the
        // responsible-process loss is a macOS privacy behavior). The driver
        // itself spawns directly: it is already in that context, and a
        // hand-off from there restarts the driver forever.
        #[cfg(target_os = "macos")]
        if args.first().is_some_and(|arg| *arg == "rig")
            && !executor_driver::in_driver_context(
                std::env::var("XPC_SERVICE_NAME").ok().as_deref(),
            )
        {
            drop(log);
            let home = std::env::var("HOME").context("HOME unset")?;
            let domain = executor_driver::session_domain()?;
            executor_driver::ensure_installed(&binary, &home, &domain)?;
            if args.get(1) == Some(&"exec") {
                // The caller owns the claim rollback (spawn_executor).
                return Err(ExecutorViaDriver {
                    id: args.get(2).map(|id| (*id).to_string()),
                }
                .into());
            }
            return executor_driver::kickstart(&domain, executor_driver::IfRunning::Replace);
        }
        #[cfg(not(target_os = "macos"))]
        let _ = &log;
        let mut command = crate::command(binary);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt as _;
            command.process_group(0);
        }
        // A job booked without `--cwd` inherits this directory. Under launchd
        // that is `/`, where a relative path breaks and nothing can be written.
        if let Some(home) = std::env::var_os("HOME") {
            command.current_dir(home);
        }
        command.spawn().context("starting a detached agent-mail")?;
        Ok(())
    }

    /// The detached executor: runs one claimed job to the end.
    // agent-mail is a runtime-free std binary; the smol-preferring lint targets async gpui code.
    #[allow(clippy::disallowed_methods)]
    pub fn execute_job(&self, id: &str) -> Result<()> {
        use std::io::Write as _;
        validate_name(id)?;
        let running_dir = self.jobs_dir("running");
        let starting = running_dir.join(format!("{id}.starting"));
        let record_path = running_dir.join(format!("{id}.json"));
        let mut spec: JobSpec = read_json(&starting).context("job is not waiting to start")?;
        // Isolation flip: the queued→running transition STAMPS the contract.
        // A pre-flip record (`isolated: None`) was admitted as lending (the
        // queued decode); without this stamp its running record would decode
        // isolated (`lends_running` grandfathers None) and re-freeze the box
        // behind a job the scheduler just admitted co-tenants beside. Once
        // stamped, every later decode — admit guard, co-tenant sampling, end
        // mail — agrees with the seat it was admitted under.
        if spec.isolated.is_none() {
            spec.isolated = Some(!lends(&spec));
        }
        let mut record = JobRecord {
            spec,
            executor_pid: std::process::id(),
            child_pid: None,
            started_at: now(),
            ended_at: None,
            outcome: None,
            exit_code: None,
            poisoned: Vec::new(),
            cancel_actor: None,
            poison_last_seen: None,
            poison_first_at: None,
            decide_kept: false,
            poison_blips: Vec::new(),
            poison_tolerated: Vec::new(),
            vm_exempt: Vec::new(),
            vm_shared: Vec::new(),
            misclassification_hint: None,
            co_tenants_peak: None,
            environment: None,
            measured: None,
            verify_outcome: None,
            launcher: rig::launch_context(),
        };
        // sprint!087 F1: the record lands BEFORE the claim is released — the
        // claim-to-record gap used to span the environment capture below
        // (a `rustc --version` spawn + a full process-table probe), a window
        // in which no file said the rig was taken and a scheduler pass could
        // admit shared work beside a starting exclusive job.
        write_json(&record_path, &record)?;
        fs::remove_file(&starting).ok();
        let rig_name = self.rigs().map(|rigs| rigs.self_rig).unwrap_or_default();
        // Issue 139: declared-ask thread caps — computed once, logged, and
        // recorded with the run's provenance.
        let thread_caps = thread_caps_for(&record.spec);
        let mut environment = RunEnvironment::capture(
            &rig_name,
            record.spec.worktree.as_deref(),
            record
                .spec
                .verify
                .as_ref()
                .map(|verify| verify.manifest_blake3.as_str()),
        );
        environment.thread_caps = thread_caps.clone();
        // Clean-environment evidence (issue 056): a timed cell that did not
        // start QUIET is suspect however its numbers turn out. Own pid is
        // excluded — the executor itself is not a contender.
        environment.quiet_at_start = Some(rig::contention(&[std::process::id()], &[]).quiet());
        record.environment = Some(environment);
        write_json(&record_path, &record)?;
        self.job_mail_kind(
            NoticeKind::Progress,
            &record.spec,
            format!(
                "job {} STARTED on {rig_name} ({:?} lane){}{}: {}",
                short(id),
                record.spec.lane,
                crate::tenant::note(record.spec.tenant.as_deref()),
                record
                    .spec
                    .moved_from
                    .as_deref()
                    .map_or_else(String::new, |from| format!(", re-homed from {from}")),
                record.spec.title
            ),
        );

        let (cwd, checkout) = match self.prepare_worktree(&record.spec) {
            Ok(prepared) => prepared,
            Err(error) => {
                let log_path = self.jobs_dir("logs").join(format!("{id}.log"));
                fs::write(&log_path, format!("worktree setup failed: {error:#}\n")).ok();
                self.finish(record, "failed", None, &record_path);
                return Ok(());
            }
        };
        // sprint!326 T3: the wrong-tree sentinel. The job runs only where
        // every staged tree proves it sits at its spec row's revision — and
        // a tree that cannot prove it fails the job LOUDLY, naming both
        // shas, never mailing green over a foreign tree.
        let mut tree_lines: Vec<String> = Vec::new();
        if let (Some(checkout), Some(worktree)) = (&checkout, record.spec.worktree.as_deref()) {
            let verified = mirror::Target::parse(worktree)
                .context("--worktree needs repo@sha")
                .and_then(|primary| checkout.verify(&primary));
            match verified {
                Ok(lines) => tree_lines = lines,
                Err(error) => {
                    let log_path = self.jobs_dir("logs").join(format!("{id}.log"));
                    fs::write(&log_path, format!("wrong-tree sentinel: {error:#}\n")).ok();
                    self.cleanup_worktree(Some(checkout));
                    self.finish(record, "failed", None, &record_path);
                    return Ok(());
                }
            }
        }
        let log_path = self.jobs_dir("logs").join(format!("{id}.log"));
        let mut log = fs::File::create(&log_path)?;
        // The executor's own handle: the other goes to the child (moved by
        // the stdout/stderr wiring below).
        let mut log_write = log.try_clone()?;
        let mut command = shell_command(&record.spec.argv);
        // Issue 066: a red run carries its own box state — the effective
        // open-file limit is the first log line, raised before the child
        // spawns (the child inherits the executor's already-raised limit).
        {
            use std::io::Write;
            let raised = raise_nofile();
            let _ = writeln!(
                log,
                "# nofile: {}",
                match raised {
                    Some((before, now)) => format!("{before} -> {now}"),
                    None => "unchanged".to_string(),
                }
            );
            // Issue 093: the run context is the log's first line because a
            // contract violation (`cd <repo>` inside a worktree whose root IS
            // the repo tree) died opaquely — the log named neither the cwd nor
            // the worktree, and the worktree is gone by the time anyone reads.
            let _ = writeln!(log, "# cwd: {}", effective_cwd(cwd.as_deref()));
            // sprint!326 T3: the trees this run is vouched for, proven by
            // the sentinel — the adjudicator reads the shas from the log
            // even after the worktrees are gone.
            for line in &tree_lines {
                let _ = writeln!(log, "# tree: {line}");
            }
            // Issue 139: the injected thread caps, in the log header where
            // every red-run adjudicator reads the box state.
            if let Some(caps) = &thread_caps {
                let rendered = caps
                    .iter()
                    .map(|(var, value)| format!("{var}={value}"))
                    .collect::<Vec<_>>()
                    .join(" ");
                let _ = writeln!(log, "# thread-caps: {rendered}");
            }
            if let Some(checkout) = &checkout {
                let _ = writeln!(
                    log,
                    "# worktree: {} (repo {} @ {})",
                    checkout.path.display(),
                    checkout.repo.display(),
                    record
                        .spec
                        .worktree
                        .as_deref()
                        .and_then(|target| target.split_once('@'))
                        .map(|(_, sha)| sha)
                        .unwrap_or_default(),
                );
                // A mirror is a different shape (cwd = the root, `cd <repo>`
                // from there); the log says so before the worktrees are gone.
                if let Some(root) = &checkout.root {
                    let _ = writeln!(
                        log,
                        "# mirror: {} ({} sibling(s); cwd is this root — `cd <repo>` from here)",
                        root.display(),
                        checkout.siblings.len(),
                    );
                    for (target, worktree) in &checkout.siblings {
                        let _ = writeln!(
                            log,
                            "# mirror sibling: {} (repo {} @ {})",
                            worktree.path.display(),
                            worktree.repo.display(),
                            target.sha
                        );
                    }
                    let _ = writeln!(log, "# mirror targets: {}", checkout.target_dirs_env());
                }
            }
        }
        command
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log);
        if let Some(cwd) = &cwd {
            command.current_dir(cwd);
        }
        if let Some(checkout) = &checkout {
            command.env("CARGO_TARGET_DIR", checkout.target_dir());
            if let Some(root) = &checkout.root {
                command.env("AGENT_MAIL_MIRROR_ROOT", root);
                command.env("AGENT_MAIL_MIRROR_TARGETS", checkout.target_dirs_env());
            }
        }
        // Issue 139: inject BEFORE spec.env so a submitter-set var wins.
        if let Some(caps) = &thread_caps {
            for (var, value) in caps {
                command.env(var, value);
            }
        }
        command.envs(&record.spec.env);
        if let Some(path) = job_path(
            std::env::var_os("PATH").as_deref(),
            cfg!(target_os = "macos"),
        ) {
            command.env("PATH", path);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt as _;
            command.process_group(0);
        }
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                let mut line = match record.spec.argv.first() {
                    Some(program) => format!("could not start `{program}`: {error}\n"),
                    None => format!("could not start: {error}\n"),
                };
                if let Some(reason) = spawn_failure_reason(&record.spec.argv) {
                    // sprint!463 T3: the terminal FAILED mail's log tail
                    // then carries the class, not a bare ENOENT.
                    line.push_str(&format!("# class: {reason}\n"));
                } else if error.kind() == std::io::ErrorKind::NotFound {
                    // Issue 1284: the bare io error never named the program;
                    // the tail now names it and the not-found class.
                    line.push_str("# class: program not found on PATH or at its recorded path\n");
                }
                fs::write(&log_path, line).ok();
                self.cleanup_worktree(checkout.as_ref());
                self.finish(record, "failed", None, &record_path);
                return Ok(());
            }
        };
        record.child_pid = Some(child.id());
        // Issue 039: a job that declared `vm` scopes its poison exemption by
        // pid — VM-infrastructure pids existing BEFORE start are shared or
        // foreign (the vm_shared bucket), pids born after start are the
        // job's own (vm_exempt). No class or blind table = no exemption.
        // sprint!054: EVERY exclusive job now carries the policy's own-window
        // (its start ± the discriminator) so the job's own Docker Desktop VM
        // is classified by lstart correlation instead of stamping POISONED ×N
        // on an otherwise quiet window; a pre-existing VM (lstart before the
        // window) still reads shared/foreign, and the no-vocabulary/no-clock
        // posture poisons exactly as before (fail-closed).
        let own_window = chrono::DateTime::parse_from_rfc3339(&record.started_at)
            .ok()
            .map(|at| {
                let unix = at.timestamp();
                (unix, unix + 120)
            });
        let vm_policy = if record.spec.needs.caps.iter().any(|cap| cap == "vm") {
            let vocabulary = rig::vocabulary_dir()
                .map(|dir| rig::Vocabulary::load(&dir))
                .and_then(|loaded| loaded.ok());
            let start_pids = vocabulary.and_then(|vocabulary| vocabulary.vm_infrastructure_pids());
            Some(VmPolicy {
                start_pids: start_pids
                    .map(|pids| pids.into_iter().collect())
                    .unwrap_or_default(),
                own_window,
            })
        } else {
            Some(VmPolicy {
                start_pids: Default::default(),
                own_window,
            })
        };
        write_json(&record_path, &record)?;

        let started = Instant::now();
        let timeout = record.spec.timeout_secs.map(Duration::from_secs);
        let cancel_path = running_dir.join(format!("{id}.cancel"));
        let mut last_probe = Instant::now();
        // Unix only: the Windows process table costs ~300 ms a read.
        let memory_limit_gb = cfg!(unix)
            .then(rig::memory_total_gb)
            .flatten()
            .map(|total_gb| memory_kill_limit_gb(record.spec.needs.mem_gb, total_gb));
        let mut last_memory_probe = Instant::now();
        // Issue 139 T8: job-tree CPU samples for the mis-classification
        // hint, taken on the poison cadence while the hint is unset.
        let samples_cpu = record.spec.lane == Lane::Exclusive || record.spec.gpu_serial;
        let mut last_cpu_sample = Instant::now();
        let mut cpu_pct_sum = 0.0;
        let mut cpu_samples = 0u32;
        // sprint!326 T5: why the runner itself is cancelling — a verified-
        // foreign first sight cancels immediately; a notified agent's decide
        // window expiring without a keep cancels at the window's end.
        let mut auto_cancel: Option<&'static str> = None;
        let mut outcome = loop {
            if let Some(status) = child.try_wait()? {
                break match status.success() {
                    true => ("done", status.code()),
                    false => ("failed", status.code()),
                };
            }
            // sprint!326 T5: the notified agent's keep answer — checked on
            // the poison cadence, the only clock the decide window runs on.
            if !record.decide_kept
                && record.poison_first_at.is_some()
                && running_dir.join(format!("{id}.keep")).exists()
            {
                record.decide_kept = true;
                write_json(&record_path, &record)?;
            }
            if cancel_path.exists() || auto_cancel.is_some() {
                // sprint!326 T5: a cancelled STARTED job must not leave its
                // payload behind on Windows — the scheduled task that
                // spawned this executor ends with the tree it owns (the
                // double-run class), beside the process-group kill.
                end_windows_task(id);
                kill_tree(child.id());
                child.wait().ok();
                fs::remove_file(&cancel_path).ok();
                if let Some(reason) = auto_cancel {
                    // sprint!463 T1: a poison-policy cancel is runner-side;
                    // the record names the policy and the reason, never a
                    // bare `cancelled`.
                    record.cancel_actor =
                        Some(self.cancel_actor(&format!("runner: poison policy — {reason}")));
                    let _ = writeln!(log_write, "# auto-cancel: {reason} (sprint!326 T5)");
                    self.job_mail_kind(
                        NoticeKind::Progress,
                        &record.spec,
                        format!(
                            "job {} AUTO-CANCELLED on {rig_name}: {reason} — results suspect",
                            short(id)
                        ),
                    );
                }
                break ("cancelled", None);
            }
            if timeout.is_some_and(|limit| started.elapsed() > limit) {
                kill_tree(child.id());
                child.wait().ok();
                break ("timeout", None);
            }
            if let Some(limit_gb) = memory_limit_gb
                && last_memory_probe.elapsed() >= MEMORY_PROBE_EVERY
            {
                last_memory_probe = Instant::now();
                if let Some(rss_gb) = rig::tree_rss_gb(child.id())
                    && rss_gb > limit_gb
                {
                    // No grace: at this size five seconds of SIGTERM can be
                    // the difference between a dead job and a dead rig.
                    shell::kill_tree_after(child.id(), Duration::ZERO);
                    child.wait().ok();
                    writeln!(
                        log_write,
                        "# class: memory guard - the job held {rss_gb:.0} GB resident, over this \
                         rig's {limit_gb:.0} GB per-job limit, and was killed before it could \
                         take the rig down. Bound its memory; resubmitting unchanged will be \
                         killed again."
                    )
                    .ok();
                    break ("failed", None);
                }
            }
            if samples_cpu
                && record.misclassification_hint.is_none()
                && last_cpu_sample.elapsed() >= POISON_PROBE_EVERY
            {
                last_cpu_sample = Instant::now();
                if let Some(cpu_pct) = rig::tree_cpu_pct(
                    &[child.id()],
                    &rig::with_declared_markers(
                        rig::payload_markers(&record.spec.argv),
                        &record.spec.payload_declared,
                    ),
                ) {
                    cpu_pct_sum += cpu_pct;
                    cpu_samples += 1;
                }
                let mean_cpu_pct = (cpu_samples > 0).then(|| cpu_pct_sum / f64::from(cpu_samples));
                if let Some(hint) =
                    misclassification_hint(&record.spec, started.elapsed(), mean_cpu_pct)
                {
                    writeln!(log_write, "# hint: {hint}").ok();
                    record.misclassification_hint = Some(hint.clone());
                    write_json(&record_path, &record)?;
                    self.job_mail_kind(
                        NoticeKind::Progress,
                        &record.spec,
                        format!("job {} on {rig_name}: {hint}", short(id)),
                    );
                }
            }
            if record.spec.lane == Lane::Exclusive && last_probe.elapsed() >= POISON_PROBE_EVERY {
                last_probe = Instant::now();
                // Isolation flip: count managed Shared co-tenants beside a
                // lending seat so the end mail can say, with a number, that
                // the cell's timing is not guaranteed. An isolated seat
                // never lends (and the scheduler holds everything behind
                // it), so its count stays None.
                if lends_running(&record.spec) {
                    let co_tenants = json_files(&self.jobs_dir("running"))
                        .iter()
                        .filter_map(|path| read_json::<JobSpec>(path))
                        .filter(|spec| spec.lane == Lane::Shared && spec.id != record.spec.id)
                        .count();
                    let peak = record.co_tenants_peak.unwrap_or(0);
                    if co_tenants > peak {
                        record.co_tenants_peak = Some(co_tenants);
                    }
                }
                let contention = rig::contention(
                    &[std::process::id(), child.id()],
                    &rig::with_declared_markers(
                        rig::payload_markers(&record.spec.argv),
                        &record.spec.payload_declared,
                    ),
                );
                // sprint!087 F2: a recorded poisoner still running keeps the
                // run poisoned — dedup by pid hides it from `fresh`, so it is
                // checked here or "clean since" would lie through a long build.
                let known_live = still_poisoning(&contention, &record.poisoned);
                let probe = probe_poison(&contention, &record.poisoned, vm_policy.as_ref());
                // sprint!326 T6: peel the lone-syspolicyd blip arm before
                // anything poisons — a policy-daemon spike on the job's own
                // file storms is noise until it persists past the grace.
                let stamp = now();
                let (mut fresh, new_blips, promoted, gone) =
                    split_poison_blips(probe.poison, &mut record.poison_blips, &stamp);
                record.poison_blips.extend(new_blips);
                record.poison_tolerated.extend(gone);
                fresh.extend(promoted);
                // A lending seat starts beside foreign work by design
                // (owner 2026-12-18), so foreign processes are co-tenants
                // to disclose, never poison to mail or auto-cancel on.
                if lends_running(&record.spec) && !fresh.is_empty() {
                    let before = record.poison_tolerated.len();
                    for poison in fresh.drain(..) {
                        if !record
                            .poison_tolerated
                            .iter()
                            .any(|tolerated| tolerated.pid == poison.pid)
                        {
                            record.poison_tolerated.push(poison);
                        }
                    }
                    if record.poison_tolerated.len() > before {
                        write_json(&record_path, &record)?;
                    }
                }
                // sprint!326 T5: the decide window's expiry — only for a
                // job with someone to decide, and never once they kept it.
                if auto_cancel.is_none() {
                    auto_cancel = poison_decide_window_expired(
                        record.poison_first_at.as_deref(),
                        record.decide_kept,
                        record.spec.notify.as_deref(),
                        &stamp,
                    );
                }
                if known_live && fresh.is_empty() {
                    record.poison_last_seen = Some(now());
                    write_json(&record_path, &record)?;
                }
                if !probe.vm_exempt.is_empty() || !probe.vm_shared.is_empty() {
                    // Issue 039: exempted and shared VM processes are
                    // recorded, deduplicated by pid, never mailed per-probe.
                    for bucket in [&mut record.vm_exempt, &mut record.vm_shared] {
                        for entry in [&probe.vm_exempt, &probe.vm_shared] {
                            for poison in entry {
                                if !bucket.iter().any(|p| p.pid == poison.pid) {
                                    bucket.push(poison.clone());
                                }
                            }
                        }
                    }
                    write_json(&record_path, &record)?;
                }
                if !fresh.is_empty() {
                    // Coalesce the fan-out: the first poison notice carries the
                    // decision ("keep or re-run"), and a compile storm spawns
                    // fresh offenders every probe — mailing each probe's new
                    // pids flooded owners' inboxes 4 mails/minute
                    // (2026-11-12, i1201t3 + 68bee285, ~60 notices per job).
                    // Later offenders still land in `record.poisoned`, which
                    // the end mail reports, so the evidence ledger is intact.
                    let first_poison = record.poisoned.is_empty();
                    let names = fresh
                        .iter()
                        .map(foreign::describe)
                        .collect::<Vec<_>>()
                        .join(", ");
                    self.escalate_foreign_sources(&fresh, &rig_name);
                    // sprint!326 T5: every POISON mail names its policy — a
                    // poisoner that names its remote source is verified
                    // foreign and auto-cancels NOW; a notified agent gets the
                    // keep-or-rerun window; nobody notified means the run
                    // continues under observation.
                    let (policy, note) = poison_policy(&fresh, record.spec.notify.is_some());
                    if policy == "foreign-poison" && auto_cancel.is_none() {
                        auto_cancel = Some("verified-foreign poison (named remote source)");
                    }
                    record.poisoned.extend(fresh);
                    record.poison_last_seen = Some(now());
                    if first_poison {
                        record.poison_first_at = Some(now());
                    }
                    write_json(&record_path, &record)?;
                    if first_poison {
                        self.job_mail_kind(
                            NoticeKind::Decision,
                            &record.spec,
                            format!(
                                "job {} POISONED on {rig_name}: {names} started during your exclusive run; results from now on are suspect. policy={policy}: {note}",
                                short(id)
                            ),
                        );
                    }
                }
            }
            std::thread::sleep(WAIT_POLL);
        };
        // sprint!326 T3: the sentinel also vouches at the END — a payload
        // that moved a staged tree's HEAD mid-run (checkout/reset/curious
        // git commands) does not mail green over what it became.
        if let (Some(checkout), Some(worktree)) = (&checkout, record.spec.worktree.as_deref()) {
            if let Ok(primary) = mirror::Target::parse(worktree)
                && let Err(error) = checkout.verify(&primary)
            {
                let _ = writeln!(log_write, "# wrong-tree sentinel (end): {error:#}");
                outcome = ("failed", outcome.1);
            }
        }
        // The result file lives in the worktree, which is deleted below —
        // read the measured cell first so a verify run can count it.
        if outcome.0 == "done"
            && let Some(result_path) = &record.spec.result_path
        {
            record.measured = read_result_file(&cwd, result_path);
            write_json(&record_path, &record)?;
        }
        // A blip still under watch at the end never persisted — record it as
        // tolerated evidence, never poison (sprint!326 T6).
        record.poison_tolerated.append(&mut record.poison_blips);
        self.cleanup_worktree(checkout.as_ref());
        if record.spec.lane == Lane::Exclusive {
            fs::write(self.jobs_dir("last_exclusive_end"), now()).ok();
        }
        self.finish(record, outcome.0, outcome.1, &record_path);
        self.schedule_jobs().ok();
        Ok(())
    }

    fn finish(
        &self,
        mut record: JobRecord,
        outcome: &str,
        exit_code: Option<i32>,
        running_path: &Path,
    ) {
        // A verify run only counts when it produced its measured cell: the
        // command exiting cleanly without the numbers is `no-result`, not a
        // gain (issue 055: a cell that lacks its numbers is not a result).
        let outcome = if outcome == "done"
            && record.spec.result_path.is_some()
            && record.measured.is_none()
        {
            "no-result"
        } else {
            outcome
        }
        .to_string();
        if record.spec.verify.is_some() && outcome == "done" {
            let provenance = record
                .environment
                .as_ref()
                .is_none_or(|environment| !environment.complete());
            if let Some(measured) = record.measured.clone()
                && let Some(verify) = record.spec.verify.clone()
            {
                let mut verify_outcome = verify_against_baseline(&measured, &verify.baseline);
                verify_outcome.origin_job = verify.origin_job;
                verify_outcome.produced_on = verify.produced_on;
                verify_outcome.verified_on = record
                    .environment
                    .as_ref()
                    .map(|environment| environment.rig.clone())
                    .unwrap_or_default();
                verify_outcome.provenance_incomplete = provenance;
                verify_outcome.quiet_at_start = record
                    .environment
                    .as_ref()
                    .and_then(|environment| environment.quiet_at_start);
                record.verify_outcome = Some(verify_outcome.clone());
                self.record_verify_ledger(&record, &verify_outcome, &outcome);
            }
        }
        // sprint!463 T1 — attribute a cancelled run. The cancel command
        // stamped the actor beside the marker; a record reaching finish
        // without one was cancelled by a marker no actor row explains
        // (a hand-written marker, or a pre-sprint!463 runner) — named,
        // never silent. The 01a262ea arc died exactly here.
        if outcome == "cancelled" && record.cancel_actor.is_none() {
            let sidecar = running_path
                .parent()
                .map(|dir| cancel_actor_path(dir, &record.spec.id));
            record.cancel_actor = Some(
                sidecar
                    .and_then(|path| {
                        let actor = read_json::<CancelActor>(&path);
                        fs::remove_file(&path).ok();
                        actor
                    })
                    .unwrap_or_else(|| CancelActor {
                        name: "unknown".into(),
                        how: "runner-side: a cancel marker with no actor row (hand-written, \
                              or a pre-sprint!463 runner issued it)"
                            .into(),
                        at: None,
                    }),
            );
        }
        record.outcome = Some(outcome.clone());
        record.exit_code = exit_code;
        record.ended_at = Some(now());
        let id = record.spec.id.clone();
        let done = self.jobs_dir("done");
        fs::create_dir_all(&done).ok();
        if write_json(&done.join(format!("{id}.json")), &record).is_ok() {
            fs::remove_file(running_path).ok();
        }
        prune_done(&done);
        let rig_name = self.rigs().map(|rigs| rigs.self_rig).unwrap_or_default();
        let log_path = self.jobs_dir("logs").join(format!("{id}.log"));
        let vm_shared = match record.vm_shared.is_empty() {
            true => String::new(),
            false => format!(
                "\nVM-SHARED: {} VM-infrastructure process(es) predated this vm-declaring run — their load cannot be told apart from foreign docker work, so the foreign-load guarantee is LOST for this cell (issue 039): {}",
                record.vm_shared.len(),
                record
                    .vm_shared
                    .iter()
                    .map(|poison| format!("{} (pid {})", poison.name, poison.pid))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        };
        let tolerated = match record.poison_tolerated.is_empty() {
            true => String::new(),
            false => {
                let mut names: Vec<&str> = record
                    .poison_tolerated
                    .iter()
                    .map(|poison| poison.name.as_str())
                    .collect();
                names.sort_unstable();
                names.dedup();
                format!(
                    "\nTOLERATED: {} lone housekeeping-daemon blip(s) under {}s ({}) — the macOS \
                     spike class (sprint!326 T6 + sprint!346 T5), recorded, never poison",
                    record.poison_tolerated.len(),
                    POISON_BLIP_GRACE_SECS,
                    names.join(", ")
                )
            }
        };
        let poison = match record.poisoned.is_empty() {
            true => String::new(),
            false => format!(
                "\nPOISONED by: {}{}",
                record
                    .poisoned
                    .iter()
                    .map(|poison| {
                        format!(
                            "{} (pid {}) at {}{}",
                            poison.name,
                            poison.pid,
                            poison.at,
                            poison
                                .source
                                .as_deref()
                                .map(|source| format!(" {source}"))
                                .unwrap_or_default()
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("; "),
                poison_window(
                    &record.poisoned,
                    record.poison_last_seen.as_deref(),
                    record.ended_at.as_deref().unwrap_or_default(),
                )
            ),
        };
        let poison = match (record.poisoned.is_empty(), record.decide_kept) {
            (false, true) => format!("{poison}\n(kept by the notified agent — sprint!326 T5)"),
            _ => poison,
        };
        let verify = match &record.verify_outcome {
            None => String::new(),
            Some(outcome) => {
                let mut lines = vec![format!(
                    "\nVERIFY: {} vs {} — {}{}{}",
                    outcome.verified_on,
                    outcome.produced_on,
                    outcome.verdict,
                    if outcome.provenance_incomplete {
                        " (provenance incomplete: does not count)"
                    } else {
                        ""
                    },
                    match outcome.quiet_at_start {
                        Some(false) => " (did NOT start QUIET: suspect cell)",
                        _ => "",
                    }
                )];
                for (name, metric) in &outcome.metrics {
                    lines.push(format!(
                        "  {name}: measured {} vs baseline {} ({:+.1}%, {})",
                        metric.measured,
                        metric.baseline,
                        (metric.improvement - 1.0) * 100.0,
                        metric.verdict
                    ));
                }
                lines.join("\n")
            }
        };
        let cancel = match record.cancel_actor.as_ref() {
            None => String::new(),
            Some(actor) => format!("\nCANCELLED BY: {}", actor.display()),
        };
        let lent = match (
            &record.spec.lane,
            &record.spec.isolated,
            &record.co_tenants_peak,
        ) {
            (Lane::Exclusive, Some(false), Some(peak)) => format!(
                "\nLENT: lending seat — up to {peak} co-tenant(s) admitted beside it; timing NOT \
                 guaranteed. Book --isolated for the strict timing contract (owner decree 2026-12-17)"
            ),
            _ => String::new(),
        };
        let summary = format!(
            "job {} {} on {rig_name} (exit {}){}: {}{poison}{cancel}{vm_shared}{tolerated}{verify}{lent}\nlog: {}\n--- log tail ---\n{}",
            short(&id),
            outcome.to_uppercase(),
            exit_code.map_or("-".into(), |code| code.to_string()),
            crate::tenant::note(record.spec.tenant.as_deref()),
            record.spec.title,
            log_path.display(),
            log_tail(&log_path)
        );
        self.job_mail(&record.spec, summary.clone());
        if let Some(key) = record.spec.referee_key() {
            self.release_key_remote(&key, &summary).ok();
        }
        // Every completion path converges here: retire the task
        // registration (the executor's own delete is denied while it is
        // the running instance — a deferred helper lands it after exit;
        // see delete_windows_task).
        delete_windows_task(&id, &log_path);
    }

    /// Posts a verify run's produced-vs-verified row to the orchestrator's
    /// ledger (issue 055: the referee records which rig verified which
    /// rig's gain). Best-effort: an old orchestrator just drops the row.
    fn record_verify_ledger(
        &self,
        record: &JobRecord,
        verify_outcome: &VerifyOutcome,
        outcome: &str,
    ) {
        let row = VerifyLedgerRow {
            id: record.spec.id.clone(),
            origin_job: verify_outcome.origin_job.clone(),
            produced_on: verify_outcome.produced_on.clone(),
            verified_on: verify_outcome.verified_on.clone(),
            plan: record
                .spec
                .verify
                .as_ref()
                .map(|verify| verify.baseline.plan.clone()),
            baseline_sha: record
                .environment
                .as_ref()
                .and_then(|environment| environment.baseline_sha.clone()),
            manifest_blake3: record
                .spec
                .verify
                .as_ref()
                .map(|verify| verify.manifest_blake3.clone()),
            outcome: outcome.to_string(),
            verdict: verify_outcome.verdict.clone(),
            provenance_incomplete: verify_outcome.provenance_incomplete,
            quiet_at_start: verify_outcome.quiet_at_start,
            arm: record
                .spec
                .verify
                .as_ref()
                .and_then(|verify| verify.baseline.arm.clone()),
            metrics: verify_outcome
                .metrics
                .iter()
                .map(|(name, verdict)| (name.clone(), verdict.clone()))
                .collect(),
            at: now(),
        };
        let payload = match serde_json::to_vec(&row) {
            Ok(bytes) => URL_SAFE_NO_PAD.encode(bytes),
            Err(error) => {
                eprintln!("agent-mail: encoding verify ledger row failed: {error}");
                return;
            }
        };
        self.on_orchestrator(
            &format!("rig verify-ledger {payload}"),
            END_MARKER,
            |room| room.append_verify_ledger(&row).map(|()| Vec::new()),
        )
        .or_else(|error| {
            // No orchestrator configured (single-rig setup): the verifying
            // rig keeps the row locally rather than losing it.
            let no_orchestrator = self
                .rigs()
                .map(|rigs| rigs.orchestrator.is_none())
                .unwrap_or(true);
            if no_orchestrator {
                self.append_verify_ledger(&row).map(|()| Vec::new())
            } else {
                Err(error)
            }
        })
        .ok();
    }

    /// Orchestrator side: appends the row to the append-only verify ledger.
    pub fn append_verify_ledger(&self, row: &VerifyLedgerRow) -> Result<()> {
        use std::io::Write as _;
        let ledger = self.jobs_dir("verify_ledger.jsonl");
        if let Some(parent) = ledger.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&ledger)?;
        writeln!(file, "{}", serde_json::to_string(row)?)?;
        Ok(())
    }

    /// Terminal notice (DONE/FAILED/CANCELLED): delivered with the job's own
    /// `notify_mode`, so it wakes an idle session.
    fn job_mail(&self, spec: &JobSpec, body: String) {
        self.job_mail_kind(NoticeKind::Terminal, spec, body);
    }

    /// Issue 076 — a progress notice (STARTED, an auto-cancel mid-run) is
    /// information, not a decision point: it rides `MailMode::Fyi`, which
    /// the Claude Stop hook never wakes a session for — it lands at the
    /// next tool/prompt boundary for free. Only the terminal notice keeps
    /// the spec's mode. Before this, every job woke its owner up to three
    /// times.
    /// Issue 110: counts each sourced poisoner in the rig's fire ledger and
    /// mails a stop demand to the SOURCE rig (its first free agent; the
    /// orchestrator when the source names no configured rig) once one source
    /// crosses [`foreign::ESCALATE_AT_FIRES`] inside the window.
    fn escalate_foreign_sources(&self, fresh: &[Poison], victim: &str) {
        let Ok(rigs) = self.rigs() else {
            return;
        };
        let demands = foreign::stop_demands(
            &self.jobs_dir("foreign_fires.json"),
            &rigs,
            fresh,
            victim,
            &now(),
        );
        for (target, body) in demands {
            let sent = Address::parse(&format!("*@{target}"))
                .and_then(|to| self.compose(&to, "jobs", body, None))
                .and_then(|envelope| self.send(&envelope));
            if let Err(error) = sent {
                eprintln!("[jobs] stop demand to {target} failed: {error:#}");
            }
        }
    }

    fn job_mail_kind(&self, kind: NoticeKind, spec: &JobSpec, body: String) {
        let mode = notice_mode(kind, spec.notify_mode);
        self.job_mail_with_mode(mode, spec, body);
    }

    fn job_mail_with_mode(&self, mode: MailMode, spec: &JobSpec, body: String) {
        // sprint!463 T2 — deliver to EVERY listed target. The envelope id
        // is derived per copy downstream (compose mints one), so each
        // target holds its own row; on a multi-target booking every copy
        // names its position so a silently-dropped lane is visible in the
        // mail itself, not only in a schema diff.
        let targets = spec.notify_targets();
        let multi = targets.len() > 1;
        let self_rig = self.rigs().map(|rigs| rigs.self_rig).unwrap_or_default();
        for (index, to) in targets.iter().enumerate() {
            let body = match multi {
                false => body.clone(),
                true => format!(
                    "{}\n(notify {} of {} for this job's booking)",
                    body,
                    index + 1,
                    targets.len()
                ),
            };
            self.job_mail_one(mode, to, &self_rig, body);
        }
    }

    /// One fan-out leg: the pre-463 body of `job_mail_with_mode`, per
    /// target (issue 061's dead-inbox fallback included).
    fn job_mail_one(&self, mode: MailMode, to: &Address, self_rig: &str, body: String) {
        let notify = to.display_with(self_rig);
        let to = to.clone();
        // Issue 061 — the delivery fallback: a job end-mail addressed to an
        // inbox that has NEVER existed on the target rig dies unseen (the
        // 6a300a3e class — 26 h of work, no notification). Rewrite those to
        // the rig's catch-all with a disclosure note; a dark rig (probe
        // unreachable) delivers as addressed — the outbox retry owns
        // reachability. An existing inbox delivers as addressed even when
        // its session is dead: that is the boss sweep's known food, and a
        // real addressee's history must not be silently rerouted.
        let (to, body) = match self.notify_target_lives(&notify) {
            Some(false) => {
                let rig = to
                    .rig
                    .clone()
                    .unwrap_or_else(|| self.rigs().map(|r| r.self_rig).unwrap_or_default());
                eprintln!(
                    "[jobs] notify fallback: {notify} has no inbox on {rig} — \
                     the end-mail routes to jobs-archive@{rig}"
                );
                (
                    Address::parse(&format!("jobs-archive@{rig}")).unwrap_or_else(|_| to.clone()),
                    format!(
                        "[notify fallback: original addressee {notify} has no \
                         inbox on {rig} — routed to this catch-all]\n\n{body}"
                    ),
                )
            }
            _ => (to, body),
        };
        if let Ok(envelope) = self.compose(&to, "jobs", body, None) {
            let mut envelope = envelope;
            envelope.mode = mode;
            self.send(&envelope).ok();
        }
    }

    /// Issue 061 — does `notify`'s inbox exist on its target rig?
    ///
    /// `Some(true)` = the inbox exists (deliver as addressed);
    /// `Some(false)` = the target rig is reachable AND the inbox has never
    /// been created there (fall back to the catch-all);
    /// `None` = unknowable (the rig is dark, or every probe route failed) —
    /// deliver as addressed and let the outbox retry own reachability.
    fn notify_target_lives(&self, notify: &str) -> Option<bool> {
        let Ok(to) = Address::parse(notify) else {
            return None;
        };
        let rigs = self.rigs().ok()?;
        let is_local = to.rig.as_deref().is_none_or(|rig| rig == rigs.self_rig);
        if is_local {
            // Local: the inbox directory's existence IS the registry
            // (deliver creates it on first mail, so an existing dir
            // means a real addressee has routed mail there before).
            return Some(self.inbox(&to.name).exists());
        }
        let rig = to.rig.as_deref().expect("non-local implies a rig");
        let entry = rigs.rigs.get(rig)?;
        // The inbox name is a validated registry name (validate_name law) —
        // plain shell metacharacters cannot appear; the alphanumeric +
        // `-`/`_` re-check keeps the probe literal safe even against a
        // hand-edited rigs.json.
        if !to
            .name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return None;
        }
        let command = format!("test -d \"$HOME/.agent-mail/inbox/{}\"", to.name);
        let mut probed = false;
        for route in &entry.ssh {
            if let Ok(lines) = self.ssh(route, &command, "PROBE_OK") {
                probed = true;
                if lines.iter().any(|line| line.contains("PROBE_OK")) {
                    return Some(true);
                }
            }
        }
        probed.then_some(false)
    }

    /// Re-tiers a queued job in place (`rig set`): rewrites its estimate
    /// and/or urgent flag without cancelling, so ids, keys, and notify
    /// targets survive the reordering. Running jobs are past admission and
    /// refuse. Starts what fits under the new order, if anything.
    pub fn set_job_est(
        &self,
        id: &str,
        est_secs: Option<u64>,
        urgent: Option<bool>,
    ) -> Result<String> {
        self.set_job(id, est_secs, urgent, &SeatReclass::default())
    }

    /// Issue 139: the full queued-job reclass — estimate/urgent (the old
    /// `set_job_est` shape) plus seat asks: `--cores`, `--mem`, lane moves,
    /// `--load-invariant`, `--gpu-serial`. QUEUED jobs only (running jobs
    /// cannot be re-seated — no spawn-time env exists post-start, and the
    /// poison watch is bound to the record's lane); refusals leave the spec
    /// byte-identical.
    pub fn set_job(
        &self,
        id: &str,
        est_secs: Option<u64>,
        urgent: Option<bool>,
        seats: &SeatReclass,
    ) -> Result<String> {
        validate_name(id)?;
        anyhow::ensure!(
            est_secs.is_some() || urgent.is_some() || !seats.is_empty(),
            "nothing to set: pass --est/--urgent/--deurgent and/or --cores/--mem/--lane/--load-invariant/--gpu-serial"
        );
        let id = &resolve_job_id(&self.jobs_dir(""), id)?;
        let queued = self.jobs_dir("queue").join(format!("{id}.json"));
        let mut spec: JobSpec = read_json(&queued).with_context(|| {
            format!("no queued job {id} on this rig (running jobs cannot be re-tiered)")
        })?;
        if let Some(secs) = est_secs {
            // Issue 144: preserve the honest estimate across a demote. The
            // boss's low-priority rule re-tiers long jobs to the days-tier
            // target (24h), which otherwise erases the real estimate (an
            // `--est 4h` bench would read as a days/1d placeholder — the
            // "est loss" signature). A demote (target in the days tier)
            // records the original on first write; later re-tiers keep the
            // earliest value. A restore back below the days boundary clears
            // it.
            if secs >= TIER_DAYS_SECS {
                if spec.base_est_secs.is_none() {
                    spec.base_est_secs = spec.est_secs;
                }
            } else {
                spec.base_est_secs = None;
            }
            spec.est_secs = Some(secs);
        }
        if let Some(urgent) = urgent {
            spec.urgent = urgent;
        }
        if let Some(cores) = seats.cores {
            spec.needs.cores = cores;
        }
        if let Some(mem_gb) = seats.mem_gb {
            spec.needs.mem_gb = mem_gb;
        }
        if let Some(lane) = seats.lane {
            spec.lane = lane;
            // A lane move drops the other lane's declaration: load-invariant
            // means nothing on Shared, and the GPU-serial seat rides Shared.
            match lane {
                Lane::Shared => spec.load_invariant = false,
                Lane::Exclusive => spec.gpu_serial = false,
            }
        }
        if let Some(load_invariant) = seats.load_invariant {
            if load_invariant && spec.lane != Lane::Exclusive {
                anyhow::bail!("--load-invariant is an Exclusive-lane declaration (issue 139)");
            }
            spec.load_invariant = load_invariant;
        }
        if let Some(isolated) = seats.isolated {
            if isolated && spec.lane != Lane::Exclusive {
                anyhow::bail!(
                    "--isolated is an Exclusive-lane declaration; a Shared job is co-tenant \
                     by construction"
                );
            }
            // Reclass is the post-swap path for marking a timing cell: the
            // explicit value also lifts the record out of the None
            // grandfathering, so the contract no longer depends on where the
            // job sits (running vs queued) when the new binary decodes it.
            spec.isolated = Some(isolated);
        }
        if seats.gpu_serial == Some(true) {
            if spec.lane != Lane::Shared {
                anyhow::bail!("--gpu-serial books on the Shared lane (issue 139)");
            }
            if spec.needs.gpu_mem_gb <= 0.0 {
                anyhow::bail!(
                    "--gpu-serial needs an explicit --gpu-mem > 0 at submit or reclass \
                     (issue 139: a GPU job that omits the ask must not pile onto the GPU)"
                );
            }
            spec.gpu_serial = true;
        } else if seats.gpu_serial == Some(false) {
            spec.gpu_serial = false;
        }
        // The submit-time servability refusal, re-checked: a reclass must
        // not turn a servable booking into a forever-wait.
        if let Some(refusal) = reserve_servability_refusal(
            std::thread::available_parallelism().map_or(1, |cores| cores.get()),
            spec.needs.cores,
            spec.lane,
            lends(&spec),
        ) {
            anyhow::bail!(refusal);
        }
        write_json(&queued, &spec)?;
        let mut queue: Vec<JobSpec> = json_files(&self.jobs_dir("queue"))
            .iter()
            .filter_map(|path| read_json(path))
            .collect();
        sort_queue(&mut queue);
        let position = queue
            .iter()
            .position(|job| job.id == *id)
            .map_or("?".to_string(), |index| {
                format!("{} of {}", index + 1, queue.len())
            });
        // Nudge admission under the new order; ignored like the executor's
        // end-of-job sweep so an embedded host (rig panel) can re-tier
        // without ever starting a job itself.
        self.schedule_jobs().ok();
        Ok(format!(
            "re-tiered queued job {} (est {}, {}urgent, {}): now #{position} in the queue",
            short(id),
            spec.est_secs.map_or_else(|| "-".into(), format_secs),
            match spec.urgent {
                true => "",
                false => "not ",
            },
            seat_label(&spec),
        ))
    }

    /// Re-homes a QUEUED job to `target` (`auto` = the best other rig, via
    /// [`pick_rig`]) — issue 085. Id, key, notify, estimate, title and urgent
    /// flag all stay; `moved_from` records the old rig; the key's referee
    /// record follows (a same-key resubmit learns the new rig, never a stale
    /// one). Refusals leave the source queue byte-identical.
    ///
    /// Atomicity: the job is renamed out of admission (`queue/<id>.moving`)
    /// BEFORE the target enqueue, so no scheduler on either side can admit it
    /// twice; a failed enqueue renames it back. A hard kill mid-move leaves
    /// the `.moving` debris visible in the source queue (never a double-run;
    /// a human re-queues it by renaming back).
    pub fn move_job_local(&self, id: &str, target: &str, force: bool) -> Result<String> {
        validate_name(id)?;
        let id = &resolve_job_id(&self.jobs_dir(""), id)?;
        let rigs = self.rigs()?;
        let source = rigs.self_rig.clone();
        let queued = self.jobs_dir("queue").join(format!("{id}.json"));
        let spec: JobSpec = read_json(&queued).with_context(|| {
            format!(
                "no queued job {id} on {source} (running jobs are never re-homed — forward-only)"
            )
        })?;
        anyhow::ensure!(target != source, "job {id} is already queued on {source}");
        anyhow::ensure!(
            force || spec.lane == Lane::Shared,
            "job {id} is Exclusive: a moved benchmark measures a different box — pass \
             --force-exclusive to move it anyway"
        );
        anyhow::ensure!(
            spec.verify.is_none() || force,
            "job {id} is a verify run (its cell answers for its producing rig) — \
             --force-exclusive to move it anyway"
        );
        // Resolve the target and run pick_rig's fit check against it.
        let results = rig::status(self, &[])?;
        let resolved = match target {
            "auto" => pick_rig(
                &results,
                &rigs,
                &spec.needs,
                spec.lane,
                std::slice::from_ref(&source),
            )?,
            name => {
                let rig = rigs
                    .rigs
                    .get(name)
                    .with_context(|| format!("unknown rig {name:?}"))?;
                anyhow::ensure!(rig.accepts_jobs, "rig {name} takes no jobs (owner rule)");
                let missing: Vec<&str> = spec
                    .needs
                    .rig_caps()
                    .into_iter()
                    .filter(|cap| !rig.caps.iter().any(|own| own == cap))
                    .collect();
                anyhow::ensure!(missing.is_empty(), "rig {name} lacks {missing:?}");
                let probe = results
                    .iter()
                    .find(|(rig, outcome, _)| rig == name && outcome.is_ok())
                    .map(|(_, outcome, _)| outcome.as_ref().expect("checked ok"))
                    .with_context(|| {
                        format!("rig {name} is unreachable — no fit check, no move")
                    })?;
                let free = probe.cores as f64 - probe.load1.unwrap_or(0.0);
                // Issue 139: a Shared job must fit beside the target's
                // Shared-only reserve (assumed armed — the lane state at
                // the destination is unknown).
                let free = match spec.lane {
                    Lane::Shared => free - exclusive_reserve(probe.cores as f64),
                    Lane::Exclusive => free,
                };
                anyhow::ensure!(
                    spec.lane == Lane::Exclusive || free >= spec.needs.cores,
                    "rig {name} has {free:.1} packable cores (after the issue-139 reserve), job needs {}",
                    spec.needs.cores
                );
                name.to_string()
            }
        };
        // A worktree job runs only where every repo it names — the primary and
        // each `--mirror` sibling — resolves at its sha (issue 095).
        if let Some(worktree) = &spec.worktree {
            self.ensure_worktree_resolvable(&resolved, worktree, spec.mirror.as_deref())
                .context("no move")?;
        }
        self.rehome(id, &spec, &source, &resolved, |spec| {
            self.enqueue_on_rig(&resolved, spec)
        })
    }

    /// The SSH/local enqueue of one spec onto `rig_name` (the `rig run`
    /// remote path — the executor rig writes its own queue file).
    pub(crate) fn enqueue_on_rig(&self, rig_name: &str, spec: &JobSpec) -> Result<()> {
        let rigs = self.rigs()?;
        if rig_name == rigs.self_rig {
            return self.enqueue_job(spec).map(|_| ());
        }
        let rig = rigs
            .rigs
            .get(rig_name)
            .with_context(|| format!("unknown rig {rig_name:?}"))?;
        let command = format!(
            "{} rig enqueue {}",
            rig.bin.as_deref().unwrap_or("agent-mail"),
            encode_spec(spec)?
        );
        let mut result = Err(anyhow::anyhow!("rig {rig_name} has no ssh route"));
        for route in &rig.ssh {
            // sprint!474: the re-home enqueue confirms the exact spec id, the
            // same verify-first discipline `rig run` uses — a weaker marker
            // can answer for a job the target never registered.
            result = self
                .ssh_lines(route, &command, &format!("queued {}", spec.id))
                .map(|_| ());
            if result.is_ok() {
                break;
            }
        }
        result
    }

    /// The atomic re-home, once every check has passed and the target is
    /// resolved: out of admission (`.moving`), enqueue on the target,
    /// re-point the key's referee record, drop the marker. Any failure
    /// restores the source queue byte-identically; the enqueue closure is
    /// injected so tests re-home hermetically (issue 085).
    fn rehome(
        &self,
        id: &str,
        spec: &JobSpec,
        source: &str,
        resolved: &str,
        enqueue: impl Fn(&JobSpec) -> Result<()>,
    ) -> Result<String> {
        let queued = self.jobs_dir("queue").join(format!("{id}.json"));
        // Out of admission first — no scheduler can admit it anywhere while
        // the `.moving` marker holds the id.
        let moving = self.jobs_dir("queue").join(format!("{id}.moving"));
        fs::rename(&queued, &moving)
            .with_context(|| format!("could not take {id} out of the {source} queue"))?;
        if let Err(error) = enqueue(spec) {
            fs::rename(&moving, &queued).ok();
            return Err(error.context(format!(
                "could not queue on {resolved} — job {id} stays in the {source} queue"
            )));
        }
        // The key's referee record follows the job, so a same-key resubmit
        // learns the new rig; subscribers survive. A stale rig field would
        // only confuse a later duplicate report, so this failure is reported,
        // never rolled back.
        let key_note = if let Some(key) = spec.referee_key() {
            match self.move_key_remote(&key, id, resolved) {
                Ok(()) => String::new(),
                Err(error) => format!(
                    " (warning: the key `{key}` still names {source} on the referee — {error:#})"
                ),
            }
        } else {
            String::new()
        };
        fs::remove_file(&moving).ok();
        Ok(format!(
            "moved queued job {id}: {source} -> {resolved} (id, key, notify, est, title kept){}{}",
            crate::tenant::note(spec.tenant.as_deref()),
            key_note
        ))
    }

    /// The key referee learns a job's new rig (issue 085's move). The record
    /// must name THIS job — a key belongs to one id; anything else refuses.
    pub fn move_key(&self, key: &str, id: &str, new_rig: &str) -> Result<()> {
        let dir = self.jobs_dir("keys");
        let path = dir.join(format!("{}.json", key_file_name(key)));
        let mut record: KeyRecord = read_json(&path)
            .with_context(|| format!("key `{key}` has no referee record to move"))?;
        anyhow::ensure!(
            record.id == id,
            "key `{key}` belongs to job {}, not {id} — refusing to re-point it",
            record.id
        );
        record.rig = new_rig.to_string();
        record.at = now();
        write_json(&path, &record)
    }

    fn move_key_remote(&self, key: &str, id: &str, new_rig: &str) -> Result<()> {
        let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&(key, id, new_rig))?);
        self.on_orchestrator(&format!("rig key-move {payload}"), "moved", |room| {
            room.move_key(key, id, new_rig)
                .map(|_| vec!["moved".into()])
        })
        .map(|_| ())
    }

    /// sprint!463 T1 — the actor row for THIS process's cancel: the
    /// inbox identity (`whoami`) as `name@rig`, `unknown` when none is
    /// bound (the bare-shell console class the 01a262ea arc could not
    /// exclude). `how` distinguishes a `rig cancel` from the runner-side
    /// paths, which pass their own reason.
    pub fn cancel_actor(&self, how: &str) -> CancelActor {
        let self_rig = self.rigs().map(|rigs| rigs.self_rig).unwrap_or_default();
        let name = self
            .whoami()
            .map(|name| format!("{name}@{self_rig}"))
            .unwrap_or_else(|_| "unknown".to_string());
        CancelActor {
            name,
            how: how.to_string(),
            at: Some(now()),
        }
    }

    /// sprint!548 T2 — the `--as` actor: a console lane names its inbox
    /// explicitly instead of the bare `unknown`; the name rides the same
    /// `{inbox}@{self_rig}` shape and guard as a bound identity. Refuses a
    /// junk name loud (the CLI validates too, for the early refusal).
    pub fn cancel_actor_as(&self, how: &str, as_name: &str) -> Result<CancelActor> {
        let self_rig = self.rigs().map(|rigs| rigs.self_rig).unwrap_or_default();
        let name = format!("{}@{self_rig}", crate::validate_name(as_name)?);
        Ok(CancelActor {
            name,
            how: how.to_string(),
            at: Some(now()),
        })
    }

    /// sprint!548 T2 — the `--as` cancel: an explicit caller identity on
    /// the local self-rig path (the remote path forwards the name via
    /// `cancel-local --actor`); `None` keeps the whoami-then-unknown
    /// ladder verbatim.
    pub fn cancel_job_as(&self, id: &str, as_name: Option<&str>) -> Result<String> {
        let actor = match as_name {
            Some(name) => self.cancel_actor_as("cli", name)?,
            None => self.cancel_actor("cli"),
        };
        self.cancel_job_with_actor(id, Some(actor))
    }

    /// Records the actor beside a cancel marker. Best-effort: a failed
    /// sidecar write must never fail the cancel itself — `finish` then
    /// names the row honestly as actor-less instead of inventing one.
    fn stamp_cancel_actor(&self, running_dir: &Path, id: &str, actor: &CancelActor) {
        write_json(&cancel_actor_path(running_dir, id), actor).ok();
    }

    /// Cancels a queued or running job on this rig.
    pub fn cancel_job(&self, id: &str) -> Result<String> {
        self.cancel_job_with_actor(id, None)
    }

    /// sprint!463 T1 — the cancel with an explicit actor: the `rig
    /// cancel-local --actor` arm passes the CALLER's identity across the
    /// ssh hop (the target rig's own `whoami` cannot see it); None falls
    /// back to this process's own identity.
    pub fn cancel_job_with_actor(&self, id: &str, actor: Option<CancelActor>) -> Result<String> {
        validate_name(id)?;
        let id = &resolve_job_id(&self.jobs_dir(""), id)?;
        let actor = actor.unwrap_or_else(|| self.cancel_actor("cli"));
        let queued = self.jobs_dir("queue").join(format!("{id}.json"));
        if let Some(spec) = read_json::<JobSpec>(&queued) {
            fs::remove_file(&queued)?;
            if let Some(key) = spec.referee_key() {
                self.release_key_remote(
                    &key,
                    &format!("job {} cancelled before it started", short(id)),
                )
                .ok();
            }
            return Ok(format!(
                "cancelled queued job {id} (by {} — it never started, no record exists)",
                actor.display()
            ));
        }
        let running_dir = self.jobs_dir("running");
        let running = running_dir.join(format!("{id}.json"));
        let starting = running_dir.join(format!("{id}.starting"));
        if !running.exists() && starting.exists() {
            // A claim no executor consumed: cancellable even though it is
            // neither queued nor running (issue 038). Inside the grace
            // window the claim may be mid-start and a blind process table
            // means we cannot verify — refuse rather than delete a claim we
            // cannot verify. Past the grace window the claim is abandoned
            // (a live executor consumes it within milliseconds of its own
            // start), stale `rig exec <id>` argv strings notwithstanding:
            // hung helper processes held four claims for a day while
            // blocking both recovery and cancel.
            let past_grace = fs::metadata(&starting)
                .and_then(|metadata| metadata.modified())
                .ok()
                .and_then(|modified| modified.elapsed().ok())
                .is_some_and(|age| age >= STARTING_GRACE);
            if !past_grace {
                let held = rig::process_command_lines()
                    .map(|lines| holder_alive(&lines, id))
                    .unwrap_or(true);
                anyhow::ensure!(
                    !held,
                    "job {id} is starting under a live executor; try again once it is running"
                );
            }
            let spec = read_json::<JobSpec>(&starting);
            fs::remove_file(&starting)?;
            if let Some(key) = spec.as_ref().and_then(JobSpec::referee_key) {
                self.release_key_remote(
                    &key,
                    &format!("job {} cancelled before it started", short(id)),
                )
                .ok();
            }
            return Ok(format!(
                "cancelled stranded job {id} (its executor never started; by {})",
                actor.display()
            ));
        }
        anyhow::ensure!(
            running.exists(),
            if self.job_has_record(id) {
                format!("no queued or running job {id} here")
            } else {
                format!(
                    "no queued or running job {id} here — and no done record either: PHANTOM booking (sprint!474), nothing ever registered on this rig; verify with `agent-mail rig status` before re-booking"
                )
            }
        );
        self.stamp_cancel_actor(&running_dir, id, &actor);
        fs::write(cancel_marker(&running_dir, id), now())?;
        Ok(format!(
            "cancelling running job {id} (by {})",
            actor.display()
        ))
    }

    /// sprint!326 T5: the notified agent's keep answer — the decide window
    /// never expires into an auto-cancel. The poison stays in the ledger
    /// and the end mail either way. Refuses loudly for anything not
    /// running: a queued job has no poison window to keep.
    pub fn keep_job(&self, id: &str) -> Result<String> {
        validate_name(id)?;
        let id = &resolve_job_id(&self.jobs_dir(""), id)?;
        let running = self.jobs_dir("running").join(format!("{id}.json"));
        anyhow::ensure!(
            running.exists(),
            "no running job {id} here — a queued job has no poison decide window to keep"
        );
        fs::write(self.jobs_dir("running").join(format!("{id}.keep")), now())?;
        Ok(format!(
            "kept running job {id} — the poison decide window will not auto-cancel it"
        ))
    }

    /// Whether ANY registration record for the exact id exists in this
    /// rig's job dirs (queue, running — including its claim and cancel
    /// markers — or done). sprint!474: the distinction between "a job whose
    /// log was purged" and "a booking that never registered here" — the
    /// phantom class — must be answerable from the registry alone.
    fn job_has_record(&self, id: &str) -> bool {
        [
            ("queue", format!("{id}.json")),
            ("running", format!("{id}.json")),
            ("running", format!("{id}.starting")),
            ("running", format!("{id}.cancel")),
            ("done", format!("{id}.json")),
        ]
        .iter()
        .any(|(sub, file)| self.jobs_dir(sub).join(file).exists())
    }

    pub fn job_log(&self, id: &str, lines: usize) -> Result<String> {
        validate_name(id)?;
        let id = resolve_job_id(&self.jobs_dir(""), id)?;
        let log_path = self.jobs_dir("logs").join(format!("{id}.log"));
        let text = fs::read_to_string(&log_path).with_context(|| {
            if self.job_has_record(&id) {
                format!(
                    "job {id} is known but has no log at {} (purged? pass the full uuid from the end mail)",
                    log_path.display()
                )
            } else {
                // sprint!474: a full id skips the short-id resolution, so a
                // booking that never registered used to reach this arm and
                // take the "purged?" hint — wrong advice for a phantom. The
                // registry says what it is: there is no record at all.
                format!(
                    "PHANTOM: job {id} has no record on this rig — nothing in queue, running, or done, and no log. It never registered (the sprint!474 phantom-booking class): check `agent-mail rig status <rig>` and re-book if the rig never took it."
                )
            }
        })?;
        let all: Vec<&str> = text.lines().collect();
        let mut tail = all[all.len().saturating_sub(lines)..].join("\n");
        // sprint!548 T2 — `rig log` names the canceller beside the log text
        // when a record carries the attribution (the end mail already does).
        // Silent when there is no record or no actor: the trailer must never
        // invent one.
        for dir in ["done", "running"] {
            let path = self.jobs_dir(dir).join(format!("{id}.json"));
            if let Some(record) = read_json::<JobRecord>(&path)
                && let Some(actor) = record.cancel_actor
            {
                tail.push_str(&format!("\n\nCANCELLED BY: {}", actor.display()));
                break;
            }
            // A cancel mid-run stamps the sidecar before finish folds it.
            let sidecar = self
                .jobs_dir("running")
                .join(format!("{}.cancel.actor", id));
            if let Some(actor) = read_json::<CancelActor>(&sidecar) {
                tail.push_str(&format!("\n\nCANCELLED BY: {} (pending)", actor.display()));
                break;
            }
        }
        Ok(tail)
    }

    /// `rig log` / `rig cancel` / `rig set` against any rig: locally, or over
    /// SSH.
    pub fn job_on_rig(&self, rig_name: &str, id: &str, action: JobAction) -> Result<String> {
        let rigs = self.rigs()?;
        if rig_name == rigs.self_rig {
            return match action {
                JobAction::Log(lines) => self.job_log(id, lines),
                JobAction::Cancel { as_name } => self.cancel_job_as(id, as_name.as_deref()),
                JobAction::Keep => self.keep_job(id),
                JobAction::Set {
                    est_secs,
                    urgent,
                    seats,
                } => self.set_job(id, est_secs, urgent, &seats),
                JobAction::Move { target, force } => self.move_job_local(id, &target, force),
            };
        }
        validate_name(id)?;
        let rig = rigs
            .rigs
            .get(rig_name)
            .with_context(|| format!("unknown rig {rig_name:?}"))?;
        let remote = match action {
            JobAction::Log(lines) => format!("rig log-local {id} {lines}"),
            // sprint!463 T1: the target rig's whoami cannot see the
            // caller — forward this process's identity. An older target
            // ignores the extra flag (its parser reads only the id), so a
            // mixed fleet cancels everywhere and attributes wherever the
            // new runner runs.
            JobAction::Cancel { as_name } => {
                let name = match as_name.as_deref() {
                    Some(n) => self.cancel_actor_as("cli", n)?.name,
                    None => self.cancel_actor("cli").name,
                };
                format!("rig cancel-local {id} --actor {name}")
            }
            JobAction::Keep => format!("rig keep-local {id}"),
            JobAction::Set {
                est_secs,
                urgent,
                seats,
            } => {
                let mut parts = vec!["rig".to_string(), "set-local".into(), id.to_string()];
                if let Some(secs) = est_secs {
                    parts.push("--est".into());
                    // Plain seconds: a rig still running an older agent-mail
                    // parses only single-unit durations like `1h30m`'s `5400s`.
                    parts.push(format!("{secs}s"));
                }
                match urgent {
                    Some(true) => parts.push("--urgent".into()),
                    Some(false) => parts.push("--deurgent".into()),
                    None => {}
                }
                parts.extend(seats.flags());
                parts.join(" ")
            }
            JobAction::Move { target, force } => {
                let mut parts = vec![
                    "rig".to_string(),
                    "move-local".into(),
                    id.to_string(),
                    target.to_string(),
                ];
                if force {
                    parts.push("--force-exclusive".into());
                }
                parts.join(" ")
            }
        };
        let command = format!("{} {remote}", rig.bin.as_deref().unwrap_or("agent-mail"));
        let mut failures = Vec::new();
        for route in &rig.ssh {
            match self.ssh(route, &command, END_MARKER) {
                Ok(lines) => return Ok(lines.join("\n")),
                Err(error) => failures.push(format!("{route}: {error:#}")),
            }
        }
        // The 2026-11-15 bmo lesson: a cancel that answered "no such job"
        // through a relay chain while the target rig was down read as proof
        // of absence — both jobs were queued there and started later. When
        // no route reached the rig, say so ON the failure; a caller reading
        // "unreachable" cannot mistake it for a completed cancel.
        Err(anyhow!(
            "{rig_name} UNREACHABLE — no command ran there ({}); any earlier              not-found answer through a relay was not proof of absence",
            failures.join("; ")
        ))
    }

    /// Running and queued jobs, for `rig status`.
    pub fn job_summary(&self) -> JobSummary {
        let mut summary = JobSummary {
            running: Vec::new(),
            queued: Vec::new(),
            managed_pids: Vec::new(),
            payload_argv: Vec::new(),
            payload_declared: Vec::new(),
            tenants: Vec::new(),
        };
        let mut reserved = Needs::default();
        let mut running_specs = Vec::new();
        for path in json_files(&self.jobs_dir("running")) {
            let Some(record) = read_json::<JobRecord>(&path) else {
                continue;
            };
            running_specs.push(record.spec.clone());
            reserved.cores += record.spec.needs.cores;
            reserved.mem_gb += record.spec.needs.mem_gb;
            reserved.gpu_mem_gb += record.spec.needs.gpu_mem_gb;
            summary.managed_pids.push(record.executor_pid);
            summary.managed_pids.extend(record.child_pid);
            summary
                .payload_argv
                .extend(record.spec.argv.iter().cloned());
            summary
                .payload_declared
                .extend(record.spec.payload_declared.iter().cloned());
            let elapsed = chrono::DateTime::parse_from_rfc3339(&record.started_at)
                .map(|at| chrono::Utc::now().signed_duration_since(at).num_minutes())
                .unwrap_or(0);
            summary.running.push(JobLine {
                id: record.spec.id.clone(),
                text: format!(
                    "{} {} {} min{} · {}{} · for {}{}{}{}",
                    short(&record.spec.id),
                    seat_label(&record.spec),
                    elapsed,
                    crate::tenant::column(record.spec.tenant.as_deref()),
                    record.spec.title,
                    mirror_column(record.spec.mirror.as_deref()),
                    record.spec.notify.as_deref().unwrap_or("-"),
                    poison_tag(
                        record.poisoned.len(),
                        poison_last_seen(&record.poisoned, record.poison_last_seen.as_deref()),
                        &now(),
                        record
                            .poisoned
                            .last()
                            .and_then(|poison| poison.source.as_deref()),
                    ),
                    match record.misclassification_hint {
                        Some(_) => " · HINT low-cpu (see log)",
                        None => "",
                    },
                    match honest_est_secs(record.spec.est_secs, record.spec.base_est_secs)
                        .filter(|secs| overran(elapsed, Some(*secs)))
                    {
                        Some(secs) => format!(" · OVER EST (real {})", format_secs(secs)),
                        None => String::new(),
                    },
                ),
                title: Some(record.spec.title.clone()),
                lane: Some(format!("{:?}", record.spec.lane)),
                position: None,
                minutes: Some(elapsed),
                notify: record.spec.notify.clone(),
                poisoned: record.poisoned.len(),
                poison_last_seen: poison_last_seen(
                    &record.poisoned,
                    record.poison_last_seen.as_deref(),
                )
                .map(str::to_string),
                est_secs: record.spec.est_secs,
                urgent: record.spec.urgent,
                base_est_secs: record.spec.base_est_secs,
                needs_cores: Some(record.spec.needs.cores),
                needs_caps: record.spec.needs.caps.clone(),
                movable: record.spec.movable,
                tenant: record.spec.tenant.clone(),
                load_invariant: record.spec.load_invariant,
                // Running lines carry the RESOLVED seat: a pre-flip record
                // (isolated None) decodes isolated while it runs
                // (`lends_running`), so the panel never shows "lend" for a
                // seat that holds the box.
                isolated: Some(!lends_running(&record.spec)),
                gpu_serial: record.spec.gpu_serial,
            });
        }
        let mut queued: Vec<JobSpec> = json_files(&self.jobs_dir("queue"))
            .iter()
            .filter_map(|path| read_json(path))
            .collect();
        // Render the order admission will follow, not the submission order.
        sort_queue(&mut queued);
        // Issue 079: when the queue HEAD would not fit, name the blocking
        // axis on its line — a waiting job must be legible, not silent.
        // Issue 139 T2: the cores blocker names the seat arithmetic, and a
        // full Shared-seat cap is a blocker of its own.
        let head_block = queued
            .first()
            .filter(|head| head.lane == Lane::Shared)
            .and_then(|head| {
                let exclusive_running = running_specs
                    .iter()
                    .any(|spec| spec.lane == Lane::Exclusive);
                let shared_seats = running_specs
                    .iter()
                    .filter(|spec| spec.lane == Lane::Shared)
                    .count();
                let max_shared_seats = self.max_shared_seats();
                if shared_seats >= max_shared_seats {
                    return Some(format!(
                        " · BLOCKED: shared seats {shared_seats}/{max_shared_seats}"
                    ));
                }
                let capacity = render_capacity();
                blocking_axis(&head.needs, &capacity, &reserved, exclusive_running).map(|axis| {
                    match axis {
                        "cores" => format!(
                            " · BLOCKED: cores (ask {}, reserved {}, reserve {} of {})",
                            head.needs.cores,
                            reserved.cores,
                            match exclusive_running {
                                true => 0.0,
                                false => exclusive_reserve(capacity.cores),
                            },
                            capacity.cores,
                        ),
                        axis => format!(" · BLOCKED: {axis}"),
                    }
                })
            });
        for (position, spec) in queued.iter().enumerate() {
            let tier = job_tier(spec.est_secs);
            // Issue 144: a days-tier row carrying a base estimate is a
            // DEMOTED job, not a no-est placeholder — show both so the
            // honest duration stays legible and the restore path is
            // obvious.
            let est = match (spec.est_secs, spec.base_est_secs) {
                (Some(eff), Some(base)) => {
                    format!(
                        "{} (demoted low-priority; real {})",
                        format_secs(eff),
                        format_secs(base)
                    )
                }
                (Some(eff), None) => format_secs(eff),
                (None, _) => "-".to_string(),
            };
            let urgent_tag = match spec.urgent {
                true => "URGENT · ",
                false => "",
            };
            let head_tag = match (position == 0, head_block.as_deref()) {
                (true, Some(tag)) => tag,
                _ => "",
            };
            summary.queued.push(JobLine {
                id: spec.id.clone(),
                text: format!(
                    "#{} {} {}{} · {}{} · est {} · {}{} · for {}{}",
                    position + 1,
                    short(&spec.id),
                    seat_label(spec),
                    crate::tenant::column(spec.tenant.as_deref()),
                    urgent_tag,
                    tier.as_str(),
                    est,
                    spec.title,
                    mirror_column(spec.mirror.as_deref()),
                    spec.notify.as_deref().unwrap_or("-"),
                    head_tag,
                ),
                title: Some(spec.title.clone()),
                lane: Some(format!("{:?}", spec.lane)),
                position: Some(position + 1),
                minutes: None,
                notify: spec.notify.clone(),
                poisoned: 0,
                poison_last_seen: None,
                est_secs: spec.est_secs,
                urgent: spec.urgent,
                base_est_secs: spec.base_est_secs,
                needs_cores: Some(spec.needs.cores),
                needs_caps: spec.needs.caps.clone(),
                movable: spec.movable,
                tenant: spec.tenant.clone(),
                load_invariant: spec.load_invariant,
                isolated: spec.isolated,
                gpu_serial: spec.gpu_serial,
            });
        }
        // The standing per-tenant census (issue 088): finished jobs still in
        // `done/` are the "ran" half, so the fairness claim stays observable
        // after the queue has drained. `done/` holds a week of full records
        // (600+ on a busy rig, ~76 ms parsed whole) — scanned only once a
        // tenant has ever been enqueued here, and only for the one field the
        // census needs.
        let mut done_tenants: Vec<String> = Vec::new();
        if self.jobs_dir(TENANTS_SEEN).exists() {
            for path in json_files(&self.jobs_dir("done")) {
                if let Some(tenant) =
                    read_json::<DoneTenant>(&path).and_then(|done| done.spec.tenant)
                {
                    done_tenants.push(tenant);
                }
            }
        }
        summary.tenants = crate::tenant::census(
            &running_specs,
            &queued,
            done_tenants.iter().map(String::as_str),
            chrono::Utc::now(),
        );
        summary
    }

    /// Orchestrator side of job keys: claims `key` for `(rig, id)`, or, when a
    /// live job already holds it, subscribes `notify` to that job's result and
    /// returns where it runs. The exclusive create is the race-free referee
    /// for two agents submitting the same work to different rigs at once.
    pub fn claim_key(&self, claim: &KeyClaim) -> Result<KeyOutcome> {
        let dir = self.jobs_dir("keys");
        fs::create_dir_all(&dir)?;
        let path = dir.join(format!("{}.json", key_file_name(&claim.key)));
        let record = KeyRecord {
            key: claim.key.clone(),
            rig: claim.rig.clone(),
            id: claim.id.clone(),
            at: now(),
            subscribers: Vec::new(),
            tenant: claim.tenant.clone(),
        };
        let created = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map(|mut file| {
                use std::io::Write as _;
                file.write_all(&serde_json::to_vec(&record).unwrap_or_default())
            });
        if matches!(created, Ok(Ok(()))) {
            return Ok(KeyOutcome::Claimed);
        }
        let mut existing: KeyRecord = read_json(&path).context("unreadable key record")?;
        let stale = chrono::DateTime::parse_from_rfc3339(&existing.at)
            .is_ok_and(|at| chrono::Utc::now().signed_duration_since(at) > KEY_STALE);
        if stale {
            write_json(&path, &record)?;
            return Ok(KeyOutcome::Claimed);
        }
        // Issue 088: a key belongs to its owner's tenant. A first-party claim
        // (no tenant) joins any key, exactly as before; a tenant joins only a
        // key its own tenant owns. Anything else refuses as a typed verdict
        // naming both sides — never a silent fork into a second run.
        if let Some(claimant) = &claim.tenant
            && existing.tenant.as_deref() != Some(claimant)
        {
            return Ok(KeyOutcome::CrossTenant {
                owner: existing.tenant.clone(),
                claimant: claimant.clone(),
            });
        }
        if let Some(notify) = &claim.notify
            && !existing.subscribers.contains(notify)
        {
            existing.subscribers.push(notify.clone());
            write_json(&path, &existing)?;
        }
        Ok(KeyOutcome::Duplicate {
            rig: existing.rig,
            id: existing.id,
        })
    }

    /// Orchestrator side: the keyed job ended; tell its subscribers and free the key.
    pub fn release_key(&self, key: &str, summary: &str) -> Result<()> {
        let path = self
            .jobs_dir("keys")
            .join(format!("{}.json", key_file_name(key)));
        let Some(record) = read_json::<KeyRecord>(&path) else {
            return Ok(());
        };
        for subscriber in &record.subscribers {
            if let Ok(to) = Address::parse(subscriber)
                && let Ok(envelope) = self.compose(
                    &to,
                    "jobs",
                    format!("(you asked for the same job, key `{key}`)\n{summary}"),
                    None,
                )
            {
                self.send(&envelope).ok();
            }
        }
        fs::remove_file(&path)?;
        Ok(())
    }

    pub fn release_key_after_failed_enqueue(&self, key: &str) {
        self.release_key_remote(key, "the job could not be queued")
            .ok();
    }

    fn release_key_remote(&self, key: &str, summary: &str) -> Result<()> {
        let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&(key, summary))?);
        self.on_orchestrator(&format!("rig key-release {payload}"), "released", |room| {
            room.release_key(key, summary)
        })
        .map(|_| ())
    }

    pub fn claim_key_remote(&self, claim: &KeyClaim) -> Result<KeyOutcome> {
        let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(claim)?);
        let lines = self.on_orchestrator(
            &format!("rig key-claim {payload}"),
            KEY_VERDICT_END,
            |room| {
                room.claim_key(claim)
                    .map(|outcome| vec![serde_json::to_string(&outcome).unwrap_or_default()])
            },
        )?;
        let json = lines
            .iter()
            .rev()
            .find(|line| line.trim_start().starts_with('{') || line.trim_start().starts_with('"'))
            .context("no key verdict from the orchestrator")?;
        serde_json::from_str(json).context("unparseable key verdict")
    }

    /// Runs `local` when this rig is the orchestrator, else `remote` there over SSH.
    fn on_orchestrator<T>(
        &self,
        remote: &str,
        marker: &str,
        local: impl FnOnce(&Mailroom) -> Result<T>,
    ) -> Result<Vec<String>>
    where
        T: IntoLines,
    {
        let rigs = self.rigs()?;
        let orchestrator = rigs
            .orchestrator
            .clone()
            .context("no orchestrator rig in rigs.json")?;
        if orchestrator == rigs.self_rig {
            return local(self).map(IntoLines::into_lines);
        }
        let rig = rigs
            .rigs
            .get(&orchestrator)
            .with_context(|| format!("unknown orchestrator rig {orchestrator:?}"))?;
        let command = format!("{} {remote}", rig.bin.as_deref().unwrap_or("agent-mail"));
        let mut failures = Vec::new();
        for route in &rig.ssh {
            match self.ssh(route, &command, marker) {
                Ok(lines) => return Ok(lines),
                Err(error) => failures.push(format!("{route}: {error:#}")),
            }
        }
        Err(anyhow!(
            "orchestrator {orchestrator} unreachable: {}",
            failures.join("; ")
        ))
    }
}

pub trait IntoLines {
    fn into_lines(self) -> Vec<String>;
}

impl IntoLines for () {
    fn into_lines(self) -> Vec<String> {
        Vec::new()
    }
}

impl IntoLines for Vec<String> {
    fn into_lines(self) -> Vec<String> {
        self
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KeyClaim {
    pub key: String,
    pub rig: String,
    pub id: String,
    #[serde(default)]
    pub notify: Option<String>,
    /// The claimant's tenant (issue 088). Absent on first-party claims and on
    /// claims from pre-tenancy builds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub enum KeyOutcome {
    Claimed,
    Duplicate {
        rig: String,
        id: String,
    },
    /// A tenant tried to join a key another tenant owns (issue 088). A typed
    /// verdict, not an error: it has to survive the SSH hop as JSON, because
    /// the submitting side treats a lost verdict as "orchestrator unreachable"
    /// and would queue the job regardless — the silent fork this refuses.
    CrossTenant {
        /// The key owner's tenant; `None` when the key is first-party.
        owner: Option<String>,
        /// The claimant's tenant.
        claimant: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct KeyRecord {
    key: String,
    rig: String,
    id: String,
    at: String,
    #[serde(default)]
    subscribers: Vec<String>,
    /// The tenant that owns the key (issue 088): whoever claimed it first.
    /// Absent on first-party keys and on records written before tenancy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tenant: Option<String>,
}

/// Keys are free text; file names are not. Collisions need two keys that
/// differ only in replaced characters, which job keys never do in practice.
fn key_file_name(key: &str) -> String {
    let safe: String = key
        .chars()
        .map(|character| {
            match character.is_ascii_alphanumeric() || matches!(character, '-' | '.') {
                true => character,
                false => '_',
            }
        })
        .take(120)
        .collect();
    format!("k_{safe}")
}

/// The soft open-file limit a rig job inherits from the executor can be 256
/// (launchctl's default), while an interactive shell carries ~1M — a gate
/// that opens many SQLite working copies then fails with errors that look
/// like product bugs (issue 066). Raise THIS process's soft limit toward the
/// hard limit, capped at 10240 (measured enough); the spawned child inherits
/// it. Returns (before, after) for the log header, None when unchanged.
#[cfg(unix)]
fn raise_nofile() -> Option<(u64, u64)> {
    const TARGET: u64 = 10_240;
    // SAFETY: getrlimit/setrlimit(RLIMIT_NOFILE) touch only their own struct.
    unsafe {
        let mut rl: libc::rlimit = std::mem::zeroed();
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut rl) != 0 {
            return None;
        }
        let want = TARGET.min(rl.rlim_max);
        if rl.rlim_cur >= want {
            return None;
        }
        let before = rl.rlim_cur;
        rl.rlim_cur = want;
        if libc::setrlimit(libc::RLIMIT_NOFILE, &rl) != 0 {
            return None;
        }
        Some((before, want))
    }
}

/// No-op off unix: the limit stays whatever the rig's OS default is.
#[cfg(not(unix))]
fn raise_nofile() -> Option<(u64, u64)> {
    None
}

/// One poison-probe outcome: what poisons, and what was VM-exempted or
/// VM-shared instead (issue 039). Every bucket carries its Poison rows —
/// an exemption with no trace is laundering.
#[derive(Debug, Default, PartialEq)]
pub struct PoisonProbe {
    pub poison: Vec<Poison>,
    pub vm_exempt: Vec<Poison>,
    pub vm_shared: Vec<Poison>,
}

/// The pid-scoped VM exemption state captured at job start.
#[derive(Debug, Clone)]
pub struct VmPolicy {
    /// VM-infrastructure pids alive before the job started: their load is
    /// shared or foreign, never the job's own.
    pub start_pids: std::collections::BTreeSet<u32>,
    /// sprint!054: the job's own-window `[started_unix, started_unix + 120]`.
    /// A VM-infrastructure contender NOT in `start_pids` whose own start
    /// (lstart) falls inside this window is the job's Docker/Virtualization
    /// VM hosting the job's container boots - `own-vm`, never poison. None
    /// (the pre-054 shape: no cap declared, or an unusable clock) disables
    /// the correlation and every unlisted vm contender poisons as before.
    pub own_window: Option<(i64, i64)>,
}

/// Whether a poisoner already recorded for this run is still a contender
/// (sprint!087 F2) — same pid in the current contention.
pub fn still_poisoning(contention: &Contention, known: &[Poison]) -> bool {
    contention
        .contenders
        .iter()
        .any(|contender| known.iter().any(|poison| poison.pid == contender.pid))
}

/// sprint!326 T5: which poison policy a first sighting fires, and what the
/// mail says about it. Every fresh poisoner NAMED by an sshd peer
/// (`from <ip>`) is verified foreign — someone else's work arrived over
/// ssh, and the run auto-cancels NOW. Anything else gets a notified agent
/// its keep-or-rerun decide window; with nobody notified the run continues
/// under observation (today's semantics), flagged in the end mail.
pub fn poison_policy(fresh: &[Poison], notify: bool) -> (&'static str, &'static str) {
    let verified_foreign = !fresh.is_empty()
        && fresh.iter().all(|poison| {
            poison
                .source
                .as_deref()
                .is_some_and(|source| source.starts_with("from "))
        });
    match verified_foreign {
        true => (
            "foreign-poison",
            "auto-cancel now — every poisoner names its remote source",
        ),
        false => match notify {
            true => (
                "decide-window",
                "keep with `rig keep <rig> <id>` or re-run with `rig cancel <rig> <id>` within ~10 min — no decision auto-cancels",
            ),
            false => (
                "observe",
                "no notify target to decide — the run continues and stays flagged suspect in the end mail",
            ),
        },
    }
}

/// sprint!326 T5: the decide window's expiry — `Some(reason)` when a
/// notified, not-kept run has been poisoned longer than the window.
pub fn poison_decide_window_expired(
    poison_first_at: Option<&str>,
    decide_kept: bool,
    notify: Option<&str>,
    now_str: &str,
) -> Option<&'static str> {
    let first = poison_first_at?;
    if decide_kept || notify.is_none() {
        return None;
    }
    (elapsed_secs(first, now_str) >= POISON_DECIDE_WINDOW_SECS)
        .then_some("decide-window expired (no keep within ~10 min of the POISON mail)")
}

/// sprint!326 T6 + sprint!346 T5: the blip arm over one probe's fresh
/// poisoners. A LONE fresh housekeeping daemon ([`POISON_BLIP_NAMES`], one
/// row per name) goes to the watch bucket (`new_blips`) instead of
/// poisoning; a watched one that persists past [`POISON_BLIP_GRACE_SECS`]
/// comes back as poison (`promoted`); one that vanished is `gone`
/// (tolerated evidence). A class name with two or more simultaneous rows is
/// real contention — everything of that name poisons now, watched or not;
/// so does every non-class fresh entry. Two DIFFERENT class daemons at once
/// (syspolicyd + mds_stores over one file storm) stay watched — that is the
/// same environmental housekeeping, still bounded by the grace and the
/// promote-on-persist. Fail-safe throughout: an unusable stamp reads as
/// past the grace, and the arm only ever removes class names.
pub fn split_poison_blips(
    mut fresh: Vec<Poison>,
    blips: &mut Vec<Poison>,
    now_str: &str,
) -> (Vec<Poison>, Vec<Poison>, Vec<Poison>, Vec<Poison>) {
    let mut promoted = Vec::new();
    let mut gone = Vec::new();
    // A class name with a single live row is watchable; two or more rows of
    // one name are real contention (the lone law, per name).
    let duplicated = |name: &str, fresh: &[Poison]| {
        fresh.iter().filter(|poison| poison.name == name).count() > 1
    };
    blips.retain(|blip| {
        let still = fresh.iter().any(|poison| poison.pid == blip.pid);
        match still {
            true if is_blip_daemon(&blip.name)
                && !duplicated(&blip.name, &fresh)
                && elapsed_secs(&blip.at, now_str) < POISON_BLIP_GRACE_SECS =>
            {
                true
            }
            true => {
                promoted.push(blip.clone());
                false
            }
            false => {
                gone.push(blip.clone());
                false
            }
        }
    });
    // A watched-and-young blip is not poison this probe; a promoted one
    // IS poison and must not re-enter the watch bucket below.
    fresh.retain(|poison| !blips.iter().any(|blip| blip.pid == poison.pid));
    let mut new_blips = Vec::new();
    let watched: Vec<u32> = fresh
        .iter()
        .filter(|poison| {
            is_blip_daemon(&poison.name)
                && !duplicated(&poison.name, &fresh)
                && !promoted.iter().any(|p| p.pid == poison.pid)
        })
        .map(|poison| poison.pid)
        .collect();
    for pid in watched {
        if let Some(index) = fresh.iter().position(|poison| poison.pid == pid) {
            new_blips.push(fresh.remove(index));
        }
    }
    (fresh, new_blips, promoted, gone)
}

/// Specs of claimed-but-unrecorded jobs (`<id>.starting` with no
/// `<id>.json` beside it) — running for admission (sprint!087 F1).
fn starting_claims(running_dir: &Path) -> Vec<JobSpec> {
    let Ok(entries) = fs::read_dir(running_dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let id = path.file_name()?.to_str()?.strip_suffix(".starting")?;
            if running_dir.join(format!("{id}.json")).exists() {
                return None;
            }
            read_json::<JobSpec>(&path)
        })
        .collect()
}

/// Contenders not already recorded as poison for this run. With a
/// [`VmPolicy`] and a vm-capable vocabulary, VM-infrastructure contenders
/// are classified instead: born after start = the job's own
/// (`vm_exempt`), alive at start = shared/foreign (`vm_shared`) — neither
/// poisons. Without the policy (cap not declared, no class, or a blind
/// table) every contender poisons exactly as before 039.
pub fn probe_poison(
    contention: &Contention,
    known: &[Poison],
    vm_policy: Option<&VmPolicy>,
) -> PoisonProbe {
    let mut probe = PoisonProbe::default();
    for contender in &contention.contenders {
        if known.iter().any(|poison| poison.pid == contender.pid) {
            continue;
        }
        let poison = Poison {
            at: now(),
            pid: contender.pid,
            name: contender.name.clone(),
            command: contender.command.clone(),
            source: contender.source.clone(),
            ancestry: contender.ancestry.clone(),
        };
        let vm_policy = vm_policy.filter(|_| contender.vm_infra);
        match vm_policy {
            None => probe.poison.push(poison),
            Some(policy) => {
                if policy.start_pids.contains(&contender.pid) {
                    probe.vm_shared.push(poison);
                } else if policy.own_window.is_none() {
                    // The pre-054 shape (no cap, no usable clock): every
                    // unlisted vm contender poisons exactly as before.
                    probe.poison.push(poison);
                } else {
                    // sprint!054: correlate the contender's own lstart with
                    // the job's own-window [start, start+120] - a VM born
                    // inside it hosts the job's own container boots
                    // (own-vm, exempt). Everything else - a pre-existing VM
                    // (lstart before the window), a late foreign VM (after
                    // it), or an uncorrelatable one (no lstart on this
                    // platform) - poisons: the detector's real job stands
                    // and a blanket VM whitelist never happens.
                    let own = match (policy.own_window, contender.lstart_epoch) {
                        (Some((window_start, window_end)), Some(lstart)) => {
                            (window_start..=window_end).contains(&lstart)
                        }
                        _ => false,
                    };
                    if own {
                        probe.vm_exempt.push(poison);
                    } else {
                        probe.poison.push(poison);
                    }
                }
            }
        }
    }
    probe
}

fn log_tail(path: &Path) -> String {
    let text = fs::read_to_string(path).unwrap_or_default();
    let total = text.chars().count();
    match total > LOG_TAIL_CHARS {
        true => format!(
            "…{}",
            text.chars()
                .skip(total - LOG_TAIL_CHARS)
                .collect::<String>()
        ),
        false => text,
    }
}

fn prune_done(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let expired = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age > DONE_RETENTION);
        if expired {
            fs::remove_file(entry.path()).ok();
        }
    }
}

/// sprint!463 T3 — the recorded spawn-failure signatures, named at the
/// moment they fire. The 01a25edd class: a Windows staging path whose
/// backslashes were stripped in transit (`C:Userskatopi727_rebook.cmd`)
/// never spawned; the fleet's standing failure-class note (riir-train
/// plan 734) is that forward slashes survive. `None` = no known
/// signature; the failure still mails, just without a class hint.
pub fn spawn_failure_reason(argv: &[String]) -> Option<&'static str> {
    if argv.iter().any(|arg| arg.contains('\\')) {
        return Some(
            "backslash path in the command \u{2014} the fleet's recorded mangle class \
             (forward slashes survive; stage batches via scp, never inline the path)",
        );
    }
    None
}

impl Mailroom {
    /// sprint!463 T3 — the spawn-dead notice: the booking side's inbox
    /// learns the job never queued. The enqueue-failure arm in `rig run`
    /// calls this; a job that died INSIDE its executor already gets the
    /// terminal FAILED mail from `finish`, so this is deliberately only
    /// for the no-record-at-all class.
    pub fn notify_spawn_failure(&self, spec: &JobSpec, error: &str) {
        let hint = match spawn_failure_reason(&spec.argv) {
            Some(reason) => format!("\nCLASS: {reason}"),
            None => String::new(),
        };
        self.job_mail_kind(
            NoticeKind::SpawnFailure,
            spec,
            format!(
                "job {} NEVER QUEUED on {}: {error:#}{}\nthe booking died before any job \
                 existed — rebook (sprint!463 T3); title: {}",
                short(&spec.id),
                self.rigs().map(|rigs| rigs.self_rig).unwrap_or_default(),
                hint,
                spec.title
            ),
        );
    }
}

pub fn encode_spec(spec: &JobSpec) -> Result<String> {
    Ok(URL_SAFE_NO_PAD.encode(serde_json::to_vec(spec)?))
}

pub fn decode<T: for<'de> Deserialize<'de>>(payload: &str) -> Result<T> {
    let bytes = URL_SAFE_NO_PAD
        .decode(payload.trim())
        .context("payload is not base64url")?;
    serde_json::from_slice(&bytes).context("unparseable payload")
}

/// Issue 076 — which notices may wake an idle owner.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NoticeKind {
    /// STARTED / auto-cancel — informational.
    Progress,
    /// sprint!346 T5: the FIRST POISON on a notified job — the keep-or-rerun
    /// decide window is armed and expires in ten minutes, so the notice must
    /// WAKE (issue 076 classified this an FYI and attempt-36's notified boss
    /// only read it after the window had closed; the owner verdict on mail
    /// modes keeps urgent = preempt). Still first-poison-only — the coalescing
    /// law above stands, and STARTED stays an FYI.
    Decision,
    /// DONE / FAILED / CANCELLED / TIMEOUT — the owner's decision point.
    Terminal,
    /// sprint!463 T3 — the booking died before any job existed (the
    /// enqueue never landed: the 01a25edd backslash-mangle class sat on a
    /// +9 h silence because exit-1 stderr scrolls away). Wakes like a
    /// decision: the booking side must rebook.
    SpawnFailure,
}

fn notice_mode(kind: NoticeKind, configured: MailMode) -> MailMode {
    match kind {
        NoticeKind::Progress => MailMode::Fyi,
        NoticeKind::Decision | NoticeKind::SpawnFailure => MailMode::Urgent,
        NoticeKind::Terminal => configured,
    }
}

#[cfg(test)]
mod tests;
