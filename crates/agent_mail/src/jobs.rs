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

const POISON_PROBE_EVERY: Duration = Duration::from_secs(15);
/// Ends the orchestrator's key verdict output over SSH.
pub const KEY_VERDICT_END: &str = "key-verdict-end";
/// Ends `rig log-local` / `rig cancel-local` output over SSH.
pub const END_MARKER: &str = "agent-mail-end";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobAction {
    Log(usize),
    Cancel,
    /// Re-tier a queued job in place: a new estimate and/or urgent flag.
    /// Nothing else changes — id, key, command, notify all stay, so the
    /// submitter's bookkeeping survives the reordering.
    Set {
        est_secs: Option<u64>,
        urgent: Option<bool>,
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
    /// ONE per-job root as `<root>/<repo>` (`<repo parent>/.agent-mail-mirror-<id8>`),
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
}

/// A job's private checkout and the repo it belongs to.
#[derive(Debug)]
struct Worktree {
    repo: PathBuf,
    path: PathBuf,
}

impl Worktree {
    // An explicit suffix, not `Path::with_extension`: repo names may carry
    // dots (`validate_name` allows them) and with_extension would rewrite
    // everything after the last one instead of appending.
    fn target_dir(&self) -> PathBuf {
        worktree_target_dir(&self.path)
    }
}

fn worktree_target_dir(path: &Path) -> PathBuf {
    let mut path = path.to_path_buf();
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    path.set_file_name(format!("{name}.target"));
    path
}

/// The `rig status` suffix for a mirrored job, appended to its title: `, mirror:
/// 2 siblings`. Empty without a mirror, so a plain line is byte-identical.
fn mirror_column(mirror: Option<&str>) -> String {
    let count = mirror.map_or(0, |mirror| {
        mirror
            .split(',')
            .filter(|entry| !entry.trim().is_empty())
            .count()
    });
    match count {
        0 => String::new(),
        1 => ", mirror: 1 sibling".to_string(),
        count => format!(", mirror: {count} siblings"),
    }
}

/// Everything a job's worktree flag bought it: the primary checkout, the
/// sibling checkouts a `--mirror` pinned beside it, and — for a mirror — the
/// per-job root they all live under. The primary's `repo`/`path` sit directly
/// on the handle because every consumer (cwd, target dir, log line) wants the
/// primary and only cleanup walks the siblings.
#[derive(Debug)]
struct Checkout {
    repo: PathBuf,
    path: PathBuf,
    /// Mirrored siblings in declared order: what was asked, and where it landed.
    siblings: Vec<(mirror::Target, Worktree)>,
    /// The per-job mirror root, which is also the job's cwd. `None` is the
    /// issue-087 beside-repo layout.
    root: Option<PathBuf>,
}

impl Checkout {
    /// Every worktree this job owns, primary first. The primary is
    /// materialized from this handle's own `repo`/`path` (two path clones,
    /// once per cleanup) because the handle keeps them flattened.
    fn worktrees(&self) -> impl Iterator<Item = Worktree> + '_ {
        std::iter::once(Worktree {
            repo: self.repo.clone(),
            path: self.path.clone(),
        })
        .chain(self.siblings.iter().map(|(_, worktree)| Worktree {
            repo: worktree.repo.clone(),
            path: worktree.path.clone(),
        }))
    }

    /// `CARGO_TARGET_DIR` for a build in the primary.
    fn target_dir(&self) -> PathBuf {
        worktree_target_dir(&self.path)
    }

    /// `<repo>=<target dir>` per worktree, primary first — how a gate script
    /// finds a sibling's own target dir when it builds inside that sibling.
    fn target_dirs(&self) -> Vec<(String, PathBuf)> {
        let primary_name = self
            .path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        std::iter::once((primary_name, self.target_dir()))
            .chain(
                self.siblings
                    .iter()
                    .map(|(target, worktree)| (target.repo.clone(), worktree.target_dir())),
            )
            .collect()
    }

    /// [`Self::target_dirs`] as one `repo=<dir>` line, space-separated.
    fn target_dirs_env(&self) -> String {
        self.target_dirs()
            .into_iter()
            .map(|(repo, dir)| format!("{repo}={}", dir.display()))
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// Fetches (best-effort) then adds a detached worktree of `repo_path` at
/// `path`, checked out at `sha`.
// agent-mail is a runtime-free std binary; the smol-preferring lint targets async gpui code.
#[allow(clippy::disallowed_methods)]
fn add_worktree(repo_path: &Path, path: &Path, sha: &str) -> Result<()> {
    // The 2026-11-15 bmo lesson: a job queued at a just-pushed sha fails
    // `git worktree add` when this clone has not fetched since the push.
    // A repo whose remote is down still works for the shas it already has.
    crate::command("git")
        .arg("-C")
        .arg(repo_path)
        .args(["fetch", "--quiet", "origin"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .ok();
    let status = crate::command("git")
        .arg("-C")
        .arg(repo_path)
        .args(["worktree", "add", "--detach"])
        .arg(path)
        .arg(sha)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    anyhow::ensure!(
        status.success(),
        "git worktree add {sha} failed in {}",
        repo_path.display()
    );
    Ok(())
}

/// Removes each worktree from its repo's registry and disk, with its target
/// dir. Best-effort throughout: a cleanup failure must not mask the job's
/// own outcome, and leftover debris is refused by name on the next clash.
// agent-mail is a runtime-free std binary; the smol-preferring lint targets async gpui code.
#[allow(clippy::disallowed_methods)]
fn remove_worktrees(worktrees: impl IntoIterator<Item = Worktree>) {
    for worktree in worktrees {
        let git = |args: &[&str]| {
            let mut command = crate::command("git");
            command
                .arg("-C")
                .arg(&worktree.repo)
                .args(args)
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            command
        };
        // Run inside the source repo: outside it git refuses, and the
        // worktree stays registered after its folder is gone.
        git(&["worktree", "remove", "--force"])
            .arg(&worktree.path)
            .status()
            .ok();
        fs::remove_dir_all(&worktree.path).ok();
        fs::remove_dir_all(worktree.target_dir()).ok();
        git(&["worktree", "prune"]).status().ok();
    }
}

/// The isolation guarantee (issue 095, condition 2): inside a mirror, every
/// `path` dep the primary's manifest names must stay in the mirror. Without a
/// root (a plain 087 worktree) there is no mirror to leave, so it passes.
fn ensure_isolated(
    root: Option<&Path>,
    primary_path: &Path,
    primary_repo: &str,
    siblings: &[mirror::Target],
) -> Result<()> {
    if root.is_none() {
        return Ok(());
    }
    // A repo without a Cargo.toml (not Rust) has no path deps to check.
    let manifest = match fs::read_to_string(primary_path.join("Cargo.toml")) {
        Ok(manifest) => manifest,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error).context("reading the primary's Cargo.toml"),
    };
    match mirror::undeclared_path_dep(&manifest, primary_repo, siblings) {
        None => Ok(()),
        Some(name) => bail!(
            "undeclared sibling {name:?}: {}'s Cargo.toml has a path dep that leaves the \
             mirror — add {name}@<sha> to --mirror (issue 095)",
            primary_path.display()
        ),
    }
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
    let split = text
        .find(|character: char| !character.is_ascii_digit())
        .with_context(|| format!("{text:?}: add a unit, e.g. {text}m"))?;
    let (amount, unit) = text.split_at(split);
    let amount: u64 = amount
        .parse()
        .with_context(|| format!("invalid duration {text:?}"))?;
    let seconds = match unit {
        "s" => amount,
        "m" => amount * 60,
        "h" => amount * 3600,
        "d" => amount * 86_400,
        _ => bail!("invalid duration {text:?}: use 90s, 30m, 2h or 1d"),
    };
    Ok(Duration::from_secs(seconds))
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

/// Whether a shared job fits next to the running ones. Both the measured load
/// and the declared reservations must leave room: load lags a just-started
/// job, and reservations miss work nobody declared.
pub fn fits(needs: &Needs, capacity: &Capacity, reserved: &Needs) -> bool {
    let busy_cores = capacity.load1.unwrap_or(0.0).max(reserved.cores);
    let cores_ok = needs.cores <= (capacity.cores - busy_cores).max(0.0);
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
pub fn blocking_axis(needs: &Needs, capacity: &Capacity, reserved: &Needs) -> Option<&'static str> {
    let busy_cores = capacity.load1.unwrap_or(0.0).max(reserved.cores);
    if needs.cores > (capacity.cores - busy_cores).max(0.0) {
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

/// Tier boundaries for the queue order: estimates under a minute, under a
/// day, and everything longer (owner decree 2026-11-12). Within a tier the
/// shortest estimate starts first; across tiers the shorter tier wins.
const TIER_MINUTES_SECS: u64 = 60;
const TIER_DAYS_SECS: u64 = 24 * 60 * 60;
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
    match secs {
        s if s >= TIER_DAYS_SECS && s % TIER_DAYS_SECS == 0 => {
            format!("{}d", s / TIER_DAYS_SECS)
        }
        s if s >= 3600 && s % 3600 == 0 => format!("{}h", s / 3600),
        s if s >= 60 && s % 60 == 0 => format!("{}m", s / 60),
        s => format!("{s}s"),
    }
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
    let mut start = Vec::new();
    if running.iter().any(|job| job.lane == Lane::Exclusive) {
        return start;
    }
    let mut reserved = Needs::default();
    for job in running {
        reserved.cores += job.needs.cores;
        reserved.mem_gb += job.needs.mem_gb;
        reserved.gpu_mem_gb += job.needs.gpu_mem_gb;
    }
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
    for job in queue {
        match job.lane {
            Lane::Exclusive => {
                // First in line: everything behind waits, even what would fit.
                if running.is_empty() && start.is_empty() && quiet && cooled {
                    start.push(job.id.clone());
                }
                break;
            }
            Lane::Shared => {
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
                if fits(&job.needs, capacity, &reserved) {
                    reserved.cores += job.needs.cores;
                    reserved.mem_gb += job.needs.mem_gb;
                    reserved.gpu_mem_gb += job.needs.gpu_mem_gb;
                    if let Some(tenant) = job.tenant.as_deref() {
                        *running_per_tenant.entry(tenant).or_default() += 1;
                    }
                    start.push(job.id.clone());
                }
            }
        }
    }
    start
}

/// Marks this process as the standalone agent-mail binary. Called once at
/// the top of `main`, before subcommand dispatch, so `rig exec`/`rig kick`
/// executors are covered too. Embedded hosts (rig_panel, fleet_web inside
/// a GUI) never call this — and can never spawn executors as a result
/// (issue 040: the ghost `zed rig exec`/`zed rig kick` spawner).
pub fn mark_standalone_process() {
    STANDALONE_PROCESS.set(()).ok();
}

static STANDALONE_PROCESS: std::sync::OnceLock<()> = std::sync::OnceLock::new();

/// Whether this process is the standalone agent-mail binary (marker set).
pub fn is_standalone() -> bool {
    STANDALONE_PROCESS.get().is_some()
}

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
        let quiet = needs_quiet && running.is_empty() && rig::contention(&[], &[]).quiet();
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
        let start = admit(&queue, &running, &capacity, quiet, cooled, &quotas);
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

    fn ensure_kicker(&self) -> Result<()> {
        let pid_path = self.home().join("jobs").join("kicker.pid");
        let alive = fs::read_to_string(&pid_path)
            .ok()
            .and_then(|pid| pid.trim().parse::<u32>().ok())
            .is_some_and(crate::process_alive);
        if alive {
            return Ok(());
        }
        self.spawn_detached(&["rig", "kick"], "kicker")
    }

    /// Body of the kicker: re-run the scheduler until nothing is queued.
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
            fs::rename(&starting, &queued).ok();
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
            // registration itself — the admin-gated end-of-job delete no
            // longer leaves permanent residue. The /run below starts the
            // work immediately; the trigger is the safety net (a stray re-fire
            // of `rig exec <id>` on a job that already started is a no-op —
            // its `.starting` claim file is gone), and StartBoundary stays
            // beyond the run so the /run instance is never doubled.
            let now = chrono::Utc::now();
            // `rig kick` loops until the queue drains (it is re-armed by the
            // next scheduler pass if the boundary ever catches it — the task
            // name is fixed, so each spawn overwrites the one entry);
            // `rig exec <id>` runs the job to its timeout, bounded by the
            // PT72H execution limit.
            let end_boundary = match args.get(1) {
                Some(&"kick") => now + chrono::Duration::hours(8),
                _ => now + chrono::Duration::hours(73),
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
        command.spawn().context("starting a detached agent-mail")?;
        Ok(())
    }

    /// The detached executor: runs one claimed job to the end.
    // agent-mail is a runtime-free std binary; the smol-preferring lint targets async gpui code.
    #[allow(clippy::disallowed_methods)]
    pub fn execute_job(&self, id: &str) -> Result<()> {
        validate_name(id)?;
        let running_dir = self.jobs_dir("running");
        let starting = running_dir.join(format!("{id}.starting"));
        let record_path = running_dir.join(format!("{id}.json"));
        let spec: JobSpec = read_json(&starting).context("job is not waiting to start")?;
        let mut record = JobRecord {
            spec,
            executor_pid: std::process::id(),
            child_pid: None,
            started_at: now(),
            ended_at: None,
            outcome: None,
            exit_code: None,
            poisoned: Vec::new(),
            poison_last_seen: None,
            vm_exempt: Vec::new(),
            vm_shared: Vec::new(),
            environment: None,
            measured: None,
            verify_outcome: None,
        };
        // sprint!087 F1: the record lands BEFORE the claim is released — the
        // claim-to-record gap used to span the environment capture below
        // (a `rustc --version` spawn + a full process-table probe), a window
        // in which no file said the rig was taken and a scheduler pass could
        // admit shared work beside a starting exclusive job.
        write_json(&record_path, &record)?;
        fs::remove_file(&starting).ok();
        let rig_name = self.rigs().map(|rigs| rigs.self_rig).unwrap_or_default();
        let mut environment = RunEnvironment::capture(
            &rig_name,
            record.spec.worktree.as_deref(),
            record
                .spec
                .verify
                .as_ref()
                .map(|verify| verify.manifest_blake3.as_str()),
        );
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
        let log_path = self.jobs_dir("logs").join(format!("{id}.log"));
        let mut log = fs::File::create(&log_path)?;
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
                fs::write(&log_path, format!("could not start: {error}\n")).ok();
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
        let outcome = loop {
            if let Some(status) = child.try_wait()? {
                break match status.success() {
                    true => ("done", status.code()),
                    false => ("failed", status.code()),
                };
            }
            if cancel_path.exists() {
                kill_tree(child.id());
                child.wait().ok();
                fs::remove_file(&cancel_path).ok();
                break ("cancelled", None);
            }
            if timeout.is_some_and(|limit| started.elapsed() > limit) {
                kill_tree(child.id());
                child.wait().ok();
                break ("timeout", None);
            }
            if record.spec.lane == Lane::Exclusive && last_probe.elapsed() >= POISON_PROBE_EVERY {
                last_probe = Instant::now();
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
                let fresh = probe.poison;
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
                        .map(|poison| {
                            format!(
                                "{} (pid {}{})",
                                poison.name,
                                poison.pid,
                                poison
                                    .source
                                    .as_deref()
                                    .map(|source| format!(", {source}"))
                                    .unwrap_or_default()
                            )
                        })
                        .collect::<Vec<_>>()
                        .join(", ");
                    record.poisoned.extend(fresh);
                    record.poison_last_seen = Some(now());
                    write_json(&record_path, &record)?;
                    if first_poison {
                        self.job_mail_kind(
                            NoticeKind::Progress,
                            &record.spec,
                            format!(
                                "job {} POISONED on {rig_name}: {names} started during your exclusive run; results from now on are suspect. Still running: decide whether to keep or re-run.",
                                short(id)
                            ),
                        );
                    }
                }
            }
            std::thread::sleep(WAIT_POLL);
        };
        // The result file lives in the worktree, which is deleted below —
        // read the measured cell first so a verify run can count it.
        if outcome.0 == "done"
            && let Some(result_path) = &record.spec.result_path
        {
            record.measured = read_result_file(&cwd, result_path);
            write_json(&record_path, &record)?;
        }
        self.cleanup_worktree(checkout.as_ref());
        if record.spec.lane == Lane::Exclusive {
            fs::write(self.jobs_dir("last_exclusive_end"), now()).ok();
        }
        self.finish(record, outcome.0, outcome.1, &record_path);
        if cfg!(windows) {
            // Best-effort: with the issue-069 task shape the scheduler
            // deletes the registration itself at the EndBoundary, so a
            // failed delete here is residue-with-an-expiry-date — but it
            // must not stay silent, or boxes accumulate tasks unnoticed.
            match crate::command("schtasks")
                .args(["/delete", "/tn", &format!("agent-mail-{id}"), "/f"])
                .stderr(Stdio::piped())
                .stdout(Stdio::null())
                .status()
            {
                Ok(status) if status.success() => {}
                Ok(status) => eprintln!(
                    "[jobs] schtasks /delete agent-mail-{id} failed: {status}; the task \
                     self-expires via its EndBoundary"
                ),
                Err(error) => eprintln!(
                    "[jobs] schtasks /delete agent-mail-{id} failed: {error}; the task \
                     self-expires via its EndBoundary"
                ),
            }
        }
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
        let summary = format!(
            "job {} {} on {rig_name} (exit {}){}: {}{poison}{vm_shared}{verify}\nlog: {}\n--- log tail ---\n{}",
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

    /// Issue 076 — a progress notice (STARTED, first POISON on a still-running
    /// job) is information, not a decision point: it rides `MailMode::Fyi`,
    /// which the Claude Stop hook never wakes a session for — it lands at the
    /// next tool/prompt boundary for free. Only the terminal notice keeps the
    /// spec's mode. Before this, every job woke its owner up to three times.
    fn job_mail_kind(&self, kind: NoticeKind, spec: &JobSpec, body: String) {
        let mode = notice_mode(kind, spec.notify_mode);
        self.job_mail_with_mode(mode, spec, body);
    }

    fn job_mail_with_mode(&self, mode: MailMode, spec: &JobSpec, body: String) {
        let Some(notify) = &spec.notify else {
            return;
        };
        let Ok(to) = Address::parse(notify) else {
            return;
        };
        // Issue 061 — the delivery fallback: a job end-mail addressed to an
        // inbox that has NEVER existed on the target rig dies unseen (the
        // 6a300a3e class — 26 h of work, no notification). Rewrite those to
        // the rig's catch-all with a disclosure note; a dark rig (probe
        // unreachable) delivers as addressed — the outbox retry owns
        // reachability. An existing inbox delivers as addressed even when
        // its session is dead: that is the boss sweep's known food, and a
        // real addressee's history must not be silently rerouted.
        let (to, body) = match self.notify_target_lives(notify) {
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
        let Some(entry) = rigs.rigs.get(rig) else {
            return None;
        };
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

    // agent-mail is a runtime-free std binary; the smol-preferring lint targets async gpui code.
    #[allow(clippy::disallowed_methods)]
    fn prepare_worktree(&self, spec: &JobSpec) -> Result<(Option<PathBuf>, Option<Checkout>)> {
        let Some(target) = &spec.worktree else {
            return Ok((spec.cwd.clone().map(PathBuf::from), None));
        };
        let (repo, _sha) = target
            .split_once('@')
            .context("--worktree needs repo@sha")?;
        validate_name(repo)?;
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .context("no home directory")?;
        self.prepare_worktree_under(
            spec,
            &[PathBuf::from(&home).join("git"), PathBuf::from("E:/git")],
        )
    }

    // The roots parameter exists for tests: real lookup reads $HOME, and
    // process-global env mutation under a parallel harness is not allowed.
    // agent-mail is a runtime-free std binary; the smol-preferring lint targets async gpui code.
    #[allow(clippy::disallowed_methods)]
    fn prepare_worktree_under(
        &self,
        spec: &JobSpec,
        roots: &[PathBuf],
    ) -> Result<(Option<PathBuf>, Option<Checkout>)> {
        let worktree = spec
            .worktree
            .as_deref()
            .context("--worktree needs repo@sha")?;
        let primary = mirror::Target::parse(worktree).context("--worktree needs repo@sha")?;
        let repo = primary.repo.as_str();
        // The sibling cap is a submit-side gate (`--allow-big-mirror` is not on
        // the wire); everything structural is re-checked here, because a spec
        // can arrive from any build.
        let siblings = match &spec.mirror {
            Some(mirror) => {
                mirror::validate(Some(worktree), mirror, true).context("preparing the worktree")?
            }
            None => Vec::new(),
        };
        let find_repo = |name: &str| {
            roots
                .iter()
                .map(|root| root.join(name))
                .find(|path| path.join(".git").exists())
                .with_context(|| format!("repo {name} not found under the git roots"))
        };
        let repo_path = find_repo(repo)?;
        let id8: String = spec.id.chars().take(8).collect();
        // Issue 087: fleet repos resolve siblings by relative path
        // (`../seal-std`, `../../riir-shader`), which resolve against the
        // worktree's location — under the temp dir there are no siblings.
        // Beside the source repo, `../<sibling>` reaches the real checkouts.
        //
        // Issue 095: a MIRROR changes that layout instead of adding to it.
        // Primary and siblings all go under one per-job root as `<root>/<repo>`,
        // so `../lib` from the primary lands on the mirrored `lib` — and a dep
        // that climbs further (`../../live`) is caught below, never resolved.
        let repo_parent = repo_path.parent().context("repo parent")?;
        let root = match siblings.is_empty() {
            true => None,
            false => Some(repo_parent.join(format!(".agent-mail-mirror-{id8}"))),
        };
        let worktree_path = |name: &str| match &root {
            Some(root) => root.join(name),
            None => repo_parent.join(format!("{name}-job-{id8}")),
        };
        let primary_path = worktree_path(repo);
        anyhow::ensure!(
            !primary_path.exists(),
            "worktree path {} already exists; remove it (or a crashed job's debris) and retry",
            primary_path.display()
        );
        // A mirror's worktrees are all inside its root, so one check on the
        // root is what keeps a crashed job's mirror from being built into.
        if let Some(root) = &root {
            anyhow::ensure!(
                !root.exists(),
                "mirror root {} already exists; remove it (or a crashed job's debris) and retry",
                root.display()
            );
        }

        // Primary first, then each sibling in declared order. Every worktree
        // that lands is recorded, so whatever fails later takes them all back.
        let mut added: Vec<Worktree> = Vec::new();
        let mut mirrored: Vec<(mirror::Target, Worktree)> = Vec::new();
        let built = add_worktree(&repo_path, &primary_path, &primary.sha)
            .map(|_| {
                added.push(Worktree {
                    repo: repo_path.clone(),
                    path: primary_path.clone(),
                })
            })
            .and_then(|_| {
                siblings.iter().try_for_each(|target| {
                    let sibling_repo = find_repo(&target.repo)?;
                    let path = worktree_path(&target.repo);
                    add_worktree(&sibling_repo, &path, &target.sha)?;
                    added.push(Worktree {
                        repo: sibling_repo.clone(),
                        path: path.clone(),
                    });
                    mirrored.push((
                        target.clone(),
                        Worktree {
                            repo: sibling_repo,
                            path,
                        },
                    ));
                    Ok(())
                })
            });
        // The isolation guarantee (condition 2), asked only once the whole
        // mirror exists: nothing the primary's manifest names may point out
        // of it. A plain worktree has no mirror to stay inside.
        let outcome = built
            .and_then(|_| ensure_isolated(root.as_deref(), &primary_path, repo, &siblings))
            .map(|_| Checkout {
                repo: repo_path,
                path: primary_path.clone(),
                siblings: mirrored,
                root: root.clone(),
            });
        let checkout = match outcome {
            Ok(checkout) => checkout,
            Err(error) => {
                // Rollback (condition 5): whatever landed goes away, root last.
                remove_worktrees(added.drain(..));
                if let Some(root) = &root {
                    fs::remove_dir_all(root).ok();
                }
                return Err(error);
            }
        };
        // A mirror's cwd is its ROOT — `cd <repo>` works from there; a plain
        // worktree's cwd is the worktree itself (issue 093).
        let cwd_base = root.unwrap_or_else(|| primary_path.clone());
        let cwd = match &spec.cwd {
            Some(sub) => cwd_base.join(sub),
            None => cwd_base,
        };
        Ok((Some(cwd), Some(checkout)))
    }

    // agent-mail is a runtime-free std binary; the smol-preferring lint targets async gpui code.
    #[allow(clippy::disallowed_methods)]
    fn cleanup_worktree(&self, worktree: Option<&Checkout>) {
        let Some(checkout) = worktree else {
            return;
        };
        remove_worktrees(checkout.worktrees());
        // The mirror root goes last: it is the cwd, and holds every `.target`.
        if let Some(root) = &checkout.root {
            fs::remove_dir_all(root).ok();
        }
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
        validate_name(id)?;
        anyhow::ensure!(
            est_secs.is_some() || urgent.is_some(),
            "nothing to set: pass --est and/or --urgent/--deurgent"
        );
        let id = &resolve_job_id(&self.jobs_dir(""), id)?;
        let queued = self.jobs_dir("queue").join(format!("{id}.json"));
        let mut spec: JobSpec = read_json(&queued).with_context(|| {
            format!("no queued job {id} on this rig (running jobs cannot be re-tiered)")
        })?;
        if let Some(secs) = est_secs {
            spec.est_secs = Some(secs);
        }
        if let Some(urgent) = urgent {
            spec.urgent = urgent;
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
            "re-tiered queued job {} (est {}, {}urgent): now #{position} in the queue",
            short(id),
            spec.est_secs.map_or_else(|| "-".into(), format_secs),
            match spec.urgent {
                true => "",
                false => "not ",
            }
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
                anyhow::ensure!(
                    spec.lane == Lane::Exclusive || free >= spec.needs.cores,
                    "rig {name} has {free:.1} free cores, job needs {}",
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
            result = self.ssh_lines(route, &command, "queued ").map(|_| ());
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

    /// A worktree job may only run where `~/git/<repo>` resolves each of its
    /// revisions. Asked ON the target — over SSH, or locally when the target
    /// is this rig — in ONE bounded probe for the whole list (primary first,
    /// then every `--mirror` sibling), so a refusal names the entry that
    /// failed. Every name and revision is validated before it is interpolated
    /// and quoted after (issue 095: the probe used to interpolate unquoted and
    /// never check the sha at all).
    pub fn ensure_worktree_resolvable(
        &self,
        target: &str,
        worktree: &str,
        mirror: Option<&str>,
    ) -> Result<()> {
        self.probe_resolvable_with(target, worktree, mirror, mirror::REMOTE_GIT_ROOT)
    }

    /// [`Self::ensure_worktree_resolvable`] against a chosen git root: the
    /// root is a shell expression evaluated where the probe runs, which lets
    /// tests point the local lane at a fixture instead of `$HOME/git`.
    fn probe_resolvable_with(
        &self,
        target: &str,
        worktree: &str,
        mirror: Option<&str>,
        git_root: &str,
    ) -> Result<()> {
        let targets = mirror::resolve_targets(worktree, mirror)?;
        let command = mirror::probe_command(&targets, git_root)?;
        let rigs = self.rigs()?;
        let rig = rigs.rigs.get(target).context("unknown target rig")?;
        let lines = if target == rigs.self_rig {
            // agent-mail is a runtime-free std binary; the smol-preferring lint targets async gpui code.
            #[allow(clippy::disallowed_methods)]
            let output = shell(&command).output()?;
            String::from_utf8_lossy(&output.stdout)
                .lines()
                .map(str::to_string)
                .collect()
        } else {
            let mut lines = Err(anyhow!("rig {target} has no ssh route"));
            for route in &rig.ssh {
                lines = self.ssh_lines(route, &command, mirror::PROBE_END);
                if lines.is_ok() {
                    break;
                }
            }
            lines.context(format!(
                "rig {target} is unreachable — cannot verify the worktree there"
            ))?
        };
        mirror::probe_verdict(&lines, &targets, target)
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

    /// Cancels a queued or running job on this rig.
    pub fn cancel_job(&self, id: &str) -> Result<String> {
        validate_name(id)?;
        let id = &resolve_job_id(&self.jobs_dir(""), id)?;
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
            return Ok(format!("cancelled queued job {id}"));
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
                "cancelled stranded job {id} (its executor never started)"
            ));
        }
        anyhow::ensure!(running.exists(), "no queued or running job {id} here");
        fs::write(running_dir.join(format!("{id}.cancel")), now())?;
        Ok(format!("cancelling running job {id}"))
    }

    pub fn job_log(&self, id: &str, lines: usize) -> Result<String> {
        validate_name(id)?;
        let id = resolve_job_id(&self.jobs_dir(""), id)?;
        let log_path = self.jobs_dir("logs").join(format!("{id}.log"));
        let text = fs::read_to_string(&log_path).with_context(|| {
            format!(
                "job {id} is known but has no log at {} (purged? pass the full uuid from the end mail)",
                log_path.display()
            )
        })?;
        let all: Vec<&str> = text.lines().collect();
        Ok(all[all.len().saturating_sub(lines)..].join("\n"))
    }

    /// `rig log` / `rig cancel` / `rig set` against any rig: locally, or over
    /// SSH.
    pub fn job_on_rig(&self, rig_name: &str, id: &str, action: JobAction) -> Result<String> {
        let rigs = self.rigs()?;
        if rig_name == rigs.self_rig {
            return match action {
                JobAction::Log(lines) => self.job_log(id, lines),
                JobAction::Cancel => self.cancel_job(id),
                JobAction::Set { est_secs, urgent } => self.set_job_est(id, est_secs, urgent),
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
            JobAction::Cancel => format!("rig cancel-local {id}"),
            JobAction::Set { est_secs, urgent } => {
                let mut parts = vec!["rig".to_string(), "set-local".into(), id.to_string()];
                if let Some(secs) = est_secs {
                    parts.push("--est".into());
                    parts.push(format_secs(secs));
                }
                match urgent {
                    Some(true) => parts.push("--urgent".into()),
                    Some(false) => parts.push("--deurgent".into()),
                    None => {}
                }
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
                    "{} {:?} {} min{} · {}{} · for {}{}",
                    short(&record.spec.id),
                    record.spec.lane,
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
                    )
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
                needs_cores: Some(record.spec.needs.cores),
                needs_caps: record.spec.needs.caps.clone(),
                movable: record.spec.movable,
                tenant: record.spec.tenant.clone(),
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
        let head_block = queued
            .first()
            .filter(|head| head.lane == Lane::Shared)
            .and_then(|head| {
                blocking_axis(&head.needs, &render_capacity(), &reserved)
                    .map(|axis| format!(" · BLOCKED: {axis}"))
            });
        for (position, spec) in queued.iter().enumerate() {
            let tier = job_tier(spec.est_secs);
            let est = spec.est_secs.map_or_else(|| "-".to_string(), format_secs);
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
                    "#{} {} {:?}{} · {}{} · est {} · {}{} · for {}{}",
                    position + 1,
                    short(&spec.id),
                    spec.lane,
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
                needs_cores: Some(spec.needs.cores),
                needs_caps: spec.needs.caps.clone(),
                movable: spec.movable,
                tenant: spec.tenant.clone(),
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
                if let Some(tenant) = read_json::<DoneTenant>(&path)
                    .and_then(|done| done.spec.tenant)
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

/// What to print in the job log's `# cwd:` line (issue 093): the job's own
/// cwd when set, otherwise the executor's — the directory a bare relative
/// path in the script would resolve against.
fn effective_cwd(job_cwd: Option<&std::path::Path>) -> String {
    match job_cwd {
        Some(cwd) => cwd.display().to_string(),
        None => std::env::current_dir()
            .map(|dir| dir.display().to_string())
            .unwrap_or_else(|_| "(unknown)".to_string()),
    }
}

/// The tool prefixes a macOS rig installs into that a non-login ssh session
/// (the path `rig kick` starts the executor through) leaves off PATH.
/// Measured 2026-12-02 on amo: the executor PATH was
/// `~/.local/bin:~/.cargo/bin:/usr/bin:/bin:/usr/sbin:/sbin`, so every job's
/// `just` (Homebrew, `/opt/homebrew/bin`) died `command not found` — four
/// seal-sprints s281 re-gates read red on the excluded-tool legs for it.
/// The launchd plists already carry these prefixes; this matches them.
const MACOS_TOOL_PREFIXES: [&str; 2] = ["/opt/homebrew/bin", "/usr/local/bin"];

/// The PATH a job is spawned with: the executor's own, plus each standard
/// macOS tool prefix that is missing, appended (never prepended — the
/// executor's own order keeps precedence). `None` = leave PATH untouched.
fn job_path(current: Option<&std::ffi::OsStr>, macos: bool) -> Option<std::ffi::OsString> {
    if !macos {
        return None;
    }
    let mut dirs: Vec<std::path::PathBuf> = current
        .map(|path| std::env::split_paths(path).collect())
        .unwrap_or_default();
    let before = dirs.len();
    for prefix in MACOS_TOOL_PREFIXES {
        if !dirs.iter().any(|dir| dir == std::path::Path::new(prefix)) {
            dirs.push(prefix.into());
        }
    }
    if dirs.len() == before {
        return None;
    }
    std::env::join_paths(dirs).ok()
}

/// Whether a first argv element only means something to a shell: whitespace
/// (sprint!058's pre-split compound) or an unexpanded `$VAR` / leading `~`.
/// A direct spawn passes those bytes literally and ENOENTs (2026-12-01:
/// `$HOME/i1243-chain.sh` and the watchdog's own `~/.cargo/bin/agent-mail rig
/// sync` both died "could not start" on bmo with the files present).
fn needs_shell(first: &str) -> bool {
    first.contains(char::is_whitespace) || first.contains('$') || first.starts_with('~')
}

fn shell_command(argv: &[String]) -> Command {
    match argv {
        // sprint!058: a first element holding whitespace can never start a
        // process directly, but it IS the recorded workaround's shape (the
        // whole compound quoted as one argument) - shell it, exactly like
        // the single-element form, instead of failing with a bare ENOENT.
        [single] if needs_shell(single) => shell(single),
        [first, rest @ ..] if needs_shell(first) => {
            let mut joined = first.clone();
            for part in rest {
                joined.push(' ');
                joined.push_str(part);
            }
            shell(&joined)
        }
        _ => {
            let mut command = crate::command(&argv[0]);
            command.args(&argv[1..]);
            command
        }
    }
}

/// The refusal for a plain `--worktree` job whose command does a relative
/// `cd <repo>` (issue 093's cwd contract; the sprint!320 residual). Its cwd IS
/// the worktree root — the repo tree itself — so `cd <repo>` cannot resolve and
/// the job dies on the rig, opaquely, seconds after starting. `None` when the
/// job is fine: no worktree, nothing matched, or a mirror is set (there the cwd
/// is the mirror ROOT and `cd <repo>` is exactly right).
pub fn dead_relative_cd_refusal(
    argv: &[String],
    worktree: Option<&str>,
    mirror: Option<&str>,
) -> Option<String> {
    if mirror.is_some() {
        return None;
    }
    let repo = mirror::Target::parse(worktree?).ok()?.repo;
    let target = dead_relative_cd(argv, &repo)?;
    Some(format!(
        "cwd is the worktree root (the {repo} tree itself), so `cd {target}` cannot resolve — \
         the job would die on the rig the moment it starts. Drop `cd {target}` (pass --cwd DIR \
         to reach a subdirectory), or pin the siblings and `cd <repo>` from the mirror root \
         with --mirror"
    ))
}

/// One word of a shell script: its text with quotes removed, and whether it
/// sits at a command position — where a builtin such as `cd` could be written.
struct ScriptWord {
    text: String,
    at_command: bool,
}

/// The operators that end a command in a POSIX shell.
const OPERATORS: [char; 7] = [';', '&', '|', '(', ')', '{', '}'];

/// Splits `script` into the words a POSIX shell would see — a quoted run is one
/// word, even across spaces — and marks the words that begin a command: at the
/// start, after an operator or a newline, or after a keyword, assignment, or
/// `!`. A `cd` inside quotes or a comment is therefore never a command.
///
/// A scanner, not a parser: a heredoc body and a `case` pattern are read as
/// ordinary lines, which can only err toward refusing.
fn script_words(script: &str) -> Vec<ScriptWord> {
    let mut words = Vec::new();
    let mut rest = script;
    let mut at_command = true;
    while let Some(character) = rest.chars().next() {
        if character.is_whitespace() || OPERATORS.contains(&character) {
            at_command |= character == '\n' || OPERATORS.contains(&character);
            rest = &rest[character.len_utf8()..];
        } else if character == '#' {
            // A comment runs to the end of its line.
            match rest.find('\n') {
                Some(newline) => {
                    at_command = true;
                    rest = &rest[newline + 1..];
                }
                None => break,
            }
        } else {
            let (text, after) = quoted_word(rest);
            words.push(ScriptWord { at_command, text });
            at_command = is_command_prefix(&words.last().map_or("", |word| word.text.as_str()));
            rest = after;
        }
    }
    words
}

/// Reads one word from the head of `rest`: up to unquoted whitespace or an
/// operator, quotes removed and `\` escapes honored. Returns it and the rest
/// of the script.
fn quoted_word(rest: &str) -> (String, &str) {
    fn advance(text: &mut String, rest: &mut &str, character: char) {
        text.push(character);
        *rest = &rest[character.len_utf8()..];
    }
    let mut text = String::new();
    let mut rest = rest;
    while let Some(character) = rest.chars().next() {
        match character {
            '\'' | '"' => {
                rest = &rest[1..];
                while let Some(inner) = rest.chars().next() {
                    if inner == character {
                        rest = &rest[1..];
                        break;
                    }
                    if inner == '\\' && character == '"' {
                        rest = &rest[1..];
                        if let Some(escaped) = rest.chars().next() {
                            advance(&mut text, &mut rest, escaped);
                        }
                    } else {
                        advance(&mut text, &mut rest, inner);
                    }
                }
            }
            '\\' => {
                rest = &rest[1..];
                if let Some(escaped) = rest.chars().next() {
                    advance(&mut text, &mut rest, escaped);
                }
            }
            character if character.is_whitespace() || OPERATORS.contains(&character) => break,
            character => advance(&mut text, &mut rest, character),
        }
    }
    (text, rest)
}

/// Whether a command may still follow this word: a keyword or prefix that takes
/// one (`then`, `!`, `sudo`, `env`, …), or an environment assignment.
fn is_command_prefix(word: &str) -> bool {
    const PREFIXES: [&str; 12] = [
        "then", "do", "else", "!", "time", "command", "builtin", "env", "sudo", "nice", "nohup",
        "exec",
    ];
    PREFIXES.contains(&word)
        || word.split_once('=').is_some_and(|(name, _)| {
            !name.is_empty()
                && !name.starts_with(|character: char| character.is_ascii_digit())
                && name
                    .chars()
                    .all(|character| character.is_ascii_alphanumeric() || character == '_')
        })
}

/// A POSIX shell, by the last path component (`sh`, `/bin/bash`, …).
fn is_shell(word: &str) -> bool {
    matches!(
        word.rsplit('/').next(),
        Some("sh" | "bash" | "dash" | "zsh" | "ksh" | "ash")
    )
}

/// A shell's short-flag cluster carrying `c` (`-c`, `-lc`): the next word is a
/// script. Long options (`--norc`) and non-`c` clusters are not.
fn is_command_flag(word: &str) -> bool {
    word.strip_prefix('-').is_some_and(|flags| {
        !flags.starts_with('-')
            && flags.contains('c')
            && flags
                .chars()
                .all(|character| character.is_ascii_alphabetic())
    })
}

/// A short flag without `c` (`-l`, `-e`), skipped on the way to `-c`.
fn is_plain_flag(word: &str) -> bool {
    word.strip_prefix('-').is_some_and(|flags| {
        !flags.is_empty()
            && !flags.starts_with('-')
            && flags
                .chars()
                .all(|character| character.is_ascii_alphabetic())
    }) && !is_command_flag(word)
}

/// The script a shell word at `index` runs with `-c`, when there is one.
fn shell_script(words: &[ScriptWord], index: usize) -> Option<String> {
    let mut flag = index + 1;
    while words.get(flag).is_some_and(|next| !next.at_command) {
        let candidate = words[flag].text.as_str();
        if is_command_flag(candidate) {
            return words
                .get(flag + 1)
                .filter(|next| !next.at_command)
                .map(|next| next.text.clone());
        }
        if !is_plain_flag(candidate) {
            return None;
        }
        flag += 1;
    }
    None
}

/// The `cd <target>` in `argv` that would run into `repo` from a directory
/// that already IS `repo`'s tree, if there is one.
///
/// Deliberately incomplete, and only ever in the safe direction: what it
/// misses dies on the rig exactly as it does today, while what it catches
/// would have. Not seen: a shell behind a wrapper's option ARGUMENT (`nice -n
/// 5 sh -c …`), a shell running a FILE, backtick substitution, `pushd`, and
/// a `cd` guarded by `if`/`while` (not instant death).
fn dead_relative_cd(argv: &[String], repo: &str) -> Option<String> {
    // What the executor hands to a shell, per `shell_command`: the single
    // element, the joined line, or — for a direct spawn — the `-c` script of a
    // shell named in the argv (`bash -lc "cd app && …"`). An argv with no shell
    // in it can never run `cd`, so its other words are not read as script.
    let words = match argv {
        [single] if needs_shell(single) => script_words(single),
        [first, rest @ ..] if needs_shell(first) => {
            let joined = std::iter::once(first.as_str())
                .chain(rest.iter().map(String::as_str))
                .collect::<Vec<_>>()
                .join(" ");
            script_words(&joined)
        }
        _ => {
            // Each element is one word. A wrapper (`env`, `sudo`) or an
            // assignment hands the command position on to what follows.
            let mut words = Vec::new();
            let mut at_command = true;
            for text in argv {
                words.push(ScriptWord {
                    text: text.clone(),
                    at_command,
                });
                at_command = is_command_prefix(text);
            }
            words
        }
    };
    dead_relative_cd_in(&words, repo, 0)
}

/// Nesting is bounded only against pathological input: each level scans a
/// strict substring, so it ends on its own.
const MAX_SCRIPT_DEPTH: usize = 4;

fn dead_relative_cd_in(words: &[ScriptWord], repo: &str, depth: usize) -> Option<String> {
    if depth > MAX_SCRIPT_DEPTH {
        return None;
    }
    for (index, word) in words.iter().enumerate() {
        if !word.at_command {
            continue;
        }
        if is_shell(&word.text)
            && let Some(script) = shell_script(words, index)
            && let Some(hit) = dead_relative_cd_in(&script_words(&script), repo, depth + 1)
        {
            return Some(hit);
        }
        if word.text != "cd" {
            continue;
        }
        // Options (`-L`, `--`) are skipped; a bare `-` is an operand (the
        // previous directory), not an option.
        let mut operand = index + 1;
        while words
            .get(operand)
            .is_some_and(|next| !next.at_command && next.text.starts_with('-') && next.text != "-")
        {
            operand += 1;
        }
        let Some(target) = words
            .get(operand)
            .filter(|next| !next.at_command)
            .map(|next| next.text.trim_start_matches("./"))
        else {
            continue;
        };
        if target == repo || target.starts_with(&format!("{repo}/")) {
            return Some(target.to_string());
        }
    }
    None
}

#[cfg(windows)]
fn shell(line: &str) -> Command {
    use std::os::windows::process::CommandExt as _;
    // cmd.exe parses its own command line and does not understand the \"
    // escaping `arg` applies, which mangled quoted paths ("%USERPROFILE%\…"),
    // so the line is passed through untouched.
    let mut command = crate::command("cmd");
    command.raw_arg("/S /C \"").raw_arg(line).raw_arg("\"");
    command
}

#[cfg(not(windows))]
fn shell(line: &str) -> Command {
    let mut command = crate::command("sh");
    command.arg("-c").arg(line);
    command
}

// agent-mail is a runtime-free std binary; the smol-preferring lint targets async gpui code.
#[allow(clippy::disallowed_methods)]
fn kill_tree(pid: u32) {
    #[cfg(unix)]
    {
        // The job runs in its own process group (pgid = its pid).
        if let Ok(group) = libc::pid_t::try_from(pid) {
            // SAFETY: signalling a process group we created.
            unsafe {
                libc::kill(-group, libc::SIGTERM);
            }
            std::thread::sleep(Duration::from_secs(5));
            // SAFETY: as above; a group already gone just returns ESRCH.
            unsafe {
                libc::kill(-group, libc::SIGKILL);
            }
        }
    }
    #[cfg(windows)]
    {
        crate::command("taskkill")
            .args(["/T", "/F", "/PID", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .ok();
    }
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
    /// STARTED / first POISON while still running — informational.
    Progress,
    /// DONE / FAILED / CANCELLED / TIMEOUT — the owner's decision point.
    Terminal,
}

fn notice_mode(kind: NoticeKind, configured: MailMode) -> MailMode {
    match kind {
        NoticeKind::Progress => MailMode::Fyi,
        NoticeKind::Terminal => configured,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn job_path_appends_missing_macos_tool_prefixes_only() {
        use super::job_path;
        use std::ffi::OsStr;
        // The measured amo executor PATH: both prefixes missing → appended, own order first.
        let amo = "/Users/k/.local/bin:/Users/k/.cargo/bin:/usr/bin:/bin:/usr/sbin:/sbin";
        assert_eq!(
            job_path(Some(OsStr::new(amo)), true).unwrap(),
            OsStr::new(&format!("{amo}:/opt/homebrew/bin:/usr/local/bin")),
        );
        // Already present (any position) → untouched.
        let full = "/opt/homebrew/bin:/usr/bin:/usr/local/bin";
        assert_eq!(job_path(Some(OsStr::new(full)), true), None);
        // No PATH at all → the prefixes alone.
        assert_eq!(
            job_path(None, true).unwrap(),
            OsStr::new("/opt/homebrew/bin:/usr/local/bin"),
        );
        // Not macOS → never touched.
        assert_eq!(job_path(Some(OsStr::new(amo)), false), None);
    }

    #[test]
    fn progress_notices_never_wake_terminal_keeps_configured_mode() {
        use super::{NoticeKind, notice_mode};
        for configured in [MailMode::Urgent, MailMode::Steering, MailMode::Fyi] {
            assert_eq!(notice_mode(NoticeKind::Progress, configured), MailMode::Fyi);
            assert_eq!(notice_mode(NoticeKind::Terminal, configured), configured);
        }
    }

    use super::*;
    use crate::verify::{Baseline, BaselineNumber};

    /// The no-tenant-configureation baseline for `admit` (issue 088): what
    /// every call passed before quotas existed.
    const NO_QUOTAS: crate::tenant::TenantQuotas = BTreeMap::new();

    fn job(id: &str, lane: Lane, cores: f64) -> JobSpec {
        JobSpec {
            id: id.into(),
            lane,
            title: id.into(),
            argv: vec!["true".into()],
            payload_declared: Vec::new(),
            cwd: None,
            needs: Needs {
                cores,
                mem_gb: 1.0,
                ..Needs::default()
            },
            key: None,
            notify: None,
            notify_mode: MailMode::Queued,
            timeout_secs: None,
            worktree: None,
            mirror: None,
            verify: None,
            result_path: None,
            est_secs: None,
            urgent: false,
            movable: false,
            moved_from: None,
            tenant: None,
            submitted_at: now(),
        }
    }

    fn capacity(cores: f64, load: f64) -> Capacity {
        Capacity {
            cores,
            load1: Some(load),
            mem_free_gb: Some(64.0),
            gpu_free_gb: None,
        }
    }

    #[test]
    fn shared_jobs_admit_by_resources_and_backfill() {
        let queue = [
            job("a", Lane::Shared, 8.0),
            job("b", Lane::Shared, 20.0),
            job("c", Lane::Shared, 4.0),
        ];
        // 16 cores, load 2: a (8) fits, b (20) cannot, c (4) backfills.
        assert_eq!(
            admit(&queue, &[], &capacity(16.0, 2.0), false, true, &NO_QUOTAS),
            vec!["a", "c"]
        );
        // Declared reservations count even before the load shows them.
        let running = [job("r", Lane::Shared, 12.0)];
        assert_eq!(
            admit(
                &queue,
                &running,
                &capacity(16.0, 0.0),
                false,
                true,
                &NO_QUOTAS
            ),
            vec!["c"]
        );
    }

    #[test]
    fn exclusive_waits_for_an_empty_quiet_cooled_rig_and_blocks_the_line() {
        let queue = [job("x", Lane::Exclusive, 1.0), job("s", Lane::Shared, 1.0)];
        let idle = capacity(16.0, 0.0);
        assert_eq!(admit(&queue, &[], &idle, true, true, &NO_QUOTAS), vec!["x"]);
        assert!(
            admit(&queue, &[], &idle, false, true, &NO_QUOTAS).is_empty(),
            "not quiet: nothing starts, not even the shared job behind it"
        );
        assert!(
            admit(&queue, &[], &idle, true, false, &NO_QUOTAS).is_empty(),
            "still cooling down"
        );
        let running = [job("r", Lane::Shared, 1.0)];
        assert!(
            admit(&queue, &running, &idle, true, true, &NO_QUOTAS).is_empty(),
            "waits for running jobs to drain"
        );
        // A shared job AHEAD of the exclusive one may still start.
        let queue = [job("s", Lane::Shared, 1.0), job("x", Lane::Exclusive, 1.0)];
        assert_eq!(admit(&queue, &[], &idle, true, true, &NO_QUOTAS), vec!["s"]);
        // While an exclusive job runs, nothing else does.
        let running = [job("x0", Lane::Exclusive, 1.0)];
        assert!(
            admit(
                &[job("s", Lane::Shared, 1.0)],
                &running,
                &idle,
                true,
                true,
                &NO_QUOTAS
            )
            .is_empty()
        );
    }

    #[test]
    fn gpu_free_falls_back_to_unified_memory_on_macos() {
        let nvidia = [crate::rig::Gpu {
            name: "RTX".into(),
            util_pct: 0.0,
            mem_used_gb: 4.0,
            mem_total_gb: 24.0,
        }];
        // Discrete GPU wins over the unified-memory number.
        assert_eq!(
            crate::rig::gpu_free_from(&nvidia, true, Some(77.0)),
            Some(20.0)
        );
        // macOS with no discrete GPU: free RAM IS free GPU (issue 079).
        assert_eq!(crate::rig::gpu_free_from(&[], true, Some(77.0)), Some(77.0));
        assert_eq!(crate::rig::gpu_free_from(&[], true, None), None);
        // Not macOS, no discrete GPU: None (the silent-wait class the
        // enqueue refusal covers).
        assert_eq!(crate::rig::gpu_free_from(&[], false, Some(77.0)), None);
        assert_eq!(
            crate::rig::gpu_free_from(&nvidia, false, Some(77.0)),
            Some(20.0)
        );
    }

    #[test]
    fn gpu_ask_against_an_incapable_rig_refuses_at_enqueue() {
        // The measured incident: `--gpu-mem 12` queued 5 h on a quiet rig.
        assert!(ensure_gpu_ask_servable(12.0, false).is_err());
        // Capable rigs (macOS unified memory, nvidia-smi) accept it.
        assert!(ensure_gpu_ask_servable(12.0, true).is_ok());
        // No ask: never refused, capable or not.
        assert!(ensure_gpu_ask_servable(0.0, false).is_ok());
        let error = format!("{}", ensure_gpu_ask_servable(12.0, false).unwrap_err());
        assert!(error.contains("--gpu-mem"), "{error}");
    }

    #[test]
    fn blocking_axis_names_cores_memory_then_gpu() {
        let mut gpu_job = job("g", Lane::Shared, 1.0);
        gpu_job.needs.gpu_mem_gb = 10.0;
        gpu_job.needs.mem_gb = 4.0;
        // GPU ask vs None reads gpu-memory only when cores/memory pass.
        assert_eq!(
            blocking_axis(&gpu_job.needs, &capacity(16.0, 0.0), &Needs::default()),
            Some("gpu-memory")
        );
        // Cores blocks first.
        assert_eq!(
            blocking_axis(&gpu_job.needs, &capacity(16.0, 16.0), &Needs::default()),
            Some("cores")
        );
        // Memory blocks before GPU.
        let mut tight = capacity(16.0, 0.0);
        tight.mem_free_gb = Some(2.0);
        assert_eq!(
            blocking_axis(&gpu_job.needs, &tight, &Needs::default()),
            Some("memory")
        );
        // Everything passing: no axis.
        let mut fine = capacity(16.0, 0.0);
        fine.gpu_free_gb = Some(20.0);
        assert_eq!(
            blocking_axis(&gpu_job.needs, &fine, &Needs::default()),
            None
        );
        // Reserved GPU on the running set narrows the free band.
        let reserved = Needs {
            gpu_mem_gb: 15.0,
            ..Needs::default()
        };
        assert_eq!(
            blocking_axis(&gpu_job.needs, &fine, &reserved),
            Some("gpu-memory")
        );
    }

    #[test]
    fn gpu_jobs_need_free_gpu_memory() {
        let mut gpu_job = job("g", Lane::Shared, 1.0);
        gpu_job.needs.gpu_mem_gb = 10.0;
        let mut capacity = capacity(16.0, 0.0);
        assert!(
            !fits(&gpu_job.needs, &capacity, &Needs::default()),
            "no GPU"
        );
        capacity.gpu_free_gb = Some(20.0);
        assert!(fits(&gpu_job.needs, &capacity, &Needs::default()));
        let reserved = Needs {
            gpu_mem_gb: 15.0,
            ..Needs::default()
        };
        assert!(!fits(&gpu_job.needs, &capacity, &reserved));
    }

    #[test]
    fn durations_parse() {
        assert_eq!(parse_duration("90s").unwrap(), Duration::from_secs(90));
        assert_eq!(parse_duration("2h").unwrap(), Duration::from_secs(7200));
        assert!(parse_duration("5").is_err());
        assert!(parse_duration("5w").is_err());
    }

    #[test]
    fn secs_format_round_trips_through_parse_duration() {
        for secs in [45, 60, 1_800, 3_600, 7_200, 86_400, 3 * TIER_DAYS_SECS] {
            assert_eq!(parse_duration(&format_secs(secs)).unwrap().as_secs(), secs);
        }
        assert_eq!(format_secs(45), "45s");
        assert_eq!(format_secs(1_800), "30m");
        assert_eq!(format_secs(7_200), "2h");
        assert_eq!(format_secs(3 * TIER_DAYS_SECS), "3d");
    }

    #[test]
    fn tiers_map_from_estimates() {
        assert_eq!(job_tier(None), JobTier::Hours);
        assert_eq!(job_tier(Some(0)), JobTier::Minutes);
        assert_eq!(job_tier(Some(59)), JobTier::Minutes);
        assert_eq!(job_tier(Some(60)), JobTier::Hours);
        assert_eq!(job_tier(Some(86_399)), JobTier::Hours);
        assert_eq!(job_tier(Some(86_400)), JobTier::Days);
    }

    #[test]
    fn queue_sorts_urgent_first_then_tier_then_shortest() {
        let estimated = |id: &str, lane: Lane, est_secs: u64, submitted_at: &str| {
            let mut job = job(id, lane, 1.0);
            job.est_secs = Some(est_secs);
            job.submitted_at = submitted_at.into();
            job
        };
        let mut queue = vec![
            estimated("old-days", Lane::Exclusive, 3 * TIER_DAYS_SECS, "t1"),
            estimated("probe", Lane::Exclusive, 45, "t2"),
            estimated("canary", Lane::Exclusive, 30 * 60, "t3"),
            job("unknown", Lane::Shared, 1.0),
            estimated("sweep", Lane::Shared, 15 * 60, "t5"),
        ];
        queue[3].submitted_at = "t4".into();
        sort_queue(&mut queue);
        let ids: Vec<&str> = queue.iter().map(|job| job.id.as_str()).collect();
        // Minutes tier first, then the hour tier shortest-first (an
        // un-estimated job counts as a 1 h placeholder), days last — even
        // though the days job was submitted first.
        assert_eq!(ids, ["probe", "sweep", "canary", "unknown", "old-days"]);
    }

    #[test]
    fn urgent_jobs_jump_every_tier_and_stay_fifo() {
        let mut queue = vec![
            {
                let mut job = job("days", Lane::Exclusive, 1.0);
                job.est_secs = Some(5 * TIER_DAYS_SECS);
                job.submitted_at = "t1".into();
                job
            },
            {
                let mut job = job("probe", Lane::Exclusive, 1.0);
                job.est_secs = Some(10);
                job.submitted_at = "t2".into();
                job
            },
            {
                let mut job = job("u1", Lane::Exclusive, 1.0);
                job.urgent = true;
                job.submitted_at = "t3".into();
                job
            },
            {
                let mut job = job("u2", Lane::Shared, 1.0);
                job.urgent = true;
                job.est_secs = Some(1);
                job.submitted_at = "t4".into();
                job
            },
        ];
        sort_queue(&mut queue);
        let ids: Vec<&str> = queue.iter().map(|job| job.id.as_str()).collect();
        // Urgents run FIFO by submission (u2's tiny estimate is ignored —
        // the human approval already ranked them); everything else keeps
        // the tier order behind them.
        assert_eq!(ids, ["u1", "u2", "probe", "days"]);
    }

    #[test]
    fn set_job_est_retiers_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        fs::create_dir_all(room.jobs_dir("queue")).unwrap();
        let mut early = job("q-early", Lane::Exclusive, 1.0);
        early.est_secs = Some(30 * 60);
        early.submitted_at = "2026-11-12T01:00:00+00:00".into();
        let mut late = job("q-late", Lane::Shared, 1.0);
        late.est_secs = Some(6 * 3600);
        late.submitted_at = "2026-11-12T02:00:00+00:00".into();
        for spec in [&early, &late] {
            write_json(
                &room.jobs_dir("queue").join(format!("{}.json", spec.id)),
                spec,
            )
            .unwrap();
        }
        // A 45 s estimate plus the urgent jump puts the hour-old last job
        // first — without touching its id, key, or notify.
        let verdict = room.set_job_est("q-late", Some(45), Some(true)).unwrap();
        assert!(verdict.contains("#1 of 2"), "{verdict}");
        let spec: JobSpec = read_json(&room.jobs_dir("queue").join("q-late.json")).unwrap();
        assert_eq!(spec.est_secs, Some(45));
        assert!(spec.urgent);
        assert_eq!(spec.submitted_at, "2026-11-12T02:00:00+00:00");
        // Unknown id and no-op set are refused.
        assert!(room.set_job_est("nope", Some(45), None).is_err());
        assert!(room.set_job_est("q-late", None, None).is_err());
    }

    #[test]
    fn job_lines_decode_from_pre_structured_probes() {
        // Probes from older builds carry only `id` and `text`.
        let line: JobLine = serde_json::from_str(
            r#"{"id":"j1","text":"j1e80 Exclusive 5 min · bench · for a@m3"}"#,
        )
        .unwrap();
        assert_eq!(line.title, None);
        assert_eq!(line.lane, None);
        assert_eq!(line.position, None);
        assert_eq!(line.minutes, None);
        assert_eq!(line.notify, None);
        assert_eq!(line.poisoned, 0);
        // Newer probes carry the structured fields alongside `text`.
        let line: JobLine = serde_json::from_str(
            r#"{"id":"j1","text":"j1e80 Exclusive 5 min · bench · for a@m3",
                "title":"bench","lane":"Exclusive","minutes":5,
                "notify":"a@m3","poisoned":2}"#,
        )
        .unwrap();
        assert_eq!(line.title.as_deref(), Some("bench"));
        assert_eq!(line.lane.as_deref(), Some("Exclusive"));
        assert_eq!(line.minutes, Some(5));
        assert_eq!(line.notify.as_deref(), Some("a@m3"));
        assert_eq!(line.poisoned, 2);
    }

    #[test]
    fn job_keys_dedupe_and_subscribe() {
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        room.init("amo").unwrap();
        let first = KeyClaim {
            key: "bench:riir-ai@abc:prefill".into(),
            rig: "bmo".into(),
            id: "j1".into(),
            notify: Some("a@m3".into()),
            tenant: None,
        };
        assert_eq!(room.claim_key(&first).unwrap(), KeyOutcome::Claimed);
        let second = KeyClaim {
            rig: "4090".into(),
            id: "j2".into(),
            notify: Some("b@amo".into()),
            ..first.clone()
        };
        assert_eq!(
            room.claim_key(&second).unwrap(),
            KeyOutcome::Duplicate {
                rig: "bmo".into(),
                id: "j1".into()
            }
        );
        let record: KeyRecord = read_json(
            &dir.path()
                .join("jobs/keys")
                .join(format!("{}.json", key_file_name(&first.key))),
        )
        .unwrap();
        assert_eq!(record.subscribers, vec!["b@amo".to_string()]);
        room.release_key(&first.key, "done").unwrap();
        assert_eq!(
            room.claim_key(&second).unwrap(),
            KeyOutcome::Claimed,
            "released keys are free again"
        );
    }

    #[cfg(unix)]
    #[test]
    fn queue_runs_a_job_end_to_end_with_its_log() {
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        room.init("bmo").unwrap();
        let mut spec = job("01job000000000000000000000000001", Lane::Shared, 0.0);
        spec.argv = vec!["echo hello-from-job".into()];
        let queue = dir.path().join("jobs/queue");
        fs::create_dir_all(&queue).unwrap();
        fs::create_dir_all(dir.path().join("jobs/running")).unwrap();
        write_json(&queue.join(format!("{}.json", spec.id)), &spec).unwrap();
        // Run the executor in-process instead of detached.
        fs::rename(
            queue.join(format!("{}.json", spec.id)),
            dir.path()
                .join("jobs/running")
                .join(format!("{}.starting", spec.id)),
        )
        .unwrap();
        fs::create_dir_all(dir.path().join("jobs/logs")).unwrap();
        room.execute_job(&spec.id).unwrap();
        let record: JobRecord = read_json(
            &dir.path()
                .join("jobs/done")
                .join(format!("{}.json", spec.id)),
        )
        .unwrap();
        assert_eq!(record.outcome.as_deref(), Some("done"));
        assert_eq!(record.exit_code, Some(0));
        assert!(
            room.job_log(&spec.id, 5)
                .unwrap()
                .contains("hello-from-job")
        );
        // Issue 093: every job log discloses where the child ran, before any
        // script output — a contract violation reads in seconds, not source.
        let log = room.job_log(&spec.id, 5).unwrap();
        assert!(log.contains("# cwd: "), "log missing the cwd line: {log}");
        assert!(
            !log.contains("# worktree:"),
            "plain job must not claim a worktree: {log}"
        );
    }

    // ── Issue 087: the job worktree lives beside its repo ───────

    #[allow(clippy::disallowed_methods)]
    fn git(repo: &std::path::Path, args: &[&str]) -> String {
        let output = crate::command("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@test")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@test")
            .output()
            .expect("git");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    fn worktree_repo_fixture(root: &std::path::Path) -> (String, std::path::PathBuf) {
        let app = root.join("app");
        let lib = root.join("lib");
        fs::create_dir_all(app.join(".git")).unwrap();
        fs::create_dir_all(&lib).unwrap();
        git(&app, &["init", "--quiet"]);
        fs::write(app.join("Cargo.toml"), "[package]\nname = \"app\"\n").unwrap();
        git(&app, &["add", "."]);
        git(&app, &["commit", "--quiet", "-m", "init"]);
        let sha = git(&app, &["rev-parse", "HEAD"]);
        (sha, lib)
    }

    #[test]
    fn a_job_worktree_lands_beside_its_repo_so_sibling_path_deps_resolve() {
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        let git_root = dir.path().join("gitroot");
        fs::create_dir_all(&git_root).unwrap();
        let (sha, lib) = worktree_repo_fixture(&git_root);
        let mut spec = job("01wtr000000000000000000000000001", Lane::Shared, 0.0);
        spec.worktree = Some(format!("app@{sha}"));

        let (cwd, worktree) = room
            .prepare_worktree_under(&spec, std::slice::from_ref(&git_root))
            .unwrap();
        let worktree = worktree.expect("worktree prepared");
        assert_eq!(worktree.path.parent().unwrap(), git_root);
        assert_eq!(
            worktree.path.file_name().unwrap().to_string_lossy(),
            format!("app-job-{}", spec.id.chars().take(8).collect::<String>())
        );
        // The sibling-safe property: `../lib` FROM the worktree resolves to
        // the real checkout — the two-repo shape the %TEMP% placement broke.
        assert_eq!(
            std::fs::canonicalize(worktree.path.join("../lib")).unwrap(),
            std::fs::canonicalize(&lib).unwrap()
        );
        assert_eq!(cwd.as_deref(), Some(worktree.path.as_path()));
        // The dot-safety of the target dir: appended, not extension-rewritten.
        assert_eq!(
            worktree.target_dir(),
            git_root.join(format!(
                "app-job-{}.target",
                spec.id.chars().take(8).collect::<String>()
            ))
        );
        // Cleanup contract: the worktree and its target dir are gone.
        room.cleanup_worktree(Some(&worktree));
        assert!(!worktree.path.exists());
        assert!(!worktree.target_dir().exists());
    }

    #[test]
    fn a_worktree_path_clash_refuses_instead_of_clobbering() {
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        let git_root = dir.path().join("gitroot");
        fs::create_dir_all(&git_root).unwrap();
        let (sha, _lib) = worktree_repo_fixture(&git_root);
        let mut spec = job("01clh000000000000000000000000001", Lane::Shared, 0.0);
        spec.worktree = Some(format!("app@{sha}"));
        // Debris from a crashed run occupies the spot this job would take.
        fs::create_dir_all(git_root.join("app-job-01clh000")).unwrap();
        let error = room
            .prepare_worktree_under(&spec, std::slice::from_ref(&git_root))
            .expect_err("a clash must refuse");
        assert!(
            error.to_string().contains("already exists"),
            "unexpected error: {error:#}"
        );
    }

    #[test]
    fn worktree_target_dir_survives_dotted_repo_names() {
        let worktree = Worktree {
            repo: PathBuf::from("/roots/weird.dot").join("app.pkg"),
            path: PathBuf::from("/roots/weird.dot").join("app.pkg-job-01ab"),
        };
        assert_eq!(
            worktree.target_dir(),
            PathBuf::from("/roots/weird.dot").join("app.pkg-job-01ab.target")
        );
    }

    // ── Issue 095: `--mirror` pins the siblings under one per-job root ──

    /// One committed file in a fresh repo at `path`, returning its sha.
    fn committed_repo(path: &std::path::Path, manifest: &str) -> String {
        fs::create_dir_all(path.join(".git")).unwrap();
        git(path, &["init", "--quiet"]);
        fs::write(path.join("Cargo.toml"), manifest).unwrap();
        git(path, &["add", "."]);
        git(path, &["commit", "--quiet", "-m", "init"]);
        git(path, &["rev-parse", "HEAD"])
    }

    struct MirrorFixture {
        app_sha: String,
        lib_sha: String,
        render_sha: String,
        /// The LIVE `lib` checkout — what a non-mirror build would resolve to.
        live_lib: PathBuf,
    }

    /// `gitroot/{app,lib,render}`, each a real repo. `app` path-deps
    /// `../lib`; `extra_deps` adds further `path = "…"` lines to its manifest.
    fn mirror_repo_fixture(root: &std::path::Path, extra_deps: &str) -> MirrorFixture {
        let app_manifest = format!(
            "[package]\nname = \"app\"\n\n[dependencies]\nlib = {{ path = \"../lib\" }}\n{extra_deps}"
        );
        MirrorFixture {
            app_sha: committed_repo(&root.join("app"), &app_manifest),
            lib_sha: committed_repo(&root.join("lib"), "[package]\nname = \"lib\"\n"),
            render_sha: committed_repo(&root.join("render"), "[package]\nname = \"render\"\n"),
            live_lib: root.join("lib"),
        }
    }

    /// The worktrees git still registers for `repo` (main checkout included).
    fn registered_worktrees(repo: &std::path::Path) -> Vec<String> {
        git(repo, &["worktree", "list", "--porcelain"])
            .lines()
            .filter(|line| line.starts_with("worktree "))
            .map(|line| line["worktree ".len()..].to_string())
            .collect()
    }

    #[test]
    fn a_mirrored_job_puts_primary_and_siblings_under_one_per_job_root() {
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        let git_root = dir.path().join("gitroot");
        let fixture = mirror_repo_fixture(&git_root, "");
        let mut spec = job("01mir000000000000000000000000001", Lane::Shared, 0.0);
        spec.worktree = Some(format!("app@{}", fixture.app_sha));
        spec.mirror = Some(format!("lib@{}", fixture.lib_sha));
        let id8: String = spec.id.chars().take(8).collect();
        let root = git_root.join(format!(".agent-mail-mirror-{id8}"));

        let (cwd, checkout) = room
            .prepare_worktree_under(&spec, std::slice::from_ref(&git_root))
            .unwrap();
        let checkout = checkout.expect("checkout prepared");
        // The layout: ONE per-job root beside the source repo, `<root>/<repo>`
        // for the primary AND the sibling. Never mixed with the 087 shape.
        assert_eq!(checkout.root.as_deref(), Some(root.as_path()));
        assert_eq!(checkout.path, root.join("app"));
        assert_eq!(checkout.repo, git_root.join("app"));
        assert_eq!(checkout.siblings.len(), 1);
        let (declared, sibling) = &checkout.siblings[0];
        assert_eq!(declared.to_string(), format!("lib@{}", fixture.lib_sha));
        assert_eq!(sibling.path, root.join("lib"));
        assert_eq!(sibling.repo, git_root.join("lib"));
        assert!(
            !git_root.join("app-job-01mir000").exists(),
            "no beside-repo worktree"
        );
        // The isolation property: `../lib` FROM the primary resolves to the
        // MIRRORED lib, not the live checkout an 087 worktree would reach.
        assert_eq!(
            std::fs::canonicalize(checkout.path.join("../lib")).unwrap(),
            std::fs::canonicalize(&root.join("lib")).unwrap()
        );
        assert_ne!(
            std::fs::canonicalize(checkout.path.join("../lib")).unwrap(),
            std::fs::canonicalize(&fixture.live_lib).unwrap()
        );
        // The mirror shape: cwd is the ROOT, so `cd app` resolves from it.
        assert_eq!(cwd.as_deref(), Some(root.as_path()));
        assert!(root.join("app").is_dir() && root.join("lib").is_dir());
        // Each worktree has its own `.target`, dot-safe, all inside the root.
        assert_eq!(checkout.target_dir(), root.join("app.target"));
        assert_eq!(sibling.target_dir(), root.join("lib.target"));
        assert_eq!(
            checkout.target_dirs(),
            vec![
                ("app".into(), root.join("app.target")),
                ("lib".into(), root.join("lib.target"))
            ]
        );
        // Both repos registered exactly one extra worktree each.
        assert_eq!(registered_worktrees(&checkout.repo).len(), 2);
        assert_eq!(registered_worktrees(&sibling.repo).len(), 2);

        // Teardown: primary + sibling + the root, and the registries are clean.
        let primary_repo = checkout.repo.clone();
        let sibling_repo = sibling.repo.clone();
        room.cleanup_worktree(Some(&checkout));
        assert!(!root.exists(), "the per-job root is gone, targets with it");
        assert_eq!(registered_worktrees(&primary_repo).len(), 1);
        assert_eq!(registered_worktrees(&sibling_repo).len(), 1);
        // The live checkouts were never touched.
        assert!(fixture.live_lib.join(".git").is_dir());
    }

    #[test]
    fn a_mirror_joins_cwd_under_the_root_like_the_gate_scripts_expect() {
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        let git_root = dir.path().join("gitroot");
        let fixture = mirror_repo_fixture(&git_root, "");
        let mut spec = job("01cwd000000000000000000000000001", Lane::Shared, 0.0);
        spec.worktree = Some(format!("app@{}", fixture.app_sha));
        spec.mirror = Some(format!("lib@{}", fixture.lib_sha));
        spec.cwd = Some("app/crates".into());
        let (cwd, checkout) = room
            .prepare_worktree_under(&spec, std::slice::from_ref(&git_root))
            .unwrap();
        let checkout = checkout.expect("checkout prepared");
        // `--cwd DIR` joins under the ROOT (the mirrored shape), and the
        // primary's manifest is still what the isolation check reads.
        assert_eq!(
            cwd,
            checkout.root.as_ref().map(|root| root.join("app/crates"))
        );
        room.cleanup_worktree(Some(&checkout));
    }

    #[test]
    fn an_undeclared_path_dep_fails_the_mirror_and_rolls_it_back() {
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        let git_root = dir.path().join("gitroot");
        // A SECOND path dep (`../render`) that --mirror does not declare.
        let fixture = mirror_repo_fixture(&git_root, "render = { path = \"../render\" }\n");
        let mut spec = job("01und000000000000000000000000001", Lane::Shared, 0.0);
        spec.worktree = Some(format!("app@{}", fixture.app_sha));
        spec.mirror = Some(format!("lib@{}", fixture.lib_sha));
        let id8: String = spec.id.chars().take(8).collect();
        let root = git_root.join(format!(".agent-mail-mirror-{id8}"));

        let error = room
            .prepare_worktree_under(&spec, std::slice::from_ref(&git_root))
            .expect_err("an undeclared sibling must fail hard");
        let message = format!("{error:#}");
        assert!(
            message.contains("undeclared sibling \"render\""),
            "the failure must name it: {message}"
        );
        assert!(message.contains("--mirror"), "{message}");
        // Nothing survives the refusal — no root, no registered worktrees.
        assert!(!root.exists(), "rolled back");
        assert_eq!(registered_worktrees(&git_root.join("app")).len(), 1);
        assert_eq!(registered_worktrees(&git_root.join("lib")).len(), 1);
        assert!(git_root.join("render").is_dir(), "the live checkout stays");

        // The same job with `render` declared passes: the gate is the list.
        spec.mirror = Some(format!(
            "lib@{},render@{}",
            fixture.lib_sha, fixture.render_sha
        ));
        let (_cwd, checkout) = room
            .prepare_worktree_under(&spec, std::slice::from_ref(&git_root))
            .unwrap();
        room.cleanup_worktree(checkout.as_ref());
        assert!(!root.exists());
    }

    #[test]
    fn a_path_dep_that_climbs_past_the_mirror_fails_even_when_declared() {
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        let git_root = dir.path().join("gitroot");
        // `../../lib` from `<root>/app` leaves the root for the LIVE lib.
        let fixture = mirror_repo_fixture(&git_root, "live = { path = \"../../lib\" }\n");
        let mut spec = job("01esc000000000000000000000000001", Lane::Shared, 0.0);
        spec.worktree = Some(format!("app@{}", fixture.app_sha));
        spec.mirror = Some(format!("lib@{}", fixture.lib_sha));
        let error = room
            .prepare_worktree_under(&spec, std::slice::from_ref(&git_root))
            .expect_err("an escape to a live checkout must fail");
        assert!(
            format!("{error:#}").contains("undeclared sibling \"lib\""),
            "{error:#}"
        );
        assert!(
            !git_root.join(".agent-mail-mirror-01esc0000").exists(),
            "rolled back"
        );
    }

    #[test]
    fn a_failing_sibling_add_rolls_back_the_worktrees_already_added() {
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        let git_root = dir.path().join("gitroot");
        let fixture = mirror_repo_fixture(&git_root, "");
        let mut spec = job("01rbk000000000000000000000000001", Lane::Shared, 0.0);
        spec.worktree = Some(format!("app@{}", fixture.app_sha));
        // `lib` resolves; `render` is a repo whose sha is not there, so the
        // SECOND sibling add fails after app and lib already landed.
        spec.mirror = Some(format!(
            "lib@{},render@{}",
            fixture.lib_sha, "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef"
        ));
        let id8: String = spec.id.chars().take(8).collect();
        let root = git_root.join(format!(".agent-mail-mirror-{id8}"));

        let error = room
            .prepare_worktree_under(&spec, std::slice::from_ref(&git_root))
            .expect_err("a failing sibling add must fail the job");
        let message = format!("{error:#}");
        assert!(
            message.contains("git worktree add") && message.contains("render"),
            "names the sibling that failed: {message}"
        );
        // Rollback: app and lib are unregistered, the root is gone.
        assert!(!root.exists(), "the root and every worktree in it are gone");
        assert_eq!(registered_worktrees(&git_root.join("app")).len(), 1);
        assert_eq!(registered_worktrees(&git_root.join("lib")).len(), 1);
        assert_eq!(registered_worktrees(&git_root.join("render")).len(), 1);
        // The retry is not blocked by debris.
        spec.mirror = Some(format!("lib@{}", fixture.lib_sha));
        let (_cwd, checkout) = room
            .prepare_worktree_under(&spec, std::slice::from_ref(&git_root))
            .unwrap();
        room.cleanup_worktree(checkout.as_ref());
        assert!(!root.exists());
    }

    #[test]
    fn a_mirror_root_clash_refuses_instead_of_building_into_debris() {
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        let git_root = dir.path().join("gitroot");
        let fixture = mirror_repo_fixture(&git_root, "");
        let mut spec = job("01mcl000000000000000000000000001", Lane::Shared, 0.0);
        spec.worktree = Some(format!("app@{}", fixture.app_sha));
        spec.mirror = Some(format!("lib@{}", fixture.lib_sha));
        // Debris from a crashed run occupies the root this job would take.
        fs::create_dir_all(git_root.join(".agent-mail-mirror-01mcl000")).unwrap();
        let error = room
            .prepare_worktree_under(&spec, std::slice::from_ref(&git_root))
            .expect_err("a clash must refuse");
        assert!(format!("{error:#}").contains("already exists"), "{error:#}");
        // Nothing was added to any repo.
        assert_eq!(registered_worktrees(&git_root.join("app")).len(), 1);
    }

    #[test]
    fn a_mirror_without_a_worktree_refuses_to_prepare() {
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        let git_root = dir.path().join("gitroot");
        let fixture = mirror_repo_fixture(&git_root, "");
        // A hand-built spec that never passed `rig run`: the queue door and
        // the executor both refuse it.
        let mut spec = job("01now000000000000000000000000001", Lane::Shared, 0.0);
        spec.mirror = Some(format!("lib@{}", fixture.lib_sha));
        spec.worktree = None;
        let error = room
            .prepare_worktree_under(&spec, std::slice::from_ref(&git_root))
            .expect_err("--mirror needs --worktree");
        assert!(format!("{error:#}").contains("--worktree"), "{error:#}");
        assert!(
            room.enqueue_job(&spec).is_err(),
            "refused at the queue door too"
        );
        assert!(
            !room
                .jobs_dir("queue")
                .join(format!("{}.json", spec.id))
                .exists()
        );
    }

    #[test]
    fn enqueue_refuses_a_structurally_bad_mirror_but_not_a_large_one() {
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        room.init("bmo").unwrap();
        // Duplicate siblings: refused at the queue door, never admitted.
        let mut spec = job("01dup000000000000000000000000001", Lane::Shared, 0.0);
        spec.worktree = Some("app@a".into());
        spec.mirror = Some("lib@b,lib@c".into());
        let error = room.enqueue_job(&spec).expect_err("duplicate siblings");
        assert!(
            format!("{error:#}").contains("duplicate mirror sibling lib"),
            "{error:#}"
        );
        assert!(
            !room
                .jobs_dir("queue")
                .join(format!("{}.json", spec.id))
                .exists()
        );
        // The cap is a submit-side decision (--allow-big-mirror is not on the
        // wire): nine siblings are admitted here, refused only in `rig run`.
        let nine: Vec<String> = (0..9).map(|index| format!("s{index}@sha")).collect();
        let mut big = job("01big000000000000000000000000001", Lane::Shared, 0.0);
        big.worktree = Some("app@a".into());
        big.mirror = Some(nine.join(","));
        // The queue file is written before the scheduler runs; on this embedded
        // test host only the START is refused, which says nothing about the
        // mirror. A mirror refusal here would name the cap.
        if let Err(error) = room.enqueue_job(&big) {
            let message = format!("{error:#}");
            assert!(
                !message.contains("mirror") && !message.contains("cap"),
                "the cap must not be re-applied at the queue door: {message}"
            );
        }
        assert!(
            room.jobs_dir("queue")
                .join(format!("{}.json", big.id))
                .exists(),
            "a large mirror is queued; the cap is submit-side"
        );
    }

    // ── Issue 095: the mirror set joins the key identity ──

    #[test]
    fn the_mirror_set_joins_the_key_identity_through_the_referee() {
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        room.init("amo").unwrap();
        let mut first = job("01ka00000000000000000000000000001", Lane::Shared, 0.0);
        first.key = Some("bench".into());
        first.worktree = Some("app@a".into());
        first.mirror = Some("lib@b,render@d".into());
        // Same --key, one sibling sha different: another run, never a shared one.
        let mut second = first.clone();
        second.id = "01kb00000000000000000000000000001".into();
        second.mirror = Some("lib@c,render@d".into());
        // Same set, reverse order: the SAME run (a mirror is a set).
        let mut third = first.clone();
        third.id = "01kc00000000000000000000000000001".into();
        third.mirror = Some("render@d,lib@b".into());
        let key = first.referee_key().expect("a keyed job");
        let claim = |spec: &JobSpec| KeyClaim {
            key: spec.referee_key().expect("a keyed job"),
            rig: "amo".into(),
            id: spec.id.clone(),
            notify: None,
            tenant: None,
        };
        assert_eq!(room.claim_key(&claim(&first)).unwrap(), KeyOutcome::Claimed);
        assert_eq!(
            room.claim_key(&claim(&second)).unwrap(),
            KeyOutcome::Claimed,
            "same --key, different mirror: two runs"
        );
        assert_eq!(
            room.claim_key(&claim(&third)).unwrap(),
            KeyOutcome::Duplicate {
                rig: "amo".into(),
                id: first.id.clone()
            }
        );
        // The user's key is untouched on the spec — mail still says `bench`.
        assert_eq!(first.key.as_deref(), Some("bench"));
        assert!(key.starts_with("bench|mirror:"));
    }

    #[test]
    fn a_plain_keyed_job_keeps_its_key_verbatim_and_still_releases_it() {
        // The regression this pins: folding the mirror into the referee key
        // once made a NON-mirror job's key resolve to None, so finish/cancel
        // silently stopped releasing it and a resubmit read DUPLICATE for
        // two days.
        let (_dir, room) = rehome_room();
        let mut spec = job("01plk000000000000000000000000001", Lane::Shared, 0.0);
        spec.key = Some("bench-plain".into());
        spec.worktree = Some("app@a".into());
        assert_eq!(spec.referee_key().as_deref(), Some("bench-plain"));
        let mut bare = spec.clone();
        bare.worktree = None;
        assert_eq!(bare.referee_key().as_deref(), Some("bench-plain"));
        fs::create_dir_all(room.jobs_dir("queue")).unwrap();
        write_json(
            &room.jobs_dir("queue").join(format!("{}.json", spec.id)),
            &spec,
        )
        .unwrap();
        let key = spec.referee_key().unwrap();
        room.claim_key(&KeyClaim {
            key: key.clone(),
            rig: "bmo".into(),
            id: spec.id.clone(),
            notify: None,
            tenant: None,
        })
        .unwrap();
        // Cancelling the queued job frees the key again.
        room.cancel_job(&spec.id).unwrap();
        assert!(
            !room
                .jobs_dir("keys")
                .join(format!("{}.json", key_file_name(&key)))
                .exists(),
            "a plain keyed job releases its key on cancel"
        );
    }

    // ── Issue 095: surfaces ──

    #[test]
    fn unset_mirror_records_serialize_byte_identically_and_a_mirror_survives_the_wire() {
        let plain = job("01byi000000000000000000000000001", Lane::Shared, 1.0);
        let bytes = String::from_utf8(serde_json::to_vec(&plain).unwrap()).unwrap();
        assert!(!bytes.contains("mirror"), "{bytes}");
        // A spec written before mirrors existed still decodes.
        let decoded: JobSpec = serde_json::from_str(
            r#"{"id":"x","lane":"shared","title":"t","argv":["true"],"notify_mode":"queued","submitted_at":"t"}"#,
        )
        .unwrap();
        assert_eq!(decoded.mirror, None);
        // A mirrored spec round-trips through `rig enqueue`'s payload.
        let mut mirrored = plain.clone();
        mirrored.worktree = Some("app@a".into());
        mirrored.mirror = Some("lib@b,render@c".into());
        let wire = encode_spec(&mirrored).unwrap();
        let back: JobSpec = decode(&wire).unwrap();
        assert_eq!(back.mirror.as_deref(), Some("lib@b,render@c"));
        assert_eq!(back.worktree.as_deref(), Some("app@a"));
        // The 087 layout is pinned separately and untouched: no mirror, no
        // root, and the serialized form carries no mirror key at all.
        assert_eq!(plain.mirror, None);
    }

    #[test]
    fn rig_status_lines_carry_the_mirror_sibling_count() {
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        let queued_dir = dir.path().join("jobs/queue");
        fs::create_dir_all(&queued_dir).unwrap();
        let mut mirrored = job("01sta000000000000000000000000001", Lane::Shared, 1.0);
        mirrored.title = "gate".into();
        mirrored.worktree = Some("app@a".into());
        mirrored.mirror = Some("lib@b,render@c".into());
        write_json(&queued_dir.join(format!("{}.json", mirrored.id)), &mirrored).unwrap();
        let mut single = job("01stb000000000000000000000000001", Lane::Shared, 1.0);
        single.title = "one".into();
        single.mirror = Some("lib@b".into());
        write_json(&queued_dir.join(format!("{}.json", single.id)), &single).unwrap();
        let mut plain = job("01stp000000000000000000000000001", Lane::Shared, 1.0);
        plain.title = "plain".into();
        write_json(&queued_dir.join(format!("{}.json", plain.id)), &plain).unwrap();

        let summary = room.job_summary();
        let line = |id: &str| {
            summary
                .queued
                .iter()
                .find(|line| line.id == id)
                .expect("queued line")
                .text
                .clone()
        };
        // Position is the queue's business (tier, then submission); the
        // mirror column is what this pins.
        assert!(
            line(&mirrored.id)
                .ends_with("Shared · hours · est - · gate, mirror: 2 siblings · for -"),
            "{}",
            line(&mirrored.id)
        );
        assert!(
            line(&single.id).ends_with("Shared · hours · est - · one, mirror: 1 sibling · for -"),
            "{}",
            line(&single.id)
        );
        // A plain job's line is byte-identical to the old format.
        assert!(
            line(&plain.id).ends_with("Shared · hours · est - · plain · for -"),
            "{}",
            line(&plain.id)
        );
        assert!(!line(&plain.id).contains("mirror"), "{}", line(&plain.id));
        assert_eq!(mirror_column(None), "");
        assert_eq!(mirror_column(Some("a@b")), ", mirror: 1 sibling");
        assert_eq!(mirror_column(Some("a@b,c@d")), ", mirror: 2 siblings");
    }

    // ── Issue 095: one bounded resolvability probe for the whole list ──

    #[test]
    fn the_probe_runs_the_whole_list_in_one_command_on_this_rig() {
        let (dir, room) = rehome_room();
        let git_root = dir.path().join("gitroot");
        let fixture = mirror_repo_fixture(&git_root, "");
        let worktree = format!("app@{}", fixture.app_sha);
        // Every target resolves: one local probe, no ssh route involved.
        room.probe_resolvable_with(
            "bmo",
            &worktree,
            Some(&format!("lib@{}", fixture.lib_sha)),
            &git_root.display().to_string(),
        )
        .unwrap();
        // The sha-validation fix: a revision the probe would have
        // interpolated unchecked now refuses before anything runs.
        let error = room
            .probe_resolvable_with(
                "bmo",
                &format!("app@{};id", fixture.app_sha),
                None,
                &git_root.display().to_string(),
            )
            .expect_err("a bad revision must refuse");
        assert!(
            format!("{error:#}").contains("invalid revision"),
            "{error:#}"
        );
        // An unresolvable sibling is named by the probe itself.
        let error = room
            .probe_resolvable_with(
                "bmo",
                &worktree,
                Some("lib@deadbeefdeadbeefdeadbeefdeadbeefdeadbeef"),
                &git_root.display().to_string(),
            )
            .expect_err("a missing sha must refuse");
        assert!(
            format!("{error:#}")
                .contains("rig bmo cannot resolve lib@deadbeefdeadbeefdeadbeefdeadbeefdeadbeef"),
            "{error:#}"
        );
        // A repo that is not on the rig at all.
        let error = room
            .probe_resolvable_with(
                "bmo",
                &worktree,
                Some("nope@abc"),
                &git_root.display().to_string(),
            )
            .expect_err("a missing repo must refuse");
        assert!(
            format!("{error:#}").contains("rig bmo cannot resolve nope@abc"),
            "{error:#}"
        );
    }

    #[test]
    fn the_probe_refuses_a_mirror_sibling_a_move_would_need() {
        // `move_job_local` re-validates resolvability on the target through
        // this probe before its atomic re-home. The move itself needs live
        // rig routes (`rig::status`), so what is pinned here is the refusal
        // the move surfaces: the whole list, naming the sibling that fails.
        let (dir, room) = rehome_room();
        let git_root = dir.path().join("gitroot");
        let fixture = mirror_repo_fixture(&git_root, "");
        let mut spec = job("01prb000000000000000000000000001", Lane::Shared, 0.0);
        spec.movable = true;
        spec.worktree = Some(format!("app@{}", fixture.app_sha));
        // `render` exists on this rig, but not at that sha.
        spec.mirror = Some(format!(
            "lib@{},render@deadbeefdeadbeefdeadbeefdeadbeefdeadbeef",
            fixture.lib_sha
        ));
        fs::create_dir_all(room.jobs_dir("queue")).unwrap();
        write_json(
            &room.jobs_dir("queue").join(format!("{}.json", spec.id)),
            &spec,
        )
        .unwrap();
        let error = room
            .probe_resolvable_with(
                "bmo",
                spec.worktree.as_deref().unwrap(),
                spec.mirror.as_deref(),
                &git_root.display().to_string(),
            )
            .expect_err("the move must refuse");
        assert!(
            format!("{error:#}").contains("cannot resolve render@deadbeef"),
            "{error:#}"
        );
        // The queue still holds the spec, untouched.
        assert!(
            room.jobs_dir("queue")
                .join(format!("{}.json", spec.id))
                .exists()
        );
    }

    // ── Issue 093 at the submit door: no relative `cd <repo>` from the worktree root ──

    #[test]
    fn a_relative_cd_into_the_primary_is_caught_in_every_dead_shape() {
        let dead = [
            // The four shapes from the sprint!320 record, as the single
            // (shelled) element.
            vec!["cd app"],
            vec!["cd app; cargo test"],
            vec!["cd app && cargo test"],
            vec!["cd app/crates && cargo test"],
            // The same, run by a shell the argv names directly.
            vec!["bash", "-lc", "cd app && cargo test"],
            vec!["/bin/sh", "-c", "cd app/crates/x; make"],
            vec!["bash", "-l", "-c", "cd app && true"],
            vec!["env", "FOO=1", "zsh", "-c", "cd app"],
            vec!["sudo", "bash", "-c", "cd app && cargo test"],
            // A wrapper inside script text hands the command position on.
            vec!["sudo bash -c 'cd app'"],
            vec!["exec bash -c 'cd app'"],
            // A shell inside a shell, and a subshell.
            vec!["bash -lc 'cd app && cargo test'"],
            vec!["echo $(cd app && pwd)"],
            vec!["(cd app && cargo test)"],
            // Roundabout spellings of the same death.
            vec!["cd ./app && cargo test"],
            vec!["cd 'app' && cargo test"],
            vec!["cd -- app"],
            vec!["cd -L app"],
            vec!["true && cd app/"],
            vec!["FOO=1 cd app && cargo test"],
            vec!["if true; then cd app; fi"],
            vec!["for x in a; do cd app; done"],
            vec!["! cd app || exit 1"],
            vec!["time cd app"],
            // A pre-split compound the executor shells as one line.
            vec!["echo hi; cd app", "&& cargo test"],
        ];
        for argv in dead {
            let argv: Vec<String> = argv.into_iter().map(String::from).collect();
            assert!(
                dead_relative_cd(&argv, "app").is_some(),
                "a dead command was not caught: {argv:?}"
            );
        }
        // The named target is what the message shows — the repo, or the path
        // into it, with `./` and a trailing slash normalized away or kept.
        let target = |argv: &[&str]| {
            dead_relative_cd(
                &argv
                    .iter()
                    .map(|argument| argument.to_string())
                    .collect::<Vec<_>>(),
                "app",
            )
        };
        assert_eq!(
            target(&["cd app/crates && cargo test"]).as_deref(),
            Some("app/crates")
        );
        assert_eq!(target(&["cd ./app && cargo test"]).as_deref(), Some("app"));
        assert_eq!(target(&["true && cd app/"]).as_deref(), Some("app/"));
    }

    #[test]
    fn a_healthy_command_is_never_mistaken_for_the_dead_cd() {
        let healthy = [
            // Not a command: a string, a message, a pattern.
            vec!["echo \"cd app\""],
            vec!["echo cd app"],
            vec!["echo 'cd app && cargo test'"],
            vec!["git", "commit", "-m", "fix: cd app before building"],
            vec!["git", "commit", "-m", "run; cd app first"],
            vec!["grep", "cd app", "notes.txt"],
            vec!["printf '%s\\n' \"cd app\""],
            // A comment, even one with a separator in it.
            vec!["true; # cd app here; cd app"],
            vec!["# cd app\ncargo test"],
            // A different directory that merely starts like the repo.
            vec!["cd application && cargo test"],
            vec!["cd apps && cargo test"],
            vec!["cd app2"],
            vec!["cd .."],
            vec!["cd -"],
            vec!["cd"],
            // Absolute, home, and variable targets are not the relative form.
            vec!["cd /Users/kat/git/app && cargo test"],
            vec!["cd ~/git/app"],
            vec!["cd \"$REPO\" && cargo test"],
            vec!["cd $HOME/app"],
            // No shell in the argv: `cd` can only be a plain word to some program.
            vec!["echo", "cd app"],
            vec!["git", "commit", "-m", "cd app"],
            vec!["cargo", "test"],
            // A shell running a FILE: its contents are not in the argv.
            vec!["bash", "script.sh"],
            vec!["bash", "-e", "script.sh"],
            // `cd` not at a command position.
            vec!["echo done cd app"],
            // A shell invocation that is merely DATA: `echo` does not hand the
            // command position on, so this is not a script the job runs.
            vec!["echo bash -c \"cd app\""],
            vec!["echo", "bash", "-c", "cd app"],
        ];
        // Known misses, on purpose — each is today's behavior (the job dies
        // on the rig), never a refusal of healthy work: a wrapper's option
        // ARGUMENT (`nice -n 5`, `sudo -u user`) takes the command position,
        // so a shell behind it is not recognized.
        for argv in [
            vec!["nice", "-n", "5", "sh", "-c", "cd app"],
            vec!["sudo", "-u", "kat", "bash", "-c", "cd app"],
        ] {
            let argv: Vec<String> = argv.into_iter().map(String::from).collect();
            assert_eq!(
                dead_relative_cd(&argv, "app"),
                None,
                "if this now fires, move it to the caught table: {argv:?}"
            );
        }
        for argv in healthy {
            let argv: Vec<String> = argv.into_iter().map(String::from).collect();
            assert_eq!(
                dead_relative_cd(&argv, "app"),
                None,
                "a healthy command was refused: {argv:?}"
            );
        }
    }

    #[test]
    fn the_cd_refusal_needs_a_worktree_and_is_silent_under_a_mirror() {
        let argv = vec!["cd app && cargo test".to_string()];
        // A plain worktree job: refused, and the message says how to fix it.
        let refusal = dead_relative_cd_refusal(&argv, Some("app@abc"), None)
            .expect("a plain worktree job that cds into its repo");
        for expected in [
            "cwd is the worktree root (the app tree itself)",
            "`cd app` cannot resolve",
            "--cwd DIR",
            "--mirror",
        ] {
            assert!(
                refusal.contains(expected),
                "missing {expected:?} in: {refusal}"
            );
        }
        // A mirror: the cwd is the mirror root, and `cd app` is correct there.
        assert_eq!(
            dead_relative_cd_refusal(&argv, Some("app@abc"), Some("lib@b")),
            None
        );
        // No worktree: the cwd is whatever the submitter's cwd was.
        assert_eq!(dead_relative_cd_refusal(&argv, None, None), None);
        // A different repo: not this job's death.
        assert_eq!(
            dead_relative_cd_refusal(&argv, Some("other@abc"), None),
            None
        );
        // An unparseable worktree is some other check's refusal.
        assert_eq!(
            dead_relative_cd_refusal(&argv, Some("not-a-spec"), None),
            None
        );
    }

    #[test]
    fn the_queue_door_refuses_the_dead_cd_too() {
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        room.init("bmo").unwrap();
        let mut spec = job("01cdd000000000000000000000000001", Lane::Shared, 1.0);
        spec.worktree = Some("app@abc".into());
        spec.argv = vec!["cd app && cargo test".into()];
        let error = room
            .enqueue_job(&spec)
            .expect_err("refused at the queue door");
        let message = format!("{error:#}");
        assert!(message.contains("cwd is the worktree root"), "{message}");
        assert!(
            !room
                .jobs_dir("queue")
                .join(format!("{}.json", spec.id))
                .exists(),
            "never admitted"
        );
        // The same command under a mirror is what a mirror is for.
        spec.mirror = Some("lib@b".into());
        if let Err(error) = room.enqueue_job(&spec) {
            assert!(
                !format!("{error:#}").contains("cwd is the worktree root"),
                "a mirrored job must not trip this check: {error:#}"
            );
        }
    }

    fn baseline() -> Baseline {
        Baseline {
            plan: "031".into(),
            commit: "abc1234".into(),
            numbers: BTreeMap::from([
                (
                    "wall_ms".into(),
                    BaselineNumber {
                        value: 100.0,
                        lower_is_better: true,
                    },
                ),
                (
                    "tok_per_s".into(),
                    BaselineNumber {
                        value: 1000.0,
                        lower_is_better: false,
                    },
                ),
            ]),
            noise_floor: 0.05,
            source: ".benchmarks/031/baseline.json".into(),
            arm: None,
        }
    }

    #[test]
    fn verify_verdicts_follow_the_noise_floor_and_metric_directions() {
        // Both metrics gain 10% in their better direction → verified.
        let measured = BTreeMap::from([("wall_ms".into(), 90.0), ("tok_per_s".into(), 1100.0)]);
        assert_eq!(
            verify_against_baseline(&measured, &baseline()).verdict,
            "verified"
        );
        // wall_ms regressed 10% (110 > 100) while tok_per_s gained →
        // refuted: a gain on one metric never buys a regression on another.
        let measured = BTreeMap::from([("wall_ms".into(), 110.0), ("tok_per_s".into(), 1100.0)]);
        assert_eq!(
            verify_against_baseline(&measured, &baseline()).verdict,
            "refuted"
        );
        // Inside the 5% noise floor on both → inconclusive.
        let measured = BTreeMap::from([("wall_ms".into(), 97.0), ("tok_per_s".into(), 1030.0)]);
        assert_eq!(
            verify_against_baseline(&measured, &baseline()).verdict,
            "inconclusive"
        );
        // Both directions regress past the floor → refuted.
        let measured = BTreeMap::from([("wall_ms".into(), 120.0), ("tok_per_s".into(), 800.0)]);
        assert_eq!(
            verify_against_baseline(&measured, &baseline()).verdict,
            "refuted"
        );
        // An undeclared metric is ignored; a declared-but-unmeasured one
        // marks the row `incomplete` (the claim is only as good as its full
        // cell — never countable as verified).
        let measured = BTreeMap::from([("wall_ms".into(), 90.0), ("extra".into(), 1.0)]);
        let outcome = verify_against_baseline(&measured, &baseline());
        assert_eq!(outcome.verdict, "incomplete", "tok_per_s missing");
        assert!(outcome.metrics.contains_key("wall_ms"));
        assert!(!outcome.metrics.contains_key("extra"));
    }

    #[test]
    fn result_files_parse_and_starve_missing_cells() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("results.json");
        std::fs::write(&path, r#"{"wall_ms": 87.5, "tok_per_s": 1042.0}"#).unwrap();
        let numbers = read_result_file(&Some(dir.path().to_path_buf()), "results.json");
        assert_eq!(numbers.as_ref().unwrap()["wall_ms"], 87.5);
        assert_eq!(numbers.as_ref().unwrap()["tok_per_s"], 1042.0);
        // Missing or malformed cells read as None → the run is `no-result`.
        assert!(read_result_file(&Some(dir.path().to_path_buf()), "absent.json").is_none());
        std::fs::write(&path, "not json").unwrap();
        assert!(read_result_file(&Some(dir.path().to_path_buf()), "results.json").is_none());
    }

    #[test]
    fn pick_rig_never_lands_a_verify_run_on_the_producing_rig() {
        let rigs = crate::Rigs {
            self_rig: "amo".into(),
            orchestrator: None,
            rigs: BTreeMap::from([
                ("amo".into(), crate::Rig::default()),
                ("bmo".into(), crate::Rig::default()),
            ]),
        };
        let probe = |quiet: bool| {
            serde_json::from_str::<rig::RigProbe>(&format!(
                r#"{{"rig":"amo","os":"macos","at":"","cores":8,"load1":0.0,
                    "quiet":{quiet},"agents":[],"contenders":[],"running":[],"queued":[]}}"#
            ))
            .unwrap()
        };
        let results = vec![
            ("amo".to_string(), Ok(probe(true)), Duration::ZERO),
            ("bmo".to_string(), Ok(probe(false)), Duration::ZERO),
        ];
        // Without exclusion the quiet producing rig wins; with it, the only
        // other rig takes the job even though it is not quiet (verified by
        // being the only candidate left).
        assert_eq!(
            pick_rig(&results, &rigs, &Needs::default(), Lane::Exclusive, &[]).unwrap(),
            "amo"
        );
        assert_eq!(
            pick_rig(
                &results,
                &rigs,
                &Needs::default(),
                Lane::Exclusive,
                &["amo".to_string()]
            )
            .unwrap(),
            "bmo"
        );
        // Excluding every candidate refuses the run outright.
        assert!(
            pick_rig(
                &results,
                &rigs,
                &Needs::default(),
                Lane::Exclusive,
                &["amo".to_string(), "bmo".to_string()]
            )
            .is_err()
        );
    }

    #[cfg(unix)]
    #[test]
    fn verify_run_computes_ratios_and_writes_the_referee_ledger() {
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        room.init("bmo").unwrap();
        let cell = dir.path().join("cell");
        fs::create_dir_all(&cell).unwrap();
        // The measured cell: writes its result file, one metric 10% better,
        // one metric not declared in the results (blocked verified).
        std::fs::write(
            cell.join("measure.sh"),
            "echo '{\"wall_ms\": 90.0}' > results.json",
        )
        .unwrap();
        let mut spec = job("01job000000000000000000000000002", Lane::Exclusive, 0.0);
        spec.argv = vec!["sh measure.sh".into()];
        spec.cwd = Some(cell.display().to_string());
        spec.result_path = Some("results.json".into());
        spec.verify = Some(VerifySpec {
            origin_job: "01job_origin".into(),
            produced_on: "amo".into(),
            manifest_blake3: blake3::hash(b"manifest").to_string(),
            baseline: baseline(),
        });
        let queue = dir.path().join("jobs/queue");
        fs::create_dir_all(&queue).unwrap();
        fs::create_dir_all(dir.path().join("jobs/running")).unwrap();
        write_json(&queue.join(format!("{}.json", spec.id)), &spec).unwrap();
        fs::rename(
            queue.join(format!("{}.json", spec.id)),
            dir.path()
                .join("jobs/running")
                .join(format!("{}.starting", spec.id)),
        )
        .unwrap();
        fs::create_dir_all(dir.path().join("jobs/logs")).unwrap();
        room.execute_job(&spec.id).unwrap();
        let record: JobRecord = read_json(
            &dir.path()
                .join("jobs/done")
                .join(format!("{}.json", spec.id)),
        )
        .unwrap();
        // wall_ms measured 90 vs 100 (10% better, past the 5% floor), but
        // tok_per_s never arrived → the row is `incomplete`, not countable.
        let outcome = record.verify_outcome.expect("verify outcome recorded");
        assert_eq!(outcome.verdict, "incomplete");
        assert_eq!(outcome.produced_on, "amo");
        assert_eq!(outcome.verified_on, "bmo");
        assert_eq!(record.measured.as_ref().unwrap()["wall_ms"], 90.0);
        // Provenance is complete here: rustc exists on this dev box.
        assert!(record.environment.as_ref().unwrap().complete());
        // The referee ledger row landed, parseable, with the verdict.
        let ledger = std::fs::read_to_string(dir.path().join("jobs/verify_ledger.jsonl")).unwrap();
        let row: VerifyLedgerRow = serde_json::from_str(ledger.lines().last().unwrap()).unwrap();
        assert_eq!(row.verified_on, "bmo");
        assert_eq!(row.produced_on, "amo");
        assert_eq!(row.verdict, "incomplete");
        assert_eq!(row.outcome, "done");
        assert_eq!(row.plan.as_deref(), Some("031"));
    }

    #[cfg(unix)]
    #[test]
    fn a_verify_run_without_its_result_file_is_no_result() {
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        room.init("bmo").unwrap();
        let mut spec = job("01job000000000000000000000000003", Lane::Exclusive, 0.0);
        spec.argv = vec!["true".into()];
        spec.result_path = Some("results.json".into());
        spec.verify = Some(VerifySpec {
            origin_job: "01job_origin".into(),
            produced_on: "amo".into(),
            manifest_blake3: blake3::hash(b"manifest").to_string(),
            baseline: baseline(),
        });
        let queue = dir.path().join("jobs/queue");
        fs::create_dir_all(&queue).unwrap();
        fs::create_dir_all(dir.path().join("jobs/running")).unwrap();
        write_json(&queue.join(format!("{}.json", spec.id)), &spec).unwrap();
        fs::rename(
            queue.join(format!("{}.json", spec.id)),
            dir.path()
                .join("jobs/running")
                .join(format!("{}.starting", spec.id)),
        )
        .unwrap();
        fs::create_dir_all(dir.path().join("jobs/logs")).unwrap();
        room.execute_job(&spec.id).unwrap();
        let record: JobRecord = read_json(
            &dir.path()
                .join("jobs/done")
                .join(format!("{}.json", spec.id)),
        )
        .unwrap();
        assert_eq!(
            record.outcome.as_deref(),
            Some("no-result"),
            "a clean exit without the measured cell does not count"
        );
        assert!(record.verify_outcome.is_none());
    }

    // Helpers of the unix-gated stranded-claim tests only; Windows test
    // builds never call them (issue 084 T1's posture).
    #[cfg(unix)]
    fn stranded_claim(dir: &tempfile::TempDir, room: &Mailroom, id: &str) -> std::path::PathBuf {
        room.init("amo").unwrap();
        let spec = job(id, Lane::Shared, 0.0);
        let queue = dir.path().join("jobs/queue");
        fs::create_dir_all(&queue).unwrap();
        fs::create_dir_all(dir.path().join("jobs/running")).unwrap();
        write_json(&queue.join(format!("{id}.json")), &spec).unwrap();
        let starting = dir
            .path()
            .join("jobs/running")
            .join(format!("{id}.starting"));
        fs::rename(queue.join(format!("{id}.json")), &starting).unwrap();
        starting
    }

    #[cfg(unix)]
    fn backdate(path: &std::path::Path, secs: u64) {
        fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(
                std::time::SystemTime::now()
                    .checked_sub(Duration::from_secs(secs))
                    .unwrap(),
            )
            .unwrap();
    }

    fn contender(pid: u32, name: &str, vm_infra: bool) -> crate::rig::Contender {
        contender_lstart(pid, name, vm_infra, None)
    }

    fn contender_lstart(
        pid: u32,
        name: &str,
        vm_infra: bool,
        lstart_epoch: Option<i64>,
    ) -> crate::rig::Contender {
        crate::rig::Contender {
            pid,
            name: name.into(),
            cpu_pct: 100.0,
            rss_gb: 1.0,
            arm: "name".into(),
            command: None,
            cwd: None,
            vm_infra,
            parent: None,
            source: None,
            lstart_epoch,
        }
    }

    fn contention_with(rows: &[crate::rig::Contender]) -> Contention {
        Contention {
            contenders: rows.to_vec(),
            blind: None,
            power: None,
            cpu_speed_limit: None,
            not_quiet_because: Vec::new(),
            mem_total_gb: None,
            mem_free_gb: None,
            disk_free_gb: None,
        }
    }

    #[test]
    fn a_vm_declaring_job_exemptes_vms_born_after_start_and_shares_preexisting_ones() {
        // sprint!054 semantics: born-after-start is decided by the lstart
        // correlation (the job's own-window), not by absence from the
        // start-pid snapshot - the pid snapshot alone cannot tell the job's
        // own VM from a foreign one that merely appeared later.
        let rows = vec![
            contender_lstart(
                10,
                "com.apple.Virtualization.VirtualMachine",
                true,
                Some(1_000_000_060), // born 60 s into the job's own window
            ),
            contender_lstart(
                11,
                "qemu-system-x86_64",
                true,
                Some(999_999_000), // predates the window entirely
            ),
            contender(12, "cargo", false), // never exempt
        ];
        let contention = contention_with(&rows);
        let known: Vec<Poison> = Vec::new();
        let policy = VmPolicy {
            start_pids: [11u32].into_iter().collect(),
            own_window: Some((1_000_000_000, 1_000_000_120)),
        };
        let probe = probe_poison(&contention, &known, Some(&policy));
        assert!(
            probe.poison.iter().all(|p| p.pid == 12),
            "a foreign build still poisons"
        );
        assert!(
            probe.vm_exempt.iter().all(|p| p.pid == 10),
            "the job's own VM is exempt"
        );
        assert!(
            probe.vm_shared.iter().all(|p| p.pid == 11),
            "a preexisting VM is shared"
        );
    }

    #[test]
    fn without_the_vm_policy_every_contender_poisons_as_before() {
        let rows = vec![
            contender(10, "com.apple.Virtualization.VirtualMachine", true),
            contender(12, "cargo", false),
        ];
        let probe = probe_poison(&contention_with(&rows), &[], None);
        let mut pids: Vec<u32> = probe.poison.iter().map(|p| p.pid).collect();
        pids.sort();
        assert_eq!(pids, vec![10, 12]);
        assert!(probe.vm_exempt.is_empty() && probe.vm_shared.is_empty());
    }

    #[test]
    fn resolve_job_id_accepts_full_ids_verbatim_and_refuses_unknown_short_ones() {
        let root = std::env::temp_dir().join(format!("am060_{}", std::process::id()));
        fs::create_dir_all(root.join("queue")).unwrap();
        fs::create_dir_all(root.join("logs")).unwrap();
        let full = "01a1de08-70f6-7ef3-ac4e-8fd4e9ef47b7";
        fs::write(root.join("queue").join(format!("{full}.json")), "{}").unwrap();
        // Full id passes through verbatim.
        assert_eq!(resolve_job_id(&root, full).unwrap(), full);
        // The short id the status panel renders resolves to it.
        assert_eq!(resolve_job_id(&root, "e9ef47b7").unwrap(), full);
        // An unknown short id refuses, naming the resolution set - never a
        // false "no such job" about a full id that was never tried.
        let error = format!("{}", resolve_job_id(&root, "deadbeef").unwrap_err());
        assert!(
            error.contains("deadbeef") && error.contains("full uuid"),
            "{error}"
        );
        // Ambiguity refuses with both candidates named.
        let second = "01a1de08-70f6-7ef3-ac4e-5f5ce9ef47b7";
        fs::write(root.join("logs").join(format!("{second}.log")), "").unwrap();
        let error = format!("{}", resolve_job_id(&root, "e9ef47b7").unwrap_err());
        assert!(error.contains("2 jobs"), "{error}");
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn shell_command_shells_a_split_compound_first_element_instead_of_enoent() {
        // sprint!058: `ARMS="p1 p2" bash x.sh` pre-split by a Zed terminal
        // arrives with argv[0] holding whitespace - the direct-spawn arm
        // would ENOENT. The shell arm runs the joined line like the
        // single-element workaround form.
        let shell = if cfg!(windows) { "cmd" } else { "sh" };
        let argv = vec!["echo".into()];
        let single_command = shell_command(&argv);
        assert_eq!(single_command.get_program().to_string_lossy(), "echo");
        let compound = shell_command(&["ARMS=p1 p2 bash -c echo hi".to_string()]);
        assert_eq!(compound.get_program().to_string_lossy(), shell);
        let compound2 = shell_command(&[
            "ARMS=p1 p2".to_string(),
            "bash".to_string(),
            "-c".to_string(),
            "echo".to_string(),
        ]);
        assert_eq!(compound2.get_program().to_string_lossy(), shell);
    }

    #[test]
    fn shell_command_shells_an_unexpanded_home_instead_of_enoent() {
        // 2026-12-01 bmo: both died `could not start: No such file or directory`
        // with the target present - the direct spawn never expands `$HOME`/`~`.
        let shell = if cfg!(windows) { "cmd" } else { "sh" };
        for argv in [
            vec!["$HOME/i1243-chain.sh".to_string()],
            vec![
                "~/.cargo/bin/agent-mail".to_string(),
                "rig".to_string(),
                "sync".to_string(),
            ],
        ] {
            let program = shell_command(&argv)
                .get_program()
                .to_string_lossy()
                .into_owned();
            assert_eq!(program, shell, "{argv:?}");
        }
        // A plain path still spawns directly (no shell in the middle).
        let direct = shell_command(&["/usr/bin/true".to_string(), "x~y$".to_string()]);
        assert_eq!(direct.get_program().to_string_lossy(), "/usr/bin/true");
    }

    #[test]
    fn a_vm_born_after_start_without_a_vm_cap_classifies_own_by_lstart_not_poison() {
        // sprint!054 exact victim shape: no `vm` cap declared, the job's own
        // Docker Desktop VM appears AFTER the quiet pre-window and stamped
        // POISONED x6. The every-exclusive policy's own-window classifies it.
        let rows = vec![
            contender_lstart(
                8326,
                "com.apple.Virtualization.VirtualMachine",
                true,
                Some(1_000_000_003), // lstart 3 s after the job start
            ),
            contender(9, "p633_p21.py", true), // a real foreign process, no vm class
        ];
        let probe = probe_poison(
            &contention_with(&rows),
            &[],
            Some(&VmPolicy {
                start_pids: Default::default(),
                own_window: Some((1_000_000_000, 1_000_000_120)),
            }),
        );
        assert_eq!(
            probe.vm_exempt.len(),
            1,
            "the job's own VM is own-vm, never POISONED"
        );
        assert_eq!(probe.vm_exempt[0].pid, 8326);
        assert_eq!(
            probe.poison.len(),
            1,
            "the real foreign process still poisons"
        );
        assert_eq!(probe.poison[0].pid, 9);
    }

    #[test]
    fn a_pre_existing_vm_with_lstart_before_the_window_stays_shared() {
        let rows = vec![contender_lstart(
            100,
            "com.apple.Virtualization.VirtualMachine",
            true,
            Some(999_999_500), // started BEFORE the job
        )];
        let probe = probe_poison(
            &contention_with(&rows),
            &[],
            Some(&VmPolicy {
                start_pids: Default::default(),
                own_window: Some((1_000_000_000, 1_000_000_120)),
            }),
        );
        assert_eq!(
            probe.poison.len(),
            1,
            "a pre-existing VM stays poison (the issue's bullet 2)"
        );
        assert!(probe.vm_shared.is_empty() && probe.vm_exempt.is_empty());
    }

    #[test]
    fn an_unfetched_lstart_poisons_fail_closed() {
        // The detector's real job stands: no correlation evidence = no
        // own-vm claim.
        let rows = vec![contender(
            200,
            "com.apple.Virtualization.VirtualMachine",
            true,
        )];
        let probe = probe_poison(
            &contention_with(&rows),
            &[],
            Some(&VmPolicy {
                start_pids: Default::default(),
                own_window: Some((1_000_000_000, 1_000_000_120)),
            }),
        );
        assert_eq!(probe.poison.len(), 1, "uncorrelatable vm poisons");
        assert!(probe.vm_exempt.is_empty());
    }

    #[test]
    fn exempted_vms_are_recorded_never_laundered_and_deduped_by_pid() {
        let rows = vec![contender_lstart(
            10,
            "com.apple.Virtualization.VirtualMachine",
            true,
            Some(5_000_000_000), // inside the job's own window
        )];
        let probe = probe_poison(
            &contention_with(&rows),
            &[],
            Some(&VmPolicy {
                start_pids: Default::default(),
                own_window: Some((5_000_000_000, 5_000_000_120)),
            }),
        );
        assert_eq!(probe.vm_exempt.len(), 1);
        assert_eq!(
            probe.vm_exempt[0].name,
            "com.apple.Virtualization.VirtualMachine"
        );
        assert_eq!(
            probe.vm_exempt[0].command, None,
            "the full record is kept: name, pid, at"
        );
        // Dedup: the same pid never double-records across probes.
        let known = &probe.vm_exempt;
        let probe2 = probe_poison(
            &contention_with(&rows),
            known,
            Some(&VmPolicy {
                start_pids: Default::default(),
                own_window: None,
            }),
        );
        assert!(
            probe2.vm_exempt.is_empty(),
            "pid-dedup suppresses the repeat"
        );
    }

    #[test]
    fn rig_caps_strip_the_job_side_vm_declaration() {
        let needs = Needs {
            cores: 1.0,
            mem_gb: 1.0,
            gpu_mem_gb: 0.0,
            caps: vec!["vm".into(), "cuda".into()],
        };
        assert_eq!(needs.rig_caps(), vec!["cuda"]);
        let plain = Needs::default();
        assert!(plain.rig_caps().is_empty());
    }

    #[test]
    fn holder_alive_matches_executor_command_lines_only() {
        let lines = vec![
            "/Applications/Zed Dev.app/Contents/MacOS/zed rig exec 01aaa".to_string(),
            "/Users/k/.cargo/bin/agent-mail rig exec 01bbb".to_string(),
            "grep rig exec 01aaa somewhere".to_string(),
            "cargo test --lib".to_string(),
        ];
        assert!(holder_alive(&lines, "01aaa"));
        assert!(holder_alive(&lines, "01bbb"));
        assert!(
            !holder_alive(&lines, "01ccc"),
            "an unclaimed id has no holder"
        );
        assert!(!holder_alive(&[], "01aaa"));
    }

    /// sprint!087 F1: an exclusive job claimed (`.starting`) but not yet
    /// recorded already holds the rig — the shared job queued behind it is
    /// not admitted inside the claim window. Pre-087 the scheduler counted
    /// only `*.json` records, so `admit` saw an empty rig and tried to start
    /// the shared job (here: an Err, since tests cannot spawn executors).
    #[cfg(unix)]
    #[test]
    fn a_claimed_exclusive_job_reserves_the_rig_before_its_record_lands() {
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        room.init("amo").unwrap();
        let running = dir.path().join("jobs/running");
        let queue = dir.path().join("jobs/queue");
        fs::create_dir_all(&running).unwrap();
        fs::create_dir_all(&queue).unwrap();
        let exclusive = job("01exc000000000000000000000000001", Lane::Exclusive, 0.0);
        write_json(
            &running.join(format!("{}.starting", exclusive.id)),
            &exclusive,
        )
        .unwrap();
        let shared = job("01shr000000000000000000000000001", Lane::Shared, 0.0);
        write_json(&queue.join(format!("{}.json", shared.id)), &shared).unwrap();
        let started = room.schedule_jobs_inner(false, true).unwrap();
        assert!(
            started.is_empty(),
            "nothing starts beside a claimed exclusive job"
        );
        assert!(queue.join(format!("{}.json", shared.id)).exists());
        // The pure half: the claim counts as a running exclusive job.
        let claims = starting_claims(&running);
        assert_eq!(claims.len(), 1);
        assert!(
            admit(
                std::slice::from_ref(&shared),
                &claims,
                &capacity(16.0, 0.0),
                true,
                true,
                &NO_QUOTAS
            )
            .is_empty()
        );
        // A claim whose record already landed is not counted twice.
        fs::write(running.join(format!("{}.json", exclusive.id)), "{}").unwrap();
        assert!(starting_claims(&running).is_empty());
    }

    /// sprint!087 F1: an executor that died while its child's process group
    /// still runs no longer frees the rig — the record stays running until
    /// the group is gone, then reaps as `executor-died`.
    #[cfg(unix)]
    #[test]
    // agent-mail is a runtime-free std binary; the smol-preferring lint targets async gpui code.
    #[allow(clippy::disallowed_methods)]
    fn an_orphaned_job_group_holds_the_reservation_until_it_exits() {
        use std::os::unix::process::CommandExt as _;
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        room.init("amo").unwrap();
        let running = dir.path().join("jobs/running");
        fs::create_dir_all(&running).unwrap();
        let mut dead = Command::new("true").spawn().unwrap();
        let dead_pid = dead.id();
        dead.wait().unwrap();
        let mut orphan = Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap();
        let spec = job("01orp000000000000000000000000001", Lane::Exclusive, 0.0);
        let record = JobRecord {
            spec: spec.clone(),
            executor_pid: dead_pid,
            child_pid: Some(orphan.id()),
            started_at: now(),
            ended_at: None,
            outcome: None,
            exit_code: None,
            poisoned: Vec::new(),
            poison_last_seen: None,
            vm_exempt: Vec::new(),
            vm_shared: Vec::new(),
            environment: None,
            measured: None,
            verify_outcome: None,
        };
        let path = running.join(format!("{}.json", spec.id));
        write_json(&path, &record).unwrap();
        room.schedule_jobs_inner(false, false).unwrap();
        assert!(path.exists(), "the live orphan group keeps the job running");
        orphan.kill().unwrap();
        orphan.wait().unwrap();
        room.schedule_jobs_inner(false, false).unwrap();
        assert!(!path.exists(), "a gone group reaps");
        let done: JobRecord = read_json(
            &dir.path()
                .join("jobs/done")
                .join(format!("{}.json", spec.id)),
        )
        .unwrap();
        assert_eq!(done.outcome.as_deref(), Some("executor-died"));
    }

    /// Issue 084 T4: the Windows twin of the unix group-hold test. With a
    /// real `process_alive` a dead executor's still-running child holds the
    /// reservation, and its exit reaps the job `executor-died`.
    #[cfg(windows)]
    #[test]
    #[allow(clippy::disallowed_methods)]
    fn an_orphaned_job_child_holds_the_reservation_until_it_exits() {
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        room.init("amo").unwrap();
        let running = dir.path().join("jobs/running");
        fs::create_dir_all(&running).unwrap();
        let mut dead = Command::new("cmd").args(["/C", "exit 0"]).spawn().unwrap();
        let dead_pid = dead.id();
        dead.wait().unwrap();
        drop(dead);
        wait_until_reads_dead(dead_pid);
        let mut orphan = Command::new("ping")
            .args(["-n", "31", "127.0.0.1"])
            .spawn()
            .unwrap();
        let spec = job("01orp000000000000000000000000002", Lane::Exclusive, 0.0);
        let record = JobRecord {
            spec: spec.clone(),
            executor_pid: dead_pid,
            child_pid: Some(orphan.id()),
            started_at: now(),
            ended_at: None,
            outcome: None,
            exit_code: None,
            poisoned: Vec::new(),
            poison_last_seen: None,
            vm_exempt: Vec::new(),
            vm_shared: Vec::new(),
            environment: None,
            measured: None,
            verify_outcome: None,
        };
        let path = running.join(format!("{}.json", spec.id));
        write_json(&path, &record).unwrap();
        room.schedule_jobs_inner(false, false).unwrap();
        assert!(path.exists(), "the live orphan child keeps the job running");
        orphan.kill().unwrap();
        orphan.wait().unwrap();
        drop(orphan);
        room.schedule_jobs_inner(false, false).unwrap();
        assert!(!path.exists(), "a gone child reaps");
        let done: JobRecord = read_json(
            &dir.path()
                .join("jobs/done")
                .join(format!("{}.json", spec.id)),
        )
        .unwrap();
        assert_eq!(done.outcome.as_deref(), Some("executor-died"));
    }

    /// Issue 084 T4: the 1a6a9194 repro, fixture-sized - a dead executor's
    /// cancel marker is consumed by the reaper sweep even with no live child
    /// to serve it, and the record finishes `cancelled`, not `executor-died`.
    #[cfg(windows)]
    #[test]
    #[allow(clippy::disallowed_methods)]
    fn a_dead_executor_cancel_marker_is_served_by_the_reap_sweep() {
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        room.init("amo").unwrap();
        let running = dir.path().join("jobs/running");
        fs::create_dir_all(&running).unwrap();
        let mut dead = Command::new("cmd").args(["/C", "exit 0"]).spawn().unwrap();
        let dead_pid = dead.id();
        dead.wait().unwrap();
        drop(dead);
        wait_until_reads_dead(dead_pid);
        let spec = job("01can000000000000000000000000003", Lane::Exclusive, 0.0);
        let record = JobRecord {
            spec: spec.clone(),
            executor_pid: dead_pid,
            child_pid: None,
            started_at: now(),
            ended_at: None,
            outcome: None,
            exit_code: None,
            poisoned: Vec::new(),
            poison_last_seen: None,
            vm_exempt: Vec::new(),
            vm_shared: Vec::new(),
            environment: None,
            measured: None,
            verify_outcome: None,
        };
        let path = running.join(format!("{}.json", spec.id));
        write_json(&path, &record).unwrap();
        let cancel = running.join(format!("{}.cancel", spec.id));
        fs::write(&cancel, "").unwrap();
        room.schedule_jobs_inner(false, false).unwrap();
        assert!(!path.exists(), "a dead executor reaps");
        assert!(!cancel.exists(), "the cancel marker is consumed");
        let done: JobRecord = read_json(
            &dir.path()
                .join("jobs/done")
                .join(format!("{}.json", spec.id)),
        )
        .unwrap();
        assert_eq!(done.outcome.as_deref(), Some("cancelled"));
    }

    /// An exited pid can linger in the kernel's process table while handles
    /// are still closing; the reservation-hold direction is alive, so the
    /// tests poll briefly for the dead read instead of asserting instantly.
    #[cfg(windows)]
    fn wait_until_reads_dead(pid: u32) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut alive = crate::process_alive(pid);
        while alive && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(100));
            alive = crate::process_alive(pid);
        }
        assert!(!alive, "pid {pid} still read alive 5s after exit");
    }

    fn poison_at(at: &str, pid: u32) -> Poison {
        Poison {
            at: at.into(),
            pid,
            name: "rustc".into(),
            command: None,
            source: None,
        }
    }

    /// sprint!087 F2: the status tag and end window carry the last sighting
    /// and the clean tail instead of a bare sticky count.
    #[test]
    fn poison_label_carries_last_sighting_and_clean_tail() {
        assert_eq!(poison_tag(0, None, "2026-11-20T14:00:00Z", None), "");
        assert_eq!(
            poison_tag(
                6,
                Some("2026-11-20T13:40:00Z"),
                "2026-11-20T14:27:30Z",
                None
            ),
            " · POISONED ×6, last 13:40Z, clean 47 min since"
        );
        assert_eq!(
            poison_tag(
                2,
                Some("2026-11-20T13:40:00Z"),
                "2026-11-20T13:40:20Z",
                None
            ),
            " · POISONED ×2, last 13:40Z (live)"
        );
        let poisoned = [
            poison_at("2026-11-20T12:05:00Z", 1),
            poison_at("2026-11-20T12:30:00Z", 2),
        ];
        // Pre-087 records carry no last_seen: the newest first-sight stamp.
        assert_eq!(
            poison_last_seen(&poisoned, None),
            Some("2026-11-20T12:30:00Z")
        );
        // A recorded poisoner seen later moves the sighting forward.
        assert_eq!(
            poison_last_seen(&poisoned, Some("2026-11-20T13:00:00Z")),
            Some("2026-11-20T13:00:00Z")
        );
        let window = poison_window(
            &poisoned,
            Some("2026-11-20T13:00:00Z"),
            "2026-11-21T07:00:00Z",
        );
        assert!(window.contains("×2 first 2026-11-20T12:05:00Z"), "{window}");
        assert!(
            window.contains("last seen 2026-11-20T13:00:00Z"),
            "{window}"
        );
        assert!(window.contains("clean for the final 1080 min"), "{window}");
        let tainted = poison_window(
            &poisoned,
            Some("2026-11-21T07:00:00Z"),
            "2026-11-21T07:00:00Z",
        );
        assert!(
            tainted.contains("poisoned to the end of the run"),
            "{tainted}"
        );
        assert_eq!(poison_window(&[], None, "2026-11-21T07:00:00Z"), "");
    }

    /// sprint!087 F2: a recorded poisoner still in the contention keeps the
    /// sighting live even though pid dedup hides it from the fresh list.
    #[test]
    fn a_recorded_poisoner_still_running_keeps_the_run_poisoned() {
        let row = |pid: u32| crate::rig::Contender {
            pid,
            name: "rustc".into(),
            cpu_pct: 100.0,
            rss_gb: 1.0,
            arm: "name".into(),
            command: None,
            cwd: None,
            vm_infra: false,
            parent: None,
            source: None,
            lstart_epoch: None,
        };
        let contention = contention_with(&[row(7)]);
        let known = [poison_at("2026-11-20T12:05:00Z", 7)];
        assert!(still_poisoning(&contention, &known));
        assert!(probe_poison(&contention, &known, None).poison.is_empty());
        assert!(!still_poisoning(&contention_with(&[row(8)]), &known));
    }

    #[cfg(unix)]
    #[test]
    fn a_stranded_starting_claim_past_the_grace_window_is_requeued() {
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        let starting = stranded_claim(&dir, &room, "01str000000000000000000000000001");
        backdate(&starting, 300);
        // Age-only recovery: past the grace window the claim is requeued
        // even if some live process's argv claims to hold it.
        let recovered = room.recover_stranded_starting(&dir.path().join("jobs/running"));
        assert_eq!(recovered, 1);
        assert!(!starting.exists());
        let spec: JobSpec = read_json(
            &dir.path()
                .join("jobs/queue")
                .join("01str000000000000000000000000001.json"),
        )
        .unwrap();
        assert_eq!(spec.title, "01str000000000000000000000000001");
    }

    #[cfg(unix)]
    #[test]
    fn a_fresh_starting_claim_is_left_for_its_executor() {
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        let starting = stranded_claim(&dir, &room, "01frs000000000000000000000000001");
        // No backdate: the grace window covers spawn latency.
        let recovered = room.recover_stranded_starting(&dir.path().join("jobs/running"));
        assert_eq!(recovered, 0);
        assert!(starting.exists(), "the executor may still consume it");
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_starting_marker_is_removed_as_debris() {
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        let starting = stranded_claim(&dir, &room, "01jnk000000000000000000000000001");
        fs::write(&starting, "not json").unwrap();
        backdate(&starting, 300);
        let recovered = room.recover_stranded_starting(&dir.path().join("jobs/running"));
        assert_eq!(recovered, 1);
        assert!(!starting.exists());
        assert!(
            !dir.path()
                .join("jobs/queue")
                .join("01jnk000000000000000000000000001.json")
                .exists(),
            "debris never re-enters the queue"
        );
    }

    #[cfg(unix)]
    #[test]
    fn cancelling_a_stranded_claim_removes_it_and_releases_the_key() {
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        room.init("amo").unwrap();
        // Key release rides the orchestrator route; make this rig its own
        // orchestrator so the release runs locally in the test.
        let rigs_path = room.home().join("rigs.json");
        let mut rigs: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&rigs_path).unwrap()).unwrap();
        rigs["orchestrator"] = serde_json::Value::String("amo".into());
        fs::write(&rigs_path, serde_json::to_string(&rigs).unwrap() + "\n").unwrap();
        let mut spec = job("01stc000000000000000000000000001", Lane::Shared, 0.0);
        spec.key = Some("bench:x@abc:cell".into());
        let queue = dir.path().join("jobs/queue");
        fs::create_dir_all(&queue).unwrap();
        fs::create_dir_all(dir.path().join("jobs/running")).unwrap();
        write_json(&queue.join(format!("{}.json", spec.id)), &spec).unwrap();
        let starting = dir
            .path()
            .join("jobs/running")
            .join(format!("{}.starting", spec.id));
        fs::rename(queue.join(format!("{}.json", spec.id)), &starting).unwrap();
        // Key claimed at submit; the stranded cancel must hand it back.
        let claim = KeyClaim {
            key: spec.key.clone().unwrap(),
            rig: "amo".into(),
            id: spec.id.clone(),
            notify: None,
            tenant: None,
        };
        room.claim_key(&claim).unwrap();
        let verdict = room.cancel_job(&spec.id).unwrap();
        assert!(verdict.contains("stranded"), "{verdict}");
        assert!(!starting.exists());
        // The key is free again.
        let reclaim = KeyClaim {
            key: "bench:x@abc:cell".into(),
            rig: "amo".into(),
            id: "other".into(),
            notify: None,
            tenant: None,
        };
        assert_eq!(room.claim_key(&reclaim).unwrap(), KeyOutcome::Claimed);
    }
    #[test]
    fn guard_is_pure_and_testable() {
        let flag: std::sync::OnceLock<()> = std::sync::OnceLock::new();
        let err = require_standalone_in(&flag).unwrap_err();
        assert!(err.to_string().contains("embedded host"));
        flag.set(()).ok();
        require_standalone_in(&flag).unwrap();
    }

    #[test]
    fn reap_only_sweep_never_takes_the_queue() {
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().join("mailroom"));
        let queue = room.jobs_dir("queue");
        fs::create_dir_all(&queue).unwrap();
        // a job that WOULD fit: the starting sweep must leave it queued
        let spec = r#"{"id":"i040reap","rig":"amo","os":"macos","at":"","cores":1,"quiet":true}"#;
        fs::write(queue.join("i040reap.json"), spec).unwrap();
        room.schedule_jobs_inner(false, false).unwrap();
        assert!(
            queue.join("i040reap.json").exists(),
            "reap-only must not consume the queue"
        );
        assert!(!room.jobs_dir("running").join("i040reap.starting").exists());
    }

    #[test]
    fn probe_sweep_outcomes_are_posture_pinned() {
        use crate::rig::{ProbeSweep, probe_sweep};
        assert_eq!(probe_sweep(true), ProbeSweep::Schedule);
        assert_eq!(probe_sweep(false), ProbeSweep::ReapOnly);
    }

    // ── Issue 085: the move ─────────────────────────────────

    fn rehome_room() -> (tempfile::TempDir, Mailroom) {
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        room.init("bmo").unwrap();
        // This rig is its own referee, so key moves run local in tests.
        let rigs_path = dir.path().join("rigs.json");
        fs::write(
            &rigs_path,
            r#"{"self":"bmo","orchestrator":"bmo","rigs":{"bmo":{"ssh":[]},"amo":{"ssh":[]}}}"#,
        )
        .unwrap();
        (dir, room)
    }

    #[test]
    fn a_moved_job_leaves_the_source_queue_and_lands_on_the_target() {
        let (_dir, room) = rehome_room();
        let (target_dir, target_room) = rehome_room();
        let _ = &target_dir;
        fs::create_dir_all(room.jobs_dir("queue")).unwrap();
        let mut spec = job("rehome-me", Lane::Shared, 1.0);
        spec.movable = true;
        spec.key = Some("bench-77".into());
        spec.notify = Some("sub@amo".into());
        spec.est_secs = Some(600);
        write_json(&room.jobs_dir("queue").join("rehome-me.json"), &spec).unwrap();
        // The key referee holds the job at bmo.
        room.claim_key(&KeyClaim {
            key: "bench-77".into(),
            rig: "bmo".into(),
            id: "rehome-me".into(),
            notify: spec.notify.clone(),
            tenant: None,
        })
        .unwrap();
        // The target side "enqueue": write the spec into the second home's
        // queue, exactly what the remote `rig enqueue` would do there.
        fs::create_dir_all(target_room.jobs_dir("queue")).unwrap();
        let verdict = room
            .rehome("rehome-me", &spec, "bmo", "amo", |spec| {
                write_json(
                    &target_room
                        .jobs_dir("queue")
                        .join(format!("{}.json", spec.id)),
                    spec,
                )
                .unwrap();
                Ok(())
            })
            .unwrap();
        assert!(verdict.contains("bmo -> amo"), "{verdict}");
        assert!(!room.jobs_dir("queue").join("rehome-me.json").exists());
        assert!(!room.jobs_dir("queue").join("rehome-me.moving").exists());
        let moved: JobSpec =
            read_json(&target_room.jobs_dir("queue").join("rehome-me.json")).unwrap();
        assert_eq!(moved.id, "rehome-me");
        assert_eq!(moved.key.as_deref(), Some("bench-77"));
        assert_eq!(moved.notify.as_deref(), Some("sub@amo"));
        assert_eq!(moved.est_secs, Some(600));
        assert!(moved.movable);
        // The referee record follows: a same-key resubmit learns the new rig.
        let record: KeyRecord = read_json(
            &room
                .jobs_dir("keys")
                .join(format!("{}.json", key_file_name("bench-77"))),
        )
        .unwrap();
        assert_eq!(record.rig, "amo");
    }

    #[test]
    fn a_failed_target_enqueue_restores_the_source_queue() {
        let (_dir, room) = rehome_room();
        fs::create_dir_all(room.jobs_dir("queue")).unwrap();
        let spec = job("stays-here", Lane::Shared, 1.0);
        write_json(&room.jobs_dir("queue").join("stays-here.json"), &spec).unwrap();
        let error = room
            .rehome("stays-here", &spec, "bmo", "amo", |_| {
                Err(anyhow::anyhow!("target unreachable"))
            })
            .unwrap_err();
        assert!(error.to_string().contains("stays in the bmo queue"));
        // Byte-identical: the spec is back under its own name, no debris.
        let restored: JobSpec = read_json(&room.jobs_dir("queue").join("stays-here.json")).unwrap();
        assert_eq!(restored.id, "stays-here");
        assert!(!room.jobs_dir("queue").join("stays-here.moving").exists());
    }

    #[test]
    fn move_refusals_leave_the_queue_untouched() {
        let (_dir, room) = rehome_room();
        fs::create_dir_all(room.jobs_dir("queue")).unwrap();
        let mut exclusive = job("excl", Lane::Exclusive, 1.0);
        exclusive.verify = None;
        write_json(&room.jobs_dir("queue").join("excl.json"), &exclusive).unwrap();
        let mut verifier = job("ver", Lane::Shared, 1.0);
        verifier.verify = Some(VerifySpec {
            origin_job: "orig".into(),
            produced_on: "bmo".into(),
            manifest_blake3: blake3::hash(b"manifest").to_string(),
            baseline: baseline(),
        });
        write_json(&room.jobs_dir("queue").join("ver.json"), &verifier).unwrap();

        // Exclusive and verify refuse without --force-exclusive.
        assert!(room.move_job_local("excl", "amo", false).is_err());
        assert!(room.move_job_local("ver", "amo", false).is_err());
        assert!(room.jobs_dir("queue").join("excl.json").exists());
        assert!(room.jobs_dir("queue").join("ver.json").exists());
        // Same-rig target refuses.
        assert!(room.move_job_local("excl", "bmo", true).is_err());
        // Unknown job refuses.
        assert!(room.move_job_local("nope", "amo", false).is_err());
        // The queue still holds exactly the two specs.
        assert_eq!(json_files(&room.jobs_dir("queue")).len(), 2);
    }

    #[test]
    fn move_key_refuses_a_foreign_id() {
        let (_dir, room) = rehome_room();
        room.claim_key(&KeyClaim {
            key: "k1".into(),
            rig: "bmo".into(),
            id: "job-1".into(),
            notify: None,
            tenant: None,
        })
        .unwrap();
        room.move_key("k1", "job-1", "amo").unwrap();
        assert!(room.move_key("k1", "job-2", "amo").is_err());
    }

    #[test]
    fn movable_defaults_follow_the_submitter_shape() {
        let clean = vec!["cargo".to_string(), "test".to_string()];
        let homey = vec!["/Users/katopz/git/x/run.sh".to_string()];
        let scratchy = vec!["bash".to_string(), "/tmp/p095/run.sh".to_string()];
        // auto + Shared + clean paths: movable.
        assert!(default_movable(
            true,
            Lane::Shared,
            &clean,
            None,
            None,
            false
        ));
        // A named rig, Shared, clean paths: movable.
        assert!(default_movable(
            false,
            Lane::Shared,
            &clean,
            None,
            None,
            false
        ));
        // Exclusive named: pinned (a moved benchmark measures a different box).
        assert!(!default_movable(
            false,
            Lane::Exclusive,
            &clean,
            None,
            None,
            false
        ));
        // Rig-specific paths pin: a home path, a per-rig scratch dir.
        assert!(!default_movable(
            true,
            Lane::Shared,
            &homey,
            None,
            None,
            false
        ));
        assert!(!default_movable(
            true,
            Lane::Shared,
            &scratchy,
            None,
            None,
            false
        ));
        // A rig-specific cwd pins too.
        assert!(!default_movable(
            true,
            Lane::Shared,
            &clean,
            Some("/tmp/p095"),
            None,
            false
        ));
        // Verify runs always pin (the cell answers for its producing rig).
        assert!(!default_movable(
            true,
            Lane::Shared,
            &clean,
            None,
            None,
            true
        ));
    }

    // ── Issue 088: tenancy ──────────────────────────────────────

    fn tenant_job(id: &str, tenant: &str, submitted_at: &str, est_secs: u64) -> JobSpec {
        let mut spec = job(id, Lane::Shared, 1.0);
        spec.tenant = Some(tenant.into());
        spec.submitted_at = submitted_at.into();
        spec.est_secs = Some(est_secs);
        spec
    }

    fn estimated_job(id: &str, lane: Lane, est_secs: u64, submitted_at: &str) -> JobSpec {
        let mut spec = job(id, lane, 1.0);
        spec.est_secs = Some(est_secs);
        spec.submitted_at = submitted_at.into();
        spec
    }

    fn quotas(rows: &[(&str, Option<usize>, Option<usize>)]) -> crate::tenant::TenantQuotas {
        rows.iter()
            .map(|(tenant, max_running, max_queued)| {
                (
                    (*tenant).to_string(),
                    crate::tenant::TenantQuota {
                        max_running: *max_running,
                        max_queued: *max_queued,
                    },
                )
            })
            .collect()
    }

    fn ids(jobs: &[JobSpec]) -> Vec<&str> {
        jobs.iter().map(|job| job.id.as_str()).collect()
    }

    /// The pre-088 `sort_queue`, verbatim: what a build without tenancy
    /// produces. A tenant-less queue must match it exactly.
    fn incumbent_order(queue: &mut [JobSpec]) {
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
                (rank, est, job.submitted_at.clone())
            };
            key(left)
                .cmp(&key(right))
                .then_with(|| left.id.cmp(&right.id))
        });
    }

    fn key_claim(key: &str, id: &str, tenant: Option<&str>) -> KeyClaim {
        KeyClaim {
            key: key.into(),
            rig: "bmo".into(),
            id: id.into(),
            notify: Some(format!("{id}@m3")),
            tenant: tenant.map(str::to_string),
        }
    }

    // ── quotas ──

    #[test]
    fn a_tenant_at_its_running_cap_waits_even_when_it_fits() {
        // 16 cores, each job asks 1: everything fits on resources alone.
        let room = capacity(16.0, 0.0);
        let quota = quotas(&[("partner-a", Some(1), None)]);
        let queue = [
            tenant_job("a1", "partner-a", "t1", 3600),
            tenant_job("a2", "partner-a", "t2", 3600),
            tenant_job("b1", "partner-b", "t3", 3600),
        ];
        // a1 takes the single slot; a2 WAITS though it fits; b1 backfills.
        assert_eq!(
            admit(&queue, &[], &room, false, true, &quota),
            vec!["a1", "b1"]
        );
        // With a1 already running, the next partner-a job still waits.
        let running = [tenant_job("a0", "partner-a", "t0", 3600)];
        assert_eq!(
            admit(&queue, &running, &room, false, true, &quota),
            vec!["b1"]
        );
    }

    #[test]
    fn a_running_cap_is_released_when_the_tenants_job_ends() {
        let room = capacity(16.0, 0.0);
        let quota = quotas(&[("partner-a", Some(1), None)]);
        let queue = [
            tenant_job("a2", "partner-a", "t2", 3600),
            tenant_job("b1", "partner-b", "t3", 3600),
        ];
        let running = [tenant_job("a1", "partner-a", "t1", 3600)];
        // a1 runs: a2 is at the cap and waits.
        assert_eq!(
            admit(&queue, &running, &room, false, true, &quota),
            vec!["b1"]
        );
        // a1 ended (running is empty): the cap is free and a2 starts.
        assert_eq!(
            admit(&queue, &[], &room, false, true, &quota),
            vec!["a2", "b1"]
        );
    }

    #[test]
    fn jobs_admitted_in_the_same_pass_count_against_the_running_cap() {
        let room = capacity(16.0, 0.0);
        let quota = quotas(&[("partner-a", Some(2), None)]);
        let queue = [
            tenant_job("a1", "partner-a", "t1", 3600),
            tenant_job("a2", "partner-a", "t2", 3600),
            tenant_job("a3", "partner-a", "t3", 3600),
            tenant_job("a4", "partner-a", "t4", 3600),
        ];
        assert_eq!(
            admit(&queue, &[], &room, false, true, &quota),
            vec!["a1", "a2"],
            "a tenant at 0 running cannot start its whole queue in one sweep"
        );
    }

    #[test]
    fn a_tenant_cannot_park_more_than_its_queued_share_ahead_of_others() {
        let room = capacity(16.0, 0.0);
        let quota = quotas(&[("partner-a", None, Some(2))]);
        let queue = [
            tenant_job("a1", "partner-a", "t1", 3600),
            tenant_job("a2", "partner-a", "t2", 3600),
            tenant_job("a3", "partner-a", "t3", 3600),
            tenant_job("a4", "partner-a", "t4", 3600),
            tenant_job("b1", "partner-b", "t5", 3600),
        ];
        // a1 and a2 hold the share; a3/a4 wait beyond it; b1 still runs.
        assert_eq!(
            admit(&queue, &[], &room, false, true, &quota),
            vec!["a1", "a2", "b1"]
        );
        // A waiting job occupies its share slot too: with a0 running under a
        // running cap of 1, a1 fills share slot 0, a2 slot 1, and a3 is past
        // the share — only partner-b's job starts.
        let both = quotas(&[("partner-a", Some(1), Some(2))]);
        let running = [tenant_job("a0", "partner-a", "t0", 3600)];
        let queue = [
            tenant_job("a1", "partner-a", "t1", 3600),
            tenant_job("a2", "partner-a", "t2", 3600),
            tenant_job("a3", "partner-a", "t3", 3600),
            tenant_job("b1", "partner-b", "t4", 3600),
        ];
        assert_eq!(
            admit(&queue, &running, &room, false, true, &both),
            vec!["b1"]
        );
    }

    #[test]
    fn unset_tenant_jobs_are_never_quota_limited_and_exclusive_stays_agnostic() {
        let room = capacity(16.0, 0.0);
        // Rows that would lock the tenant out entirely if they applied.
        let quota = quotas(&[("partner-a", Some(0), Some(0))]);
        let queue = [job("p1", Lane::Shared, 1.0), job("p2", Lane::Shared, 1.0)];
        assert_eq!(
            admit(&queue, &[], &room, false, true, &quota),
            vec!["p1", "p2"],
            "first-party traffic ignores every quota row"
        );
        // A tenant with no row is unlimited.
        let queue = [
            tenant_job("c1", "partner-c", "t1", 3600),
            tenant_job("c2", "partner-c", "t2", 3600),
        ];
        assert_eq!(
            admit(&queue, &[], &room, false, true, &quota),
            vec!["c1", "c2"]
        );
        // An Exclusive job takes the whole box: quotas never gate it, and it
        // still blocks the line behind it.
        let mut exclusive = tenant_job("ax", "partner-a", "t1", 3600);
        exclusive.lane = Lane::Exclusive;
        let queue = [exclusive, tenant_job("b1", "partner-b", "t2", 3600)];
        assert_eq!(admit(&queue, &[], &room, true, true, &quota), vec!["ax"]);
    }

    // ── fairness ──

    #[test]
    fn fairness_boosts_the_longest_waiting_tenant_inside_a_tier_and_stays_deterministic() {
        // Hours tier for all three. partner-a floods with SHORT estimates
        // after partner-b's long job was already waiting.
        let mut queue = vec![
            tenant_job("a4", "partner-a", "t6", 600),
            tenant_job("a5", "partner-a", "t7", 600),
            tenant_job("b1", "partner-b", "t4", 7200),
        ];
        sort_queue(&mut queue);
        // PRE-REGISTERED CELL 1 — the boost: b1 (waiting since t4) outranks the
        // whole partner-a stream even though a4/a5 estimate shorter.
        assert_eq!(ids(&queue), ["b1", "a4", "a5"]);
        // The incumbent order would put the shorter estimates first and starve
        // b1 behind the stream — the monotony issue 088 names.
        let mut incumbent = queue.clone();
        incumbent_order(&mut incumbent);
        assert_eq!(ids(&incumbent), ["a4", "a5", "b1"]);
        // PRE-REGISTERED CELL 2 — determinism: any input permutation of the
        // same queue state yields the same order.
        for permutation in [[2usize, 0, 1], [1, 2, 0], [2, 1, 0]] {
            let mut shuffled: Vec<JobSpec> = permutation
                .iter()
                .map(|index| queue[*index].clone())
                .collect();
            sort_queue(&mut shuffled);
            assert_eq!(ids(&shuffled), ["b1", "a4", "a5"], "{permutation:?}");
        }
    }

    #[test]
    fn two_tenants_interleave_under_one_tier_as_each_slot_frees() {
        // Two slots on the rig, each job takes one. a submitted everything
        // first; b's job must not wait for a's whole stream to drain once b
        // has become the longest waiter.
        let room = capacity(2.0, 0.0);
        let a = |id: &str, at: &str| tenant_job(id, "partner-a", at, 7200);
        let b = |id: &str, at: &str| tenant_job(id, "partner-b", at, 7200);
        let mut state = vec![
            a("a1", "t1"),
            a("a2", "t2"),
            a("a3", "t3"),
            b("b1", "t4"),
            a("a4", "t5"),
        ];
        sort_queue(&mut state);
        assert_eq!(
            ids(&state),
            ["a1", "a2", "a3", "a4", "b1"],
            "a's stream ranks first while it holds the oldest waiting job"
        );
        let started = admit(&state, &[], &room, false, true, &NO_QUOTAS);
        assert_eq!(
            started,
            ["a1", "a2"],
            "two slots, both to the longest waiter"
        );
        // a1 ends: a still holds the oldest queued job (t2 is running, t3 is
        // queued), so a3 takes the free slot.
        let mut running = vec![a("a2", "t2")];
        state.retain(|job| !["a1", "a2"].contains(&job.id.as_str()));
        sort_queue(&mut state);
        assert_eq!(
            admit(&state, &running, &room, false, true, &NO_QUOTAS),
            vec!["a3"]
        );
        // a2 and a3 ended: a's oldest queued is now t5 and b's is t4 — b has
        // waited longest, so b1 takes the free slot ahead of a4.
        running.clear();
        state.retain(|job| job.id != "a3");
        sort_queue(&mut state);
        assert_eq!(
            ids(&state),
            ["b1", "a4"],
            "the boost follows the live queue state"
        );
        assert_eq!(
            admit(&state, &running, &room, false, true, &NO_QUOTAS),
            vec!["b1", "a4"]
        );
    }

    #[test]
    fn urgent_jobs_stay_fifo_whatever_the_tenant_and_ties_pin_on_the_tenant_name() {
        let mut u1 = tenant_job("u1", "partner-zeta", "t3", 999);
        u1.urgent = true;
        let mut u2 = tenant_job("u2", "partner-alpha", "t4", 1);
        u2.urgent = true;
        let mut queue = vec![
            tenant_job("b-old", "partner-b", "t1", 7200),
            u2,
            tenant_job("a-old", "partner-a", "t2", 7200),
            u1,
            tenant_job("plain", "partner-c", "t0", 7200),
        ];
        sort_queue(&mut queue);
        // Urgents first, FIFO among themselves (human-ranked, no fairness
        // rank): u1 (t3) before u2 (t4) although alpha < zeta by name and u2's
        // estimate is tiny. Behind them the tier ranks by waiting age.
        assert_eq!(ids(&queue), ["u1", "u2", "plain", "b-old", "a-old"]);
        // Equal oldest timestamps pin the rank on the tenant name.
        let mut tied = vec![
            tenant_job("z1", "partner-zeta", "t1", 7200),
            tenant_job("a1", "partner-alpha", "t1", 7200),
        ];
        sort_queue(&mut tied);
        assert_eq!(ids(&tied), ["a1", "z1"]);
    }

    #[test]
    fn fairness_stays_inside_its_tier() {
        // partner-b waited longest, but its job is in the days tier: the
        // minutes-tier job of the flooding tenant still runs first.
        let mut queue = vec![
            tenant_job("b-days", "partner-b", "t1", 3 * TIER_DAYS_SECS),
            tenant_job("a-min", "partner-a", "t9", 45),
        ];
        sort_queue(&mut queue);
        assert_eq!(ids(&queue), ["a-min", "b-days"]);
    }

    // ── byte identity ──

    #[test]
    fn unset_tenant_sort_and_admit_are_byte_identical() {
        // A mixed first-party queue: the fairness rank must tie everywhere.
        let mut queue = vec![
            job("unknown", Lane::Shared, 1.0),
            estimated_job("days", Lane::Exclusive, 3 * TIER_DAYS_SECS, "t1"),
            estimated_job("probe", Lane::Exclusive, 45, "t2"),
            estimated_job("sweep", Lane::Shared, 900, "t5"),
            estimated_job("canary", Lane::Exclusive, 1800, "t3"),
        ];
        queue[0].submitted_at = "t4".into();
        let mut expected = queue.clone();
        incumbent_order(&mut expected);
        let mut actual = queue.clone();
        sort_queue(&mut actual);
        assert_eq!(ids(&actual), ids(&expected));
        assert_eq!(
            ids(&actual),
            ["probe", "sweep", "canary", "unknown", "days"]
        );
        // Rotation-invariant: the order is a pure function of queue state.
        let mut rotated = queue.clone();
        rotated.rotate_left(2);
        sort_queue(&mut rotated);
        assert_eq!(ids(&rotated), ids(&actual));
        // Admit: quota rows exist for other tenants, first-party jobs ignore
        // them — the decision equals the no-quota decision.
        let quota = quotas(&[("partner-a", Some(0), Some(0))]);
        let capacity = capacity(16.0, 0.0);
        let running = [estimated_job("r", Lane::Shared, 4, "t0")];
        assert_eq!(
            admit(&queue, &running, &capacity, false, true, &quota),
            admit(&queue, &running, &capacity, false, true, &NO_QUOTAS)
        );
        assert_eq!(
            admit(&queue, &[], &capacity, true, true, &quota),
            admit(&queue, &[], &capacity, true, true, &NO_QUOTAS),
            "an exclusive head still blocks the line under quotas"
        );
    }

    #[test]
    fn unset_tenant_records_serialize_byte_identically() {
        let spec = job("spec-1", Lane::Shared, 1.0);
        let bytes = String::from_utf8(serde_json::to_vec(&spec).unwrap()).unwrap();
        assert!(!bytes.contains("tenant"), "{bytes}");
        let line = JobLine {
            id: "line-1".into(),
            text: "t".into(),
            ..JobLine::default()
        };
        let bytes = String::from_utf8(serde_json::to_vec(&line).unwrap()).unwrap();
        assert!(!bytes.contains("tenant"), "{bytes}");
        let bytes = serde_json::to_string(&key_claim("k", "j", None)).unwrap();
        assert_eq!(bytes, r#"{"key":"k","rig":"bmo","id":"j","notify":"j@m3"}"#);
        assert_eq!(
            serde_json::to_string(&KeyOutcome::Claimed).unwrap(),
            r#"{"verdict":"claimed"}"#
        );
        assert_eq!(
            serde_json::to_string(&KeyOutcome::Duplicate {
                rig: "bmo".into(),
                id: "j".into()
            })
            .unwrap(),
            r#"{"verdict":"duplicate","rig":"bmo","id":"j"}"#
        );
    }

    // ── the referee ──

    #[test]
    fn referee_same_tenant_joins_and_cross_tenant_joins_refuse_typed() {
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        room.init("amo").unwrap();
        assert_eq!(
            room.claim_key(&key_claim("bench", "j1", Some("partner-a")))
                .unwrap(),
            KeyOutcome::Claimed
        );
        // Same tenant: joins exactly as before — a Duplicate that subscribes.
        assert_eq!(
            room.claim_key(&key_claim("bench", "j2", Some("partner-a")))
                .unwrap(),
            KeyOutcome::Duplicate {
                rig: "bmo".into(),
                id: "j1".into()
            }
        );
        // Cross-tenant: a typed refusal naming both tenants, and the record
        // is untouched — no subscriber added, owner unchanged, no fork.
        let refusal = room
            .claim_key(&key_claim("bench", "j3", Some("partner-b")))
            .unwrap();
        assert_eq!(
            refusal,
            KeyOutcome::CrossTenant {
                owner: Some("partner-a".into()),
                claimant: "partner-b".into()
            }
        );
        let record: KeyRecord = read_json(
            &dir.path()
                .join("jobs/keys")
                .join(format!("{}.json", key_file_name("bench"))),
        )
        .unwrap();
        assert_eq!(record.tenant.as_deref(), Some("partner-a"));
        assert_eq!(
            record.subscribers,
            vec!["j2@m3".to_string()],
            "the foreign claimant was never subscribed"
        );
        // The refusal survives the SSH hop as JSON (a lost verdict would read
        // as "orchestrator unreachable" and the job would queue anyway).
        assert_eq!(
            serde_json::to_string(&refusal).unwrap(),
            r#"{"verdict":"cross_tenant","owner":"partner-a","claimant":"partner-b"}"#
        );
        let wire = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&refusal).unwrap());
        assert_eq!(decode::<KeyOutcome>(&wire).unwrap(), refusal);
    }

    #[test]
    fn unset_tenant_joins_keep_todays_behavior() {
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        room.init("amo").unwrap();
        // (None, None): today's behavior — a Duplicate that subscribes.
        assert_eq!(
            room.claim_key(&key_claim("plain", "j1", None)).unwrap(),
            KeyOutcome::Claimed
        );
        assert_eq!(
            room.claim_key(&key_claim("plain", "j2", None)).unwrap(),
            KeyOutcome::Duplicate {
                rig: "bmo".into(),
                id: "j1".into()
            }
        );
        // The record is byte-identical to a pre-tenancy one: no tenant key.
        let bytes = fs::read(
            dir.path()
                .join("jobs/keys")
                .join(format!("{}.json", key_file_name("plain"))),
        )
        .unwrap();
        assert!(!String::from_utf8_lossy(&bytes).contains("tenant"));
        // (Some owner, None claimant): first-party joins any key, as before.
        assert_eq!(
            room.claim_key(&key_claim("owned", "k1", Some("partner-a")))
                .unwrap(),
            KeyOutcome::Claimed
        );
        assert_eq!(
            room.claim_key(&key_claim("owned", "k9", None)).unwrap(),
            KeyOutcome::Duplicate {
                rig: "bmo".into(),
                id: "k1".into()
            }
        );
    }

    #[test]
    fn a_tenant_cannot_join_a_first_party_key() {
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        room.init("amo").unwrap();
        room.claim_key(&key_claim("first-party", "j1", None))
            .unwrap();
        // The owner side is None: the refusal still names both sides.
        assert_eq!(
            room.claim_key(&key_claim("first-party", "j2", Some("partner-b")))
                .unwrap(),
            KeyOutcome::CrossTenant {
                owner: None,
                claimant: "partner-b".into()
            }
        );
        assert_eq!(
            serde_json::to_string(&KeyOutcome::CrossTenant {
                owner: None,
                claimant: "partner-b".into()
            })
            .unwrap(),
            r#"{"verdict":"cross_tenant","owner":null,"claimant":"partner-b"}"#
        );
    }

    // ── surfaces ──

    #[test]
    fn rig_status_lines_and_the_census_carry_the_tenant() {
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        let running_dir = dir.path().join("jobs/running");
        let queued_dir = dir.path().join("jobs/queue");
        let done_dir = dir.path().join("jobs/done");
        for dir in [&running_dir, &queued_dir, &done_dir] {
            fs::create_dir_all(dir).unwrap();
        }
        let mut running = tenant_job(
            "01run00000000000000000000000000001",
            "partner-a",
            "t0",
            3600,
        );
        running.title = "zedia build".into();
        write_json(
            &running_dir.join(format!("{}.json", running.id)),
            &JobRecord {
                spec: running,
                executor_pid: std::process::id(),
                child_pid: None,
                started_at: now(),
                ended_at: None,
                outcome: None,
                exit_code: None,
                poisoned: Vec::new(),
                poison_last_seen: None,
                vm_exempt: Vec::new(),
                vm_shared: Vec::new(),
                environment: None,
                measured: None,
                verify_outcome: None,
            },
        )
        .unwrap();
        let mut queued = tenant_job(
            "01qud00000000000000000000000000001",
            "partner-b",
            &backdated_rfc3339(7_200),
            600,
        );
        queued.title = "partner probe".into();
        write_json(&queued_dir.join(format!("{}.json", queued.id)), &queued).unwrap();
        let plain = job("01pln00000000000000000000000000001", Lane::Shared, 1.0);
        write_json(&queued_dir.join(format!("{}.json", plain.id)), &plain).unwrap();

        let summary = room.job_summary();
        let run = &summary.running[0];
        assert_eq!(run.tenant.as_deref(), Some("partner-a"));
        assert!(
            run.text.contains(" · tenant partner-a · zedia build"),
            "{}",
            run.text
        );
        // The first-party queued line is byte-identical to the old format.
        let first_party = summary
            .queued
            .iter()
            .find(|line| line.id == plain.id)
            .unwrap();
        assert_eq!(first_party.tenant, None);
        assert_eq!(
            first_party.text,
            format!(
                "#2 {} Shared · hours · est - · {} · for -",
                short(&plain.id),
                plain.title
            )
        );
        let partner = summary
            .queued
            .iter()
            .find(|line| line.id == queued.id)
            .unwrap();
        assert_eq!(partner.tenant.as_deref(), Some("partner-b"));
        assert!(
            partner.text.starts_with(&format!(
                "#1 {} Shared · tenant partner-b · hours · est 10m · partner probe",
                short(&queued.id)
            )),
            "{}",
            partner.text
        );
        // The census: one row per tenant, waited-vs-ran.
        let rows = &summary.tenants;
        assert_eq!(rows.len(), 2);
        assert_eq!(
            (rows[0].tenant.as_str(), rows[0].running, rows[0].queued),
            ("partner-a", 1, 0)
        );
        assert_eq!(rows[0].oldest_waited_secs, None);
        assert_eq!(
            (rows[1].tenant.as_str(), rows[1].running, rows[1].queued),
            ("partner-b", 0, 1)
        );
        let waited = rows[1].oldest_waited_secs.unwrap();
        assert!((7_190..=7_210).contains(&waited), "oldest wait {waited}");
    }

    fn backdated_rfc3339(secs_ago: i64) -> String {
        (chrono::Utc::now() - chrono::Duration::seconds(secs_ago))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    }

    #[test]
    fn a_moved_job_carries_its_tenant_and_the_referee_record_follows() {
        let (_dir, room) = rehome_room();
        let (_target_dir, target_room) = rehome_room();
        fs::create_dir_all(room.jobs_dir("queue")).unwrap();
        let mut spec = job("rehome-tenant", Lane::Shared, 1.0);
        spec.tenant = Some("partner-a".into());
        spec.movable = true;
        spec.key = Some("bench-88".into());
        write_json(&room.jobs_dir("queue").join("rehome-tenant.json"), &spec).unwrap();
        room.claim_key(&KeyClaim {
            key: "bench-88".into(),
            rig: "bmo".into(),
            id: "rehome-tenant".into(),
            notify: None,
            tenant: spec.tenant.clone(),
        })
        .unwrap();
        fs::create_dir_all(target_room.jobs_dir("queue")).unwrap();
        let verdict = room
            .rehome("rehome-tenant", &spec, "bmo", "amo", |spec| {
                write_json(
                    &target_room
                        .jobs_dir("queue")
                        .join(format!("{}.json", spec.id)),
                    spec,
                )
                .unwrap();
                Ok(())
            })
            .unwrap();
        assert!(verdict.contains("tenant partner-a"), "{verdict}");
        let moved: JobSpec =
            read_json(&target_room.jobs_dir("queue").join("rehome-tenant.json")).unwrap();
        assert_eq!(moved.tenant.as_deref(), Some("partner-a"));
        // The referee record kept the owner tenant through the re-point.
        let record: KeyRecord = read_json(
            &room
                .jobs_dir("keys")
                .join(format!("{}.json", key_file_name("bench-88"))),
        )
        .unwrap();
        assert_eq!(
            (record.rig.as_str(), record.tenant.as_deref()),
            ("amo", Some("partner-a"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn lifecycle_mail_carries_the_tenant_and_first_party_mail_is_unchanged() {
        for (tenant, id) in [
            (Some("partner-a"), "01tnr000000000000000000000000001"),
            (None, "01pln000000000000000000000000002"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let room = Mailroom::new(dir.path().to_path_buf());
            room.init("bmo").unwrap();
            let mut spec = job(id, Lane::Shared, 0.0);
            spec.tenant = tenant.map(str::to_string);
            spec.notify = Some("sub".into());
            spec.argv = vec!["true".into()];
            let running = dir.path().join("jobs/running");
            fs::create_dir_all(&running).unwrap();
            write_json(&running.join(format!("{id}.starting")), &spec).unwrap();
            fs::create_dir_all(dir.path().join("jobs/logs")).unwrap();
            // A real addressee's inbox exists before its first job mail (issue
            // 061 reroutes a never-seen inbox to jobs-archive).
            let inbox = dir.path().join("inbox/sub");
            for sub in ["tmp", "new", "cur", "later"] {
                fs::create_dir_all(inbox.join(sub)).unwrap();
            }
            room.execute_job(id).unwrap();
            let bodies = fs::read_dir(inbox.join("new"))
                .unwrap()
                .flatten()
                .filter_map(|entry| read_json::<crate::Envelope>(&entry.path()))
                .map(|envelope: crate::Envelope| envelope.body)
                .collect::<Vec<_>>();
            let joined = bodies.join("\n");
            match tenant {
                Some(tenant) => {
                    assert!(
                        joined.contains(&format!("STARTED on bmo (Shared lane), tenant {tenant}:")),
                        "{joined}"
                    );
                    assert!(
                        joined.contains(&format!("DONE on bmo (exit 0), tenant {tenant}:")),
                        "{joined}"
                    );
                }
                None => {
                    assert!(
                        joined.contains("STARTED on bmo (Shared lane): "),
                        "{joined}"
                    );
                    assert!(joined.contains("DONE on bmo (exit 0): "), "{joined}");
                    assert!(!joined.contains("tenant"), "{joined}");
                }
            }
        }
    }

    #[test]
    fn a_malformed_tenant_refuses_at_enqueue_and_never_queues() {
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        room.init("bmo").unwrap();
        for junk in ["", "partner a", "partner/a", "-lead", ".dot"] {
            let mut spec = job("bad-tenant", Lane::Shared, 1.0);
            spec.tenant = Some(junk.into());
            let error = room.enqueue_job(&spec).expect_err(junk);
            assert!(
                error.to_string().contains("--tenant"),
                "{junk:?}: {error:#}"
            );
        }
        let queue = room.jobs_dir("queue");
        assert!(
            !queue.exists() || json_files(&queue).is_empty(),
            "a refused spec never reaches the queue"
        );
    }
}
