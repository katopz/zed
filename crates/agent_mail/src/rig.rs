//! `agent-mail rig status`: what every rig is busy with, in one command
//! (plan 047 P0). Each rig answers `rig probe` with one JSON line; the asking
//! rig fans out over SSH in parallel and renders the result.
//!
//! "Heavy" processes are classified exactly like riir-ai's benchmark quiet
//! gate (`scripts/perf_rematch.sh::classify_contenders`), reading its
//! vocabulary files at runtime so both tools share one definition of a
//! contender. A missing vocabulary makes the rig BLIND, never quiet.

use crate::{Mailroom, process_alive};
use anyhow::{Context as _, Result, bail};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Printed after the probe's JSON line; the SSH reader stops there.
pub const PROBE_END: &str = "agent-mail-probe-end";
const MAX_CWD_LOOKUPS: usize = 6;
const MAX_COMMAND_CHARS: usize = 120;
/// Where orchestrator escalations for the owner land (`owner@m3`).
pub const OWNER_INBOX: &str = "owner";
/// Same-named contenders at or above this count render as one summary line.
const COLLAPSE_AT: usize = 3;
/// Beyond three default intervals without a tick, orchestration is down.
const STALE_ORCHESTRATOR_MINUTES: i64 = 30;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RigProbe {
    pub rig: String,
    pub os: String,
    pub at: String,
    pub cores: usize,
    #[serde(default)]
    pub load1: Option<f64>,
    #[serde(default)]
    pub mem_total_gb: Option<f64>,
    #[serde(default)]
    pub mem_free_gb: Option<f64>,
    #[serde(default)]
    pub disk_free_gb: Option<f64>,
    /// `ac`, `battery 64%`, or absent where there is no battery.
    #[serde(default)]
    pub power: Option<String>,
    /// macOS CPU speed limit; below 100 means thermally throttled.
    #[serde(default)]
    pub cpu_speed_limit: Option<u32>,
    #[serde(default)]
    pub gpus: Vec<Gpu>,
    #[serde(default)]
    pub agents: Vec<Agent>,
    #[serde(default)]
    pub contenders: Vec<Contender>,
    /// `None` when the classifier could run; otherwise why the rig is blind.
    #[serde(default)]
    pub blind: Option<String>,
    pub quiet: bool,
    #[serde(default)]
    pub not_quiet_because: Vec<String>,
    #[serde(default)]
    pub outbox: Vec<(String, usize)>,
    /// `*@rig` messages waiting here while no agent is live to claim one; 0
    /// whenever an agent is, since its poller takes them.
    #[serde(default)]
    pub unclaimable_mail: usize,
    /// Whether any provider's agent is live here to claim `*@rig` mail;
    /// `None` from a binary that predates the field.
    #[serde(default)]
    pub live_agent: Option<bool>,
    /// HEAD of each tracked repo (`riir-*`, `seal-*`, `katgpt-rs`), for drift.
    #[serde(default)]
    pub repos: Vec<RepoHead>,
    /// Set on the orchestrator rig: when its watchdog last ran a full tick.
    #[serde(default)]
    pub watch_last_tick: Option<String>,
    /// Orchestrator escalations waiting for the owner on this rig.
    #[serde(default)]
    pub owner_mail: usize,
    /// Managed jobs (`rig run`) running and waiting here.
    #[serde(default)]
    pub running: Vec<crate::jobs::JobLine>,
    #[serde(default)]
    pub queued: Vec<crate::jobs::JobLine>,
    /// Sprint!346 (issue 100): when nothing managed runs and the rig is not
    /// quiet, the jobs above the backfill cap cannot start until the
    /// contenders leave — named here so a starvation is read off the status,
    /// never re-derived by hand. Absent on probes from older builds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub starvation: Option<String>,
    /// The standing per-tenant waited-vs-ran census (issue 088). Absent on a
    /// rig no tenant has ever touched, so its probe bytes are unchanged.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tenants: Vec<crate::tenant::TenantCensus>,
    /// Set by the prober, not the probee: the jump rig this probe rode in on,
    /// when the direct route was not the winner (`amo`, not a hostname).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<String>,
    /// The watchdog's heartbeat on the probed rig (issue 091), reported by
    /// every rig that ticks, not only the designated orchestrator: a second rig
    /// running the boss lane by mistake double-fires the fleet. `None` on an
    /// agent-mail too old to report it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boss: Option<crate::watch::BossBeat>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RepoHead {
    pub name: String,
    pub branch: String,
    pub head: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Gpu {
    pub name: String,
    pub util_pct: f64,
    pub mem_used_gb: f64,
    pub mem_total_gb: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Agent {
    /// The inbox it answers as, so `<name>@<rig>` always reaches it.
    pub name: String,
    /// Its thread title, once Claude Code has given it one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub status: String,
    pub cwd: String,
    #[serde(default)]
    pub idle_minutes: Option<f64>,
    /// Last paragraph of its last message (capped), read from its transcript.
    #[serde(default)]
    pub last_paragraph: Option<String>,
    /// Seconds since the newest commit in the agent's `cwd` (`None` when the
    /// cwd is not a git repo, the walk fails, or the cwd is empty).
    /// sprint!471: a nudge lane reads this BEFORE calling a lane idle — a
    /// commit seconds-to-minutes old is active work the status stamp lags.
    #[serde(default)]
    pub last_commit_age_secs: Option<i64>,
    /// A scheduled agent-mail wake is pending for it.
    #[serde(default)]
    pub wake_scheduled: bool,
    /// Zed's auto_prompt manages this thread's continuation (plan 050).
    #[serde(default)]
    pub auto_prompt: bool,
}

impl Agent {
    pub fn label(&self) -> String {
        match &self.title {
            Some(title) => format!("{} · {title}", self.name),
            None => self.name.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Contender {
    pub pid: u32,
    pub name: String,
    pub cpu_pct: f64,
    pub rss_gb: f64,
    /// Which riir-ai arm fired: `name`, `gpu-class`, `resource`, `editor-hot`, `sustained`.
    pub arm: String,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    /// The process name is VM-infrastructure per `contender_vm_names.txt`
    /// (issue 039): a `vm`-declaring job's poison probe classifies these
    /// instead of poisoning them, scoped by pid. False when the vocabulary
    /// has no vm class.
    #[serde(default)]
    pub vm_infra: bool,
    /// The parent pid, carried from the process table (i240 T2): the
    /// sshd-source attribution walks it. `None` = no parent column on this
    /// platform's process table.
    #[serde(default)]
    pub parent: Option<u32>,
    /// Remote-source attribution (i240 T2, the 11h runaway lesson): an
    /// unmanaged heavy process that arrived over ssh must NAME its source
    /// box, or the next attribution costs 11 hours again. `from <peer-ip>`
    /// when the ancestry reaches an `sshd` process and the session's TCP
    /// peer resolves; `None` otherwise. Computed during the probe for
    /// sshd-descended contenders only — the common case (no sshd children)
    /// pays a table walk and nothing else.
    #[serde(default)]
    pub source: Option<String>,
    /// Issue 110: the parent chain from the `sshd` session down to this
    /// process (`sshd(10) > zsh(11) > python3(12)`), captured with
    /// [`Self::source`] while the process is still alive — a poisoner that
    /// self-exits in two minutes leaves nothing to inspect afterwards.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ancestry: Option<String>,
    /// Process start time as a unix epoch (sprint!054): fetched lazily per
    /// contender ONLY when a probe needs the own-VM correlation, so the hot
    /// classification path pays nothing. None = unfetched or unavailable
    /// (Windows sysinfo arm), which the probe treats as uncorrelatable.
    #[serde(default)]
    pub lstart_epoch: Option<i64>,
}

/// One row of the process table, normalized like `contender_candidates`.
#[derive(Debug, Clone, PartialEq)]
pub struct ProcessRow {
    pub pid: u32,
    /// Lets a managed job tell its own descendants from intruders.
    pub parent: Option<u32>,
    /// Process-group id (sprint!087 F3). A managed job's child leads its own
    /// group, and a `rustc`/`clang` whose `cargo` parent exited re-parents to
    /// launchd/init but KEEPS the group — so the group, not the snapshot's
    /// parent chain, is what keeps a job's orphaned compile legs its own.
    /// None where the table has no group column (the Windows sysinfo arm).
    pub group: Option<u32>,
    /// Binary basename; for interpreter-hosted runs, the script basename.
    pub name: String,
    /// Per-core percent (100 = one full core), as `ps` reports it.
    pub cpu_pct: f64,
    pub rss_bytes: u64,
    pub cputime_min: f64,
    pub command: String,
}

/// riir-ai's thresholds, overridable by the same environment variables.
#[derive(Debug, Clone)]
pub struct Thresholds {
    pub cpu_pct: f64,
    pub rss_bytes: u64,
    pub editor_exempt_cpu_pct: f64,
    pub sustained_cpu_pct: f64,
    pub sustained_cputime_min: f64,
    pub gpu_class_cpu_pct: f64,
}

impl Thresholds {
    pub fn from_env() -> Self {
        let read = |name: &str, default: f64| {
            std::env::var(name)
                .ok()
                .and_then(|value| value.parse().ok())
                .unwrap_or(default)
        };
        Self {
            cpu_pct: read("RIIR_CONTAM_CPU_PCT", 80.0),
            rss_bytes: (read("RIIR_CONTAM_RSS_GB", 2.0) * GIB) as u64,
            editor_exempt_cpu_pct: read("RIIR_EDITOR_EXEMPT_CPU_PCT", 25.0),
            sustained_cpu_pct: read("RIIR_CONTAM_SUSTAINED_CPU_PCT", 100.0),
            sustained_cputime_min: read("RIIR_CONTAM_CPUTIME_MIN", 10.0),
            gpu_class_cpu_pct: read("RIIR_GPU_CLASS_CPU_PCT", 5.0),
        }
    }
}

const GIB: f64 = 1024.0 * 1024.0 * 1024.0;

/// The three riir-ai vocabularies, each compiled to one anchored alternation.
pub struct Vocabulary {
    names: Regex,
    gpu: Regex,
    exempt: Option<Regex>,
    /// The VM-infrastructure name class (`contender_vm_names.txt`): the
    /// virtualization processes a job that declared `--needs vm` may itself
    /// spawn. Absent file = no class = the pid-scoped poison exemption
    /// cannot classify, and a declaring job poisons VMs as before (fail-safe).
    vm: Option<Regex>,
}

impl Vocabulary {
    /// Same contract as riir-ai's loaders: an empty or missing name or GPU
    /// list is an error (a blind detector must not read as a quiet rig); an
    /// empty exemption list just means no exemptions.
    pub fn load(dir: &Path) -> Result<Self> {
        let names = load_alternation(&dir.join("contender_names.txt"))?
            .context("contender_names.txt is missing or empty")?;
        let gpu = load_alternation(&dir.join("contender_gpu_names.txt"))?
            .context("contender_gpu_names.txt is missing or empty")?;
        let exempt = load_alternation(&dir.join("contender_exempt_names.txt"))?;
        let vm = load_alternation(&dir.join("contender_vm_names.txt"))?;
        Ok(Self {
            names,
            gpu,
            exempt,
            vm,
        })
    }

    pub fn from_patterns(
        names: &str,
        gpu: &str,
        exempt: Option<&str>,
        vm: Option<&str>,
    ) -> Result<Self> {
        Ok(Self {
            names: anchored(names)?,
            gpu: anchored(gpu)?,
            exempt: exempt.map(anchored).transpose()?,
            vm: vm.map(anchored).transpose()?,
        })
    }

    /// True when `name` is VM-infrastructure per `contender_vm_names.txt`.
    pub fn is_vm_infrastructure(&self, name: &str) -> bool {
        self.vm.as_ref().is_some_and(|vm| vm.is_match(name))
    }

    /// The VM-infrastructure pids currently alive (`None` when the
    /// vocabulary has no vm class — callers must treat that as "cannot
    /// classify" and keep the pre-039 poisoning behavior).
    pub fn vm_infrastructure_pids(&self) -> Option<Vec<u32>> {
        let vm = self.vm.as_ref()?;
        let table = process_table();
        if table.blind.is_some() {
            return None;
        }
        Some(
            table
                .rows
                .iter()
                .filter(|row| vm.is_match(&row.name))
                .map(|row| row.pid)
                .collect(),
        )
    }
}

fn anchored(alternation: &str) -> Result<Regex> {
    Regex::new(&format!("^({alternation})$")).context("invalid contender pattern")
}

fn load_alternation(path: &Path) -> Result<Option<Regex>> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context(format!("reading {}", path.display())),
    };
    let fragments: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .collect();
    match fragments.is_empty() {
        true => Ok(None),
        false => anchored(&fragments.join("|")).map(Some),
    }
}

/// Port of `classify_contenders`: which arm (if any) makes `row` a contender.
/// Arms are checked in riir-ai's order and the first match wins.
pub fn classify(
    row: &ProcessRow,
    vocabulary: &Vocabulary,
    limits: &Thresholds,
) -> Option<&'static str> {
    if vocabulary.names.is_match(&row.name) {
        return Some("name");
    }
    if vocabulary.gpu.is_match(&row.name) && row.cpu_pct >= limits.gpu_class_cpu_pct {
        return Some("gpu-class");
    }
    if row.cpu_pct >= limits.cpu_pct && row.rss_bytes >= limits.rss_bytes {
        let exempt = vocabulary
            .exempt
            .as_ref()
            .is_some_and(|exempt| exempt.is_match(&row.name));
        return match (exempt, row.cpu_pct < limits.editor_exempt_cpu_pct) {
            (false, _) => Some("resource"),
            (true, true) => None,
            (true, false) => Some("editor-hot"),
        };
    }
    if row.cpu_pct >= limits.sustained_cpu_pct && row.cputime_min >= limits.sustained_cputime_min {
        return Some("sustained");
    }
    None
}

/// The identity riir-ai matches on: the first argv token after wrapper
/// commands and `VAR=` assignments, by basename; for an interpreter, the
/// script it runs.
pub fn process_identity(command: &str) -> Option<String> {
    let mut tokens = command.split_whitespace().skip_while(|token| {
        matches!(
            *token,
            "nohup" | "nice" | "taskset" | "env" | "time" | "timeout" | "sudo" | "stdbuf" | "exec"
        ) || is_assignment(token)
    });
    let binary = basename(tokens.next()?);
    let is_interpreter = matches!(binary, "python" | "python3" | "Python" | "uv" | "uvx")
        || binary
            .strip_prefix("python3.")
            .is_some_and(|minor| !minor.is_empty() && minor.bytes().all(|b| b.is_ascii_digit()));
    match (is_interpreter, tokens.next()) {
        (true, Some(script)) => Some(basename(script).to_string()),
        _ => Some(binary.to_string()),
    }
}

fn is_assignment(token: &str) -> bool {
    let Some((name, _)) = token.split_once('=') else {
        return false;
    };
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn basename(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

/// `ps` TIME (`[dd-][hh:]mm:ss[.xx]`) in whole minutes of CPU.
pub fn cputime_minutes(time: &str) -> f64 {
    let (days, clock) = match time.split_once('-') {
        Some((days, clock)) => (days.parse::<f64>().unwrap_or(0.0), clock),
        None => (0.0, time),
    };
    let parts: Vec<f64> = clock
        .split(':')
        .map(|part| part.parse::<f64>().unwrap_or(0.0))
        .collect();
    let minutes = match parts.as_slice() {
        [hours, minutes, _] => hours * 60.0 + minutes,
        [minutes, _] => *minutes,
        _ => 0.0,
    };
    days * 24.0 * 60.0 + minutes
}

/// Parses `ps -axo pid=,ppid=,pgid=,pcpu=,rss=,time=,args=` (RSS in KiB).
pub fn parse_ps(output: &str) -> Vec<ProcessRow> {
    output
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let pid = fields.next()?.parse().ok()?;
            let parent = fields.next()?.parse().ok();
            let group = fields.next()?.parse().ok();
            let cpu_pct = fields.next()?.parse().ok()?;
            let rss_kib: u64 = fields.next()?.parse().ok()?;
            let time = fields.next()?;
            let command = fields.collect::<Vec<_>>().join(" ");
            Some(ProcessRow {
                pid,
                parent,
                group,
                name: process_identity(&command)?,
                cpu_pct,
                rss_bytes: rss_kib * 1024,
                cputime_min: cputime_minutes(time),
                command,
            })
        })
        .collect()
}

// agent-mail is a runtime-free std binary; the smol-preferring lint targets async gpui code.
#[allow(clippy::disallowed_methods)]
fn run(program: &str, args: &[&str]) -> Option<String> {
    let output = crate::command(program).args(args).output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    match text.char_indices().nth(max_chars) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_string(),
    }
}

pub fn vocabulary_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("AGENT_MAIL_CONTENDER_DIR") {
        return Some(PathBuf::from(dir));
    }
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
    [
        PathBuf::from(&home).join("git/riir-ai/scripts"),
        PathBuf::from("E:/git/riir-ai/scripts"),
    ]
    .into_iter()
    .find(|dir| dir.join("contender_names.txt").exists())
}

/// Heavy work on this rig that is not one of `exclude_trees` (managed jobs:
/// each pid and all its descendants are excluded), plus everything else that
/// decides whether the rig is quiet.
pub struct Contention {
    pub contenders: Vec<Contender>,
    pub blind: Option<String>,
    pub power: Option<String>,
    pub cpu_speed_limit: Option<u32>,
    pub not_quiet_because: Vec<String>,
    pub mem_total_gb: Option<f64>,
    pub mem_free_gb: Option<f64>,
    pub disk_free_gb: Option<f64>,
}

impl Contention {
    pub fn quiet(&self) -> bool {
        self.not_quiet_because.is_empty()
    }
}

/// Distinctive substring markers for the broken-parentage affinity arm,
/// extracted from a job's own payload command (riir-ai 1263 watcher item,
/// 2026-11-26): path-like and separator-bearing tokens long enough that a
/// foreign process cannot carry them by coincidence
/// (`/e/tmp/t2_gpu_leg_run.ps1`, `bench_734-8926a1b`). Short words and bare
/// flags are dropped; a token already covered by a kept marker is dropped
/// (containment dedup); lowercase for Windows path-case tolerance; capped
/// at 16.
pub fn payload_markers(argv: &[String]) -> Vec<String> {
    let mut markers: Vec<String> = Vec::new();
    for arg in argv {
        for token in arg.split_whitespace() {
            let token = token.trim_matches('"').trim_matches('\'');
            let distinctive = token.len() >= 8
                && (token.contains('/')
                    || token.contains('\\')
                    || token.contains('.')
                    || token.contains('_')
                    || token.contains('='));
            let covered = markers
                .iter()
                .any(|marker| token.contains(marker.as_str()) || marker.contains(token));
            if distinctive && !covered {
                markers.push(token.to_ascii_lowercase());
                if markers.len() >= 16 {
                    return markers;
                }
            }
        }
    }
    markers
}

/// Joins a job's declared payload tokens (`rig run --payload TOKEN`,
/// i240 T2) into the affinity marker set: a battery fan-out whose children
/// carry a token the job argv does not spell (the POISONED ×447
/// own-battery class — a `cargo test` child re-parented and group-less) is
/// declared by the submitter instead of guessed. Declared tokens are
/// normalized like payload_markers (lowercase, trimmed), then
/// containment-deduped against the derived markers; the 16-token cap holds.
pub fn with_declared_markers(mut markers: Vec<String>, declared: &[String]) -> Vec<String> {
    for token in declared {
        let token = token.trim().to_ascii_lowercase();
        if token.is_empty() {
            continue;
        }
        let covered = markers
            .iter()
            .any(|marker| token.contains(marker.as_str()) || marker.contains(&token));
        if !covered {
            markers.push(token);
            if markers.len() >= 16 {
                break;
            }
        }
    }
    markers
}

/// The processes a managed job owns (sprint!087 F3): every process whose
/// process group is one of `roots` (each managed pid leads its own group —
/// `process_group(0)` at spawn — and a pid is never reused while a group of
/// that id lives, so the match cannot hit an unrelated process), plus the
/// snapshot descendants of the roots and of those group members. The group
/// arm is what keeps an orphaned `rustc`/`clang` — re-parented to launchd
/// when its `cargo` exited between probe ticks — excluded; the descendant
/// arm still covers children that left the group (a nested `setsid`).
///
/// `markers` (riir-ai 1263, the rig watcher item, 2026-11-26) arms the
/// broken-parentage affinity arm: on Windows a child of an exited MSYS fork
/// stub keeps its `parent` pointing at a pid that is absent from every later
/// snapshot — Windows never re-parents orphans — so the job's own
/// cargo/rustc compile legs read as intruders (the documented POISONED ×N
/// own-children false-positive class; three adjudications on 2026-11-26
/// alone). A broken-parentage row (parent pid absent from `rows`, the row
/// not itself a seed) whose command carries one of the job's own payload
/// markers is seeded into the tree, so its live children rejoin through the
/// normal descendant walk. The marker set derives from the job's own
/// command, which no foreign process carries by coincidence; a
/// broken-parentage row WITHOUT a marker hit still poisons (fail-safe),
/// arm still poisons (fail-safe), and rows with a live parent are untouched by the arm. On Unix this is a
/// secondary defense beside the group arm and fires only on the transient
/// not-yet-reparented class.
///
/// i240 T2 adds the reaper-parented arm beside it: a battery child that
/// created its own process group AND re-parented to the reaper (launchd/
/// init/systemd) escapes both the group arm and the broken-parentage arm —
/// its parent IS live — so a reaper-parented row whose command carries one
/// of the job's own markers seeds too, and its live children rejoin through
/// the normal descendant walk. No marker hit still poisons (fail-safe); a
/// foreign orphan carrying the same declared token would also seed, which
/// is the accepted trade (it must carry a token the submitter named).
pub fn job_tree(
    rows: &[ProcessRow],
    roots: &[u32],
    markers: &[String],
) -> std::collections::HashSet<u32> {
    let mut seeds: Vec<u32> = roots.to_vec();
    seeds.extend(
        rows.iter()
            .filter(|row| row.group.is_some_and(|group| roots.contains(&group)))
            .map(|row| row.pid),
    );
    if !markers.is_empty() {
        let live: std::collections::HashSet<u32> = rows.iter().map(|row| row.pid).collect();
        let reaper: std::collections::HashSet<u32> = rows
            .iter()
            .filter(|row| row.pid == 1 || reaper_name(&row.name))
            .map(|row| row.pid)
            .collect();
        for row in rows {
            if seeds.contains(&row.pid) {
                continue;
            }
            // Ownable parentage: the parent is dead (absent from the
            // snapshot — the broken-parentage class) or is the reaper the
            // system re-parented this row to (the Unix battery-orphan
            // class). A live, non-reaper parent leaves the row alone.
            let Some(parent) = row.parent else {
                continue;
            };
            if live.contains(&parent) && !reaper.contains(&parent) {
                continue;
            }
            if row.command.is_empty() {
                continue;
            }
            let lowered = row.command.to_ascii_lowercase();
            if markers.iter().any(|marker| lowered.contains(marker)) {
                seeds.push(row.pid);
            }
        }
    }
    descendants(rows, &seeds)
}

/// i240 T2 (the 11h runaway lesson): an unmanaged heavy process that
/// arrived over ssh must NAME its source box. Walks each contender's
/// ancestry in the snapshot for an `sshd`-named process; on a hit, resolves
/// the session's TCP peer with one bounded `lsof` call. A table walk
/// otherwise — a rig with no sshd children pays nothing.
fn attribute_sshd_sources(contenders: &mut [Contender], rows: &[ProcessRow]) {
    let by_pid: std::collections::HashMap<u32, &ProcessRow> =
        rows.iter().map(|row| (row.pid, row)).collect();
    for contender in contenders.iter_mut() {
        let Some(sshd_pid) = sshd_ancestor(&by_pid, contender.pid) else {
            continue;
        };
        if let Some(peer) = sshd_peer_address(sshd_pid) {
            contender.source = Some(format!("from {peer}"));
        }
        contender.ancestry = Some(ancestry_chain(&by_pid, contender.pid, sshd_pid));
    }
}

/// `sshd(10) > zsh(11) > python3(12)`: the chain from `top` down to `pid`,
/// bounded like [`sshd_ancestor`].
fn ancestry_chain(
    by_pid: &std::collections::HashMap<u32, &ProcessRow>,
    pid: u32,
    top: u32,
) -> String {
    let mut chain = Vec::new();
    let mut visited = std::collections::HashSet::new();
    let mut current = Some(pid);
    while let Some(at) = current {
        if !visited.insert(at) {
            break;
        }
        let Some(row) = by_pid.get(&at) else {
            break;
        };
        chain.push(format!("{}({})", row.name, row.pid));
        if at == top {
            break;
        }
        current = row.parent;
    }
    chain.reverse();
    chain.join(" > ")
}

/// Walks `pid`'s ancestry to the nearest `sshd`-named process (the
/// per-connection session, which owns the peer socket); returns its pid. Bounded by
/// the snapshot and a visited set — a corrupt parent loop cannot spin.
fn sshd_ancestor(by_pid: &std::collections::HashMap<u32, &ProcessRow>, pid: u32) -> Option<u32> {
    let mut visited = std::collections::HashSet::new();
    let mut current = by_pid.get(&pid).and_then(|row| row.parent);
    while let Some(parent) = current {
        if !visited.insert(parent) {
            return None;
        }
        let row = by_pid.get(&parent)?;
        if row.name.starts_with("sshd") {
            return Some(row.pid);
        }
        current = row.parent;
    }
    None
}

/// The sshd session's TCP peer (the calling box). Bounded at 2 s: a hung
/// `lsof` must not stall the probe loop that runs every
/// POISON_PROBE_EVERY of an exclusive job; the timed-out read is abandoned
/// (the thread ends when the child does) and the source stays unnamed.
#[allow(clippy::disallowed_methods)]
fn sshd_peer_address(sshd_pid: u32) -> Option<String> {
    const SSHD_PEER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);
    // Killed at the deadline, never abandoned (issue 111).
    let stdout = crate::bounded::output(
        crate::command("lsof").args(["-a", "-p", &sshd_pid.to_string(), "-i", "-n", "-P"]),
        SSHD_PEER_TIMEOUT,
    )
    .ok()?
    .stdout;
    parse_lsof_peer(&String::from_utf8_lossy(&stdout))
}

/// One ESTABLISHED TCP line's foreign address from `lsof -i` output. The
/// sshd side's foreign end is the calling box; loopback, wildcard and
/// bracketed IPv6 forms never name a source and are skipped.
fn parse_lsof_peer(output: &str) -> Option<String> {
    for line in output.lines() {
        if !line.contains("ESTABLISHED") || !line.contains("TCP") {
            continue;
        }
        let Some((_local, foreign)) = line.split_once("->") else {
            continue;
        };
        let peer = foreign.split_whitespace().next()?;
        let Some((host, _port)) = peer.rsplit_once(':') else {
            continue;
        };
        if host.is_empty() || host == "*" || host.starts_with('[') || host == "127.0.0.1" {
            continue;
        }
        return Some(host.to_string());
    }
    None
}

/// The reaper process a system re-parents orphans to. Exact basenames:
/// `sshd` never matches, a `systemd --user` instance does not re-parent
/// system orphans, and a foreign daemon named like these is one row among
/// thousands — the arm needs a marker hit on top.
fn reaper_name(name: &str) -> bool {
    matches!(name, "launchd" | "init" | "systemd")
}

/// `git` processes outside the job trees at or above this count are a pile,
/// not work: a healthy rig runs a handful at most (issue 111 — ~100 orphaned
/// fetches sat on the 4090 for a week, found only by a failed `git gc`).
const GIT_PILE_AT: usize = 24;

/// The not-quiet reason for a pile of `git` processes outside the job trees.
/// Idle orphans burn no CPU, so the contender arms never see them; their
/// count is the signal.
///
/// `git fsmonitor--daemon` is not counted: it is a watcher that idles for as
/// long as the session that opened it, so open Claude sessions alone reached
/// the bar and held amo's whole queue (2026-12-28, 26 of 26). One that burns
/// CPU is still a contender through the CPU arms.
fn git_pile(rows: &[ProcessRow], excluded: &std::collections::HashSet<u32>) -> Option<String> {
    let count = rows
        .iter()
        .filter(|row| !excluded.contains(&row.pid))
        .filter(|row| matches!(row.name.to_ascii_lowercase().as_str(), "git" | "git.exe"))
        .filter(|row| {
            !row.command
                .split_whitespace()
                .any(|word| word == "fsmonitor--daemon")
        })
        .count();
    (count >= GIT_PILE_AT).then(|| format!("{count} git processes (likely orphaned)"))
}

/// `root` and every process descending from it.
pub fn descendants(rows: &[ProcessRow], roots: &[u32]) -> std::collections::HashSet<u32> {
    let mut tree: std::collections::HashSet<u32> = roots.iter().copied().collect();
    loop {
        let before = tree.len();
        for row in rows {
            if row.parent.is_some_and(|parent| tree.contains(&parent)) {
                tree.insert(row.pid);
            }
        }
        if tree.len() == before {
            return tree;
        }
    }
}

/// Issue 139 T8: the summed CPU% (100 = one core) of the process trees
/// rooted at `roots` right now, `None` when the process table is blind.
/// Sampled repeatedly, it catches short-lived children (a cargo wave) that
/// an accumulated-CPU read of the survivors would miss.
pub fn tree_cpu_pct(roots: &[u32], payload_markers: &[String]) -> Option<f64> {
    let table = process_table();
    if table.blind.is_some() {
        return None;
    }
    let tree = job_tree(&table.rows, roots, payload_markers);
    Some(
        table
            .rows
            .iter()
            .filter(|row| tree.contains(&row.pid))
            .map(|row| row.cpu_pct)
            .sum(),
    )
}

/// Resident memory of the process tree rooted at `root`, `None` when the
/// process table is blind.
pub fn tree_rss_gb(root: u32) -> Option<f64> {
    let table = process_table();
    if table.blind.is_some() {
        return None;
    }
    let tree = job_tree(&table.rows, &[root], &[]);
    Some(
        table
            .rows
            .iter()
            .filter(|row| tree.contains(&row.pid))
            .map(|row| row.rss_bytes as f64 / GIB)
            .sum(),
    )
}

pub fn contention(exclude_trees: &[u32], payload_markers: &[String]) -> Contention {
    let processes = process_table();
    let mut roots = exclude_trees.to_vec();
    roots.push(std::process::id());
    let excluded = job_tree(&processes.rows, &roots, payload_markers);
    let (contenders, blind) = match vocabulary_dir().map(|dir| Vocabulary::load(&dir)) {
        Some(Ok(vocabulary)) => {
            let limits = Thresholds::from_env();
            let mut contenders: Vec<Contender> = processes
                .rows
                .iter()
                .filter(|row| !excluded.contains(&row.pid))
                .filter_map(|row| {
                    let arm = classify(row, &vocabulary, &limits)?;
                    Some(Contender {
                        pid: row.pid,
                        name: row.name.clone(),
                        cpu_pct: row.cpu_pct,
                        rss_gb: row.rss_bytes as f64 / GIB,
                        arm: arm.to_string(),
                        command: (!row.command.is_empty())
                            .then(|| truncate_chars(&row.command, MAX_COMMAND_CHARS)),
                        cwd: None,
                        vm_infra: vocabulary.is_vm_infrastructure(&row.name),
                        parent: row.parent,
                        source: None,
                        ancestry: None,
                        lstart_epoch: None,
                    })
                })
                .collect();
            contenders.sort_by(|a, b| b.cpu_pct.total_cmp(&a.cpu_pct));
            attribute_sshd_sources(&mut contenders, &processes.rows);
            for contender in contenders.iter_mut().take(MAX_CWD_LOOKUPS) {
                contender.cwd = process_cwd(contender.pid);
            }
            (contenders, processes.blind.clone())
        }
        Some(Err(error)) => (Vec::new(), Some(format!("{error:#}"))),
        None => (
            Vec::new(),
            Some("riir-ai contender vocabulary not found (set AGENT_MAIL_CONTENDER_DIR)".into()),
        ),
    };
    let (power, cpu_speed_limit) = power_and_thermal();
    let mut not_quiet_because = Vec::new();
    if let Some(reason) = &blind {
        not_quiet_because.push(format!("blind: {reason}"));
    }
    if !contenders.is_empty() {
        not_quiet_because.push(format!("{} contender(s)", contenders.len()));
    }
    not_quiet_because.extend(git_pile(&processes.rows, &excluded));
    if power
        .as_deref()
        .is_some_and(|power| power.starts_with("battery"))
    {
        not_quiet_because.push("on battery".into());
    }
    if let Some(limit) = cpu_speed_limit.filter(|limit| *limit < 100) {
        not_quiet_because.push(format!("throttled to {limit}%"));
    }
    Contention {
        contenders,
        blind,
        power,
        cpu_speed_limit,
        not_quiet_because,
        mem_total_gb: processes.mem_total_gb,
        mem_free_gb: processes.mem_free_gb,
        disk_free_gb: processes.disk_free_gb,
    }
}

/// A probe younger than this is reused: any number of viewers (terminal UIs,
/// Zed panels, the watchdog) on any rig cost at most one real probe per rig
/// per window. The retired war room died of per-view read amplification.
const PROBE_CACHE_FOR: Duration = Duration::from_secs(10);

pub fn cached_probe(mailroom: &Mailroom) -> RigProbe {
    let path = mailroom.home().join("probe-cache.json");
    let fresh = fs::metadata(&path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|age| age < PROBE_CACHE_FOR);
    if fresh
        && let Some(probe) = fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<RigProbe>(&bytes).ok())
    {
        return probe;
    }
    let probe = probe(mailroom);
    if let Ok(bytes) = serde_json::to_vec(&probe) {
        let staged = path.with_extension("tmp");
        if fs::write(&staged, bytes).is_ok() {
            fs::rename(&staged, &path).ok();
        }
    }
    probe
}

/// Probes this rig. Managed jobs are reported as jobs, not as contenders.
/// `via` stays `None`: this rig is reached locally, not over a route.
/// The sweep a probe runs, decided by posture (pure so tests can pin
/// both outcomes without spawning anything).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeSweep {
    /// Standalone agent-mail: reap AND start what fits.
    Schedule,
    /// Embedded host (rig_panel inside Zed): reap only, never start.
    ReapOnly,
}

pub fn probe_sweep(standalone: bool) -> ProbeSweep {
    if standalone {
        ProbeSweep::Schedule
    } else {
        ProbeSweep::ReapOnly
    }
}

pub fn probe(mailroom: &Mailroom) -> RigProbe {
    let rig = mailroom
        .rigs()
        .map(|rigs| rigs.self_rig)
        .unwrap_or_else(|_| "unknown".into());
    // Reap-on-touch: every probe (each `rig status`, each watchdog tick)
    // finishes dead jobs. STARTING is marker-gated (issue 040): the
    // standalone binary starts what fits; an embedded host (the rig panel
    // inside Zed) reaps only — its `current_exe()` is the host binary and
    // a started job would fork a ghost of it.
    let sweep = probe_sweep(crate::jobs::is_standalone());
    match sweep {
        ProbeSweep::Schedule => mailroom.schedule_jobs().ok(),
        ProbeSweep::ReapOnly => mailroom.reap_jobs_only().ok(),
    };
    let jobs = mailroom.job_summary();
    let markers =
        with_declared_markers(payload_markers(&jobs.payload_argv), &jobs.payload_declared);
    let contention = contention(&jobs.managed_pids, &markers);
    let starvation =
        crate::jobs::starvation_reason(&jobs.queued, jobs.running.len(), contention.quiet())
            .or_else(|| {
                crate::jobs::drain_reason(&jobs.queued, jobs.running.len(), contention.quiet())
            });
    let not_quiet_because = quiet_reasons(contention.not_quiet_because, jobs.running.len());
    let agents = claude_agents(mailroom);
    RigProbe {
        rig,
        os: std::env::consts::OS.into(),
        at: chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false),
        cores: std::thread::available_parallelism().map_or(0, |cores| cores.get()),
        load1: load_average(),
        mem_total_gb: contention.mem_total_gb.or_else(memory_total_gb),
        mem_free_gb: contention.mem_free_gb.or_else(memory_free_gb),
        disk_free_gb: contention.disk_free_gb.or_else(disk_free_gb),
        power: contention.power,
        cpu_speed_limit: contention.cpu_speed_limit,
        gpus: gpus(),
        unclaimable_mail: unclaimable_mail(mailroom, &agents),
        live_agent: Some(has_live_agent(mailroom, &agents)),
        agents,
        repos: repo_heads(),
        owner_mail: mailroom.peek(&[OWNER_INBOX.to_string()]).len(),
        watch_last_tick: mailroom
            .rigs()
            .ok()
            .filter(|rigs| rigs.orchestrator.as_deref() == Some(rigs.self_rig.as_str()))
            .and_then(|_| mailroom.watch_last_tick())
            .map(|at| at.to_rfc3339()),
        quiet: not_quiet_because.is_empty(),
        not_quiet_because,
        contenders: contention.contenders,
        blind: contention.blind,
        outbox: mailroom
            .outbox_status()
            .into_iter()
            .map(|(rig, count, _)| (rig, count))
            .collect(),
        running: jobs.running,
        queued: jobs.queued,
        starvation,
        tenants: jobs.tenants,
        via: None,
        boss: Some({
            let beat = crate::watch::BossBeat::from_status(&mailroom.boss_status());
            // Not only a stale beat: right after a reboot the last tick still
            // looks recent, and waiting for it to age leaves the rig dark.
            if beat.enabled && beat.heartbeat != crate::watch::Heartbeat::NeverRan {
                crate::watch::revive_headless_watchdog();
            }
            beat
        }),
    }
}

#[derive(Default)]
struct ProcessTable {
    rows: Vec<ProcessRow>,
    blind: Option<String>,
    mem_total_gb: Option<f64>,
    mem_free_gb: Option<f64>,
    disk_free_gb: Option<f64>,
}

/// Every live process's normalized command line, for callers that must
/// verify a claim's holder without the contender vocabulary. `None` when
/// the process table is unavailable — callers must treat blind as
/// "possibly held", never as "absent".
pub fn process_command_lines() -> Option<Vec<String>> {
    let table = process_table();
    if table.blind.is_some() {
        return None;
    }
    Some(table.rows.into_iter().map(|row| row.command).collect())
}

/// The launch context of THIS process, named by its parent chain's top
/// ancestor (issue 158 T1): `launchd` on a good GUI-domain birth,
/// `launchd (sshd-rooted)` when an sshd login sits in the chain — the class
/// that loses local-network access once the login ends. `None` when the
/// table cannot answer (ps failed / the chain is broken).
pub fn launch_context() -> Option<String> {
    let output = run("ps", &["-axo", "pid=,ppid=,pgid=,pcpu=,rss=,time=,args="])?;
    crate::executor_driver::launcher_chain(&parse_ps(&output), std::process::id())
}

#[cfg(unix)]
fn process_table() -> ProcessTable {
    match run("ps", &["-axo", "pid=,ppid=,pgid=,pcpu=,rss=,time=,args="]) {
        Some(output) => ProcessTable {
            rows: parse_ps(&output),
            ..ProcessTable::default()
        },
        None => ProcessTable {
            blind: Some("ps failed".into()),
            ..ProcessTable::default()
        },
    }
}

/// `ps -W` (riir-ai's Windows source) has no CPU column, so its resource and
/// sustained arms are blind there; two native samples give per-core CPU% and
/// close that gap (PowerShell `Get-Process` + WMI took ~3 s per probe).
#[cfg(windows)]
fn process_table() -> ProcessTable {
    use sysinfo::{Disks, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
    let kind = ProcessRefreshKind::nothing()
        .with_cpu()
        .with_memory()
        .with_cmd(UpdateKind::OnlyIfNotSet)
        .with_exe(UpdateKind::OnlyIfNotSet);
    let mut system = System::new();
    system.refresh_processes_specifics(ProcessesToUpdate::All, true, kind);
    std::thread::sleep(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL.max(Duration::from_millis(300)));
    system.refresh_processes_specifics(ProcessesToUpdate::All, true, kind);
    system.refresh_memory();
    let rows = system
        .processes()
        .values()
        .map(|process| {
            let command = process
                .cmd()
                .iter()
                .map(|part| part.to_string_lossy())
                .collect::<Vec<_>>()
                .join(" ");
            let name = process_identity(&command)
                .unwrap_or_else(|| process.name().to_string_lossy().into_owned());
            ProcessRow {
                pid: process.pid().as_u32(),
                parent: process.parent().map(|parent| parent.as_u32()),
                group: None,
                name: name
                    .strip_suffix(".exe")
                    .map(str::to_string)
                    .unwrap_or(name),
                cpu_pct: f64::from(process.cpu_usage()),
                rss_bytes: process.memory(),
                cputime_min: process.accumulated_cpu_time() as f64 / 60_000.0,
                command,
            }
        })
        .collect();
    let home = std::env::var_os("USERPROFILE").map(PathBuf::from);
    let disk_free_gb = Disks::new_with_refreshed_list()
        .list()
        .iter()
        .filter(|disk| {
            home.as_ref()
                .is_some_and(|home| home.starts_with(disk.mount_point()))
        })
        .max_by_key(|disk| disk.mount_point().as_os_str().len())
        .map(|disk| disk.available_space() as f64 / GIB);
    ProcessTable {
        rows,
        blind: None,
        mem_total_gb: Some(system.total_memory() as f64 / GIB),
        mem_free_gb: Some(system.available_memory() as f64 / GIB),
        disk_free_gb,
    }
}

#[cfg(target_os = "macos")]
fn process_cwd(pid: u32) -> Option<String> {
    let output = run("lsof", &["-a", "-d", "cwd", "-p", &pid.to_string(), "-Fn"])?;
    output
        .lines()
        .find_map(|line| line.strip_prefix('n'))
        .map(str::to_string)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn process_cwd(pid: u32) -> Option<String> {
    fs::read_link(format!("/proc/{pid}/cwd"))
        .ok()
        .map(|path| path.display().to_string())
}

#[cfg(windows)]
fn process_cwd(_pid: u32) -> Option<String> {
    None
}

pub(crate) fn load_average() -> Option<f64> {
    if cfg!(target_os = "macos") {
        let text = run("sysctl", &["-n", "vm.loadavg"])?;
        return text
            .trim_matches(|c: char| c == '{' || c.is_whitespace())
            .split_whitespace()
            .next()?
            .parse()
            .ok();
    }
    fs::read_to_string("/proc/loadavg")
        .ok()?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

pub(crate) fn memory_total_gb() -> Option<f64> {
    if cfg!(target_os = "macos") {
        let bytes: f64 = run("sysctl", &["-n", "hw.memsize"])?.trim().parse().ok()?;
        return Some(bytes / GIB);
    }
    meminfo_kib("MemTotal:").map(|kib| kib * 1024.0 / GIB)
}

pub(crate) fn memory_free_gb() -> Option<f64> {
    if cfg!(target_os = "macos") {
        let text = run("vm_stat", &[])?;
        let page_size: f64 = text
            .split("page size of ")
            .nth(1)?
            .split_whitespace()
            .next()?
            .parse()
            .ok()?;
        let pages = |label: &str| -> f64 {
            text.lines()
                .find(|line| line.starts_with(label))
                .and_then(|line| line.rsplit(':').next())
                .and_then(|value| value.trim().trim_end_matches('.').parse().ok())
                .unwrap_or(0.0)
        };
        let free = pages("Pages free") + pages("Pages inactive") + pages("Pages speculative");
        return Some(free * page_size / GIB);
    }
    meminfo_kib("MemAvailable:").map(|kib| kib * 1024.0 / GIB)
}

fn meminfo_kib(label: &str) -> Option<f64> {
    fs::read_to_string("/proc/meminfo")
        .ok()?
        .lines()
        .find(|line| line.starts_with(label))?
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

/// Process start time as a unix epoch, per pid (`ps -o lstart=` parses on
/// macOS/Linux; the Windows arm has no equivalent so it answers None).
/// sprint!054: the own-VM discriminator correlates this with the job's
/// start - a VM born within the job's own window is the job's own.
pub fn process_lstart(pid: u32) -> Option<i64> {
    #[cfg(windows)]
    {
        let _ = pid;
        None
    }
    #[cfg(not(windows))]
    {
        let output = run("ps", &["-p", &pid.to_string(), "-o", "lstart="])?;
        parse_lstart(output.trim())
    }
}

/// `ps -o lstart=` prints e.g. `Wed Nov 19 08:02:11 2026` (LOCAL wall
/// clock); parse to a unix epoch. Windows-only lib builds never call this
/// (the Windows arm of `process_lstart` answers None without parsing), so
/// it is cfg-gated to keep the Windows clippy lane green (found by issue
/// 084 T1's posture).
#[cfg(not(windows))]
fn parse_lstart(text: &str) -> Option<i64> {
    use chrono::{Local, NaiveDate, TimeZone};
    let parts: Vec<&str> = text.split_whitespace().collect();
    if parts.len() != 5 {
        return None;
    }
    let month = match parts[0] {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let day: u32 = parts[1].parse().ok()?;
    let clock: Vec<&str> = parts[2].split(':').collect();
    if clock.len() != 3 {
        return None;
    }
    let (h, m, s): (u32, u32, u32) = (
        clock[0].parse().ok()?,
        clock[1].parse().ok()?,
        clock[2].parse().ok()?,
    );
    let year: i32 = parts[3].parse().ok()?;
    let date = NaiveDate::from_ymd_opt(year, month, day)?;
    let naive_dt = date.and_hms_opt(h, m, s)?;
    let local = Local.from_local_datetime(&naive_dt).single()?;
    Some(local.timestamp())
}

fn disk_free_gb() -> Option<f64> {
    let home = std::env::var("HOME").ok()?;
    let output = run("df", &["-k", &home])?;
    let available_kib: f64 = output
        .lines()
        .nth(1)?
        .split_whitespace()
        .nth(3)?
        .parse()
        .ok()?;
    Some(available_kib * 1024.0 / GIB)
}

fn power_and_thermal() -> (Option<String>, Option<u32>) {
    if !cfg!(target_os = "macos") {
        return (None, None);
    }
    let power = run("pmset", &["-g", "batt"]).and_then(|text| {
        let source = match text.contains("'Battery Power'") {
            true => "battery",
            false if text.contains("'AC Power'") => "ac",
            false => return None,
        };
        let percent = text
            .split('\t')
            .nth(1)
            .and_then(|rest| rest.split('%').next())
            .map(|value| value.trim().to_string());
        Some(match (source, percent) {
            ("battery", Some(percent)) => format!("battery {percent}%"),
            (source, _) => source.to_string(),
        })
    });
    let speed_limit = run("pmset", &["-g", "therm"]).and_then(|text| {
        text.lines()
            .find(|line| line.contains("CPU_Speed_Limit"))
            .and_then(|line| line.split('=').nth(1))
            .and_then(|value| value.trim().parse().ok())
    });
    (power, speed_limit)
}

pub(crate) fn gpus() -> Vec<Gpu> {
    let Some(output) = run(
        "nvidia-smi",
        &[
            "--query-gpu=name,utilization.gpu,memory.used,memory.total",
            "--format=csv,noheader,nounits",
        ],
    ) else {
        return Vec::new();
    };
    output
        .lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split(',').map(str::trim).collect();
            let [name, util, used, total] = fields.as_slice() else {
                return None;
            };
            Some(Gpu {
                name: name.to_string(),
                util_pct: util.parse().ok()?,
                mem_used_gb: used.parse::<f64>().ok()? / 1024.0,
                mem_total_gb: total.parse::<f64>().ok()? / 1024.0,
            })
        })
        .collect()
}

/// GPU free capacity the rig can honestly report (issue 079). NVIDIA rigs
/// read nvidia-smi; Apple-silicon rigs have UNIFIED memory, so the free-RAM
/// number IS the free-GPU number — `gpus()` is empty on macOS and a
/// `--gpu-mem` ask used to sit queued forever against `gpu_free_gb: None`.
/// A rig that can report neither returns None, and a GPU ask against it is
/// refused at enqueue (`gpu_capable`) instead of waiting silently.
pub(crate) fn gpu_free_gb() -> Option<f64> {
    gpu_free_from(&gpus(), cfg!(target_os = "macos"), memory_free_gb())
}

/// Pure core of [`gpu_free_gb`] for tests: discrete max first, the macOS
/// unified-memory fallback second, None last.
pub(crate) fn gpu_free_from(gpus: &[Gpu], macos: bool, mem_free: Option<f64>) -> Option<f64> {
    let discrete = gpus
        .iter()
        .map(|gpu| gpu.mem_total_gb - gpu.mem_used_gb)
        .reduce(f64::max);
    discrete.or_else(|| macos.then_some(()).and(mem_free))
}

/// Whether this rig can EVER serve a `--gpu-mem` ask: Apple silicon
/// (unified memory) or an nvidia-smi on PATH. A rig that fails both refuses
/// GPU-ask submissions loudly at enqueue time (issue 079) — a probe that
/// merely hiccups still counts as capable, so a transient nvidia-smi
/// failure never rejects a real submission.
pub fn gpu_capable() -> bool {
    if cfg!(target_os = "macos") {
        return true;
    }
    command_on_path("nvidia-smi")
}

fn command_on_path(program: &str) -> bool {
    let path = std::env::var_os("PATH").unwrap_or_default();
    executable_in(&path, program, std::env::consts::EXE_SUFFIX)
}

/// Whether spawning the bare name `program` would find a file, matching what
/// `Command::new` does: it appends the platform's `exe_suffix` when absent, so
/// on Windows `nvidia-smi` means `nvidia-smi.exe`.
pub(crate) fn executable_in(
    search_path: &std::ffi::OsStr,
    program: &str,
    exe_suffix: &str,
) -> bool {
    let file_name = match program.ends_with(exe_suffix) {
        true => program.to_string(),
        false => format!("{program}{exe_suffix}"),
    };
    std::env::split_paths(search_path).any(|dir| dir.join(&file_name).is_file())
}

#[derive(Deserialize)]
struct SessionFile {
    pid: u32,
    #[serde(rename = "sessionId")]
    session_id: Option<String>,
    name: Option<String>,
    status: Option<String>,
    cwd: Option<String>,
    #[serde(rename = "statusUpdatedAt")]
    status_updated_at: Option<i64>,
}

/// `agents` lists Claude sessions only, so the live registry decides for the
/// other providers.
pub(crate) fn has_live_agent(mailroom: &Mailroom, agents: &[Agent]) -> bool {
    !agents.is_empty() || !mailroom.live_agents().is_empty()
}

pub(crate) fn unclaimable_mail(mailroom: &Mailroom, agents: &[Agent]) -> usize {
    match has_live_agent(mailroom, agents) {
        true => 0,
        false => mailroom.peek(&[crate::ANY_NAME.to_string()]).len(),
    }
}

fn claude_agents(mailroom: &Mailroom) -> Vec<Agent> {
    let Some(home) = std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE"))
                .map(|home| PathBuf::from(home).join(".claude"))
        })
    else {
        return Vec::new();
    };
    let Ok(entries) = fs::read_dir(home.join("sessions")) else {
        return Vec::new();
    };
    let mut agents: Vec<Agent> = entries
        .flatten()
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
        .filter_map(|entry| {
            let path = entry.path();
            let session = serde_json::from_slice::<SessionFile>(&fs::read(&path).ok()?).ok()?;
            Some((path, session))
        })
        .filter(|(_, session)| process_alive(session.pid))
        .map(|(path, session)| {
            let title = session.name;
            let name = match mailroom.read_claude_session(&path) {
                Ok(session) => session.name,
                Err(_) => title
                    .clone()
                    .unwrap_or_else(|| format!("pid {}", session.pid)),
            };
            let title = title.filter(|title| crate::validate_name(title).is_err());
            let cwd = session.cwd.unwrap_or_default();
            let last_paragraph = session.session_id.as_deref().and_then(|id| {
                crate::watch::last_paragraph(&crate::watch::transcript_path(&home, &cwd, id))
            });
            Agent {
                auto_prompt: session
                    .session_id
                    .as_deref()
                    .is_some_and(|id| mailroom.auto_prompt_owns(id)),
                wake_scheduled: !mailroom.scheduled(std::slice::from_ref(&name)).is_empty(),
                idle_minutes: session.status_updated_at.map(|at| {
                    (chrono::Utc::now().timestamp_millis() - at).max(0) as f64 / 60_000.0
                }),
                last_commit_age_secs: newest_commit_age_secs(&cwd),
                status: session.status.unwrap_or_else(|| "?".into()),
                last_paragraph,
                name,
                title,
                cwd,
            }
        })
        .collect();
    agents.sort_by(|a, b| a.name.cmp(&b.name));
    agents
}

/// Seconds since the newest commit in `cwd` (sprint!471): the nudge-time
/// freshness half — `None` when the cwd is empty, is not a git repo, or the
/// read fails. Reads HEAD's commit time straight from `.git` (no `git`
/// process): the same posture as `read_head` beside it. A commit
/// seconds-to-minutes old is active work the status stamp lags.
fn newest_commit_age_secs(cwd: &str) -> Option<i64> {
    if cwd.is_empty() {
        return None;
    }
    let git = Path::new(cwd).join(".git");
    let head = if git.is_dir() {
        git.join("HEAD")
    } else {
        // A worktree's `.git` is a file: `gitdir: <path>` points at the real
        // store — still this lane's own commit surface.
        let dot = fs::read_to_string(&git).ok()?;
        let target = dot.trim().strip_prefix("gitdir: ")?.trim();
        let path = PathBuf::from(target);
        let resolved = if path.is_absolute() {
            path.join("HEAD")
        } else {
            Path::new(cwd).join(path).join("HEAD")
        };
        resolved
    };
    let reference = fs::read_to_string(&head).ok()?;
    let reference = reference.trim();
    let commit = match reference.strip_prefix("ref: ") {
        Some(branch) => {
            let branch_file = head.parent()?.join(branch);
            fs::read_to_string(branch_file).ok()?.trim().to_string()
        }
        None => reference.to_string(),
    };
    let age = commit_age_from_store(&head, &commit)?;
    Some(age)
}

/// The git-age read's deadline: one bounded child per agent, and the probe
/// loop must never stall on a hung git (the issue-111 posture).
const GIT_AGE_DEADLINE: Duration = Duration::from_secs(5);

/// Reads the named commit's timestamp from the store `head` lives in
/// (`objects/??/rest` loose object or the packed sha via `git`), `None` when
/// either read fails. Loose objects are zlib — read via `git` when packed.
fn commit_age_from_store(head: &Path, commit: &str) -> Option<i64> {
    let store = head.parent()?; // .git (or the worktree gitdir)
    // Bounded (the house posture): a hung git child dies with its tree at
    // the deadline instead of stalling the probe loop.
    let output = crate::bounded::output(
        crate::command("git")
            .arg("-C")
            .arg(store.parent().unwrap_or(store))
            .args(["log", "-1", "--format=%ct", commit]),
        GIT_AGE_DEADLINE,
    )
    .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()?.trim().parse().ok()
}

/// Owner-chosen drift set (plan 048): `riir-*`, `seal-*`, `katgpt-rs`.
fn tracked_repo(name: &str) -> bool {
    name.starts_with("riir-") || name.starts_with("seal-") || name == "katgpt-rs"
}

/// Reads HEADs straight from `.git` (no `git` process per repo). Worktrees
/// (`.git` is a file) are skipped: they are per-agent scratch, not drift.
fn repo_heads() -> Vec<RepoHead> {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
    let roots = home
        .map(|home| PathBuf::from(home).join("git"))
        .into_iter()
        .chain([PathBuf::from("E:/git")]);
    let mut heads = Vec::new();
    for root in roots {
        let Ok(entries) = fs::read_dir(&root) else {
            continue;
        };
        for entry in entries.flatten() {
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            if !tracked_repo(&name) {
                continue;
            }
            let git = entry.path().join(".git");
            if !git.is_dir() {
                continue;
            }
            if let Some((branch, head)) = read_head(&git) {
                heads.push(RepoHead { name, branch, head });
            }
        }
    }
    heads.sort_by(|a, b| a.name.cmp(&b.name));
    heads
}

fn read_head(git: &Path) -> Option<(String, String)> {
    let head = fs::read_to_string(git.join("HEAD")).ok()?;
    let head = head.trim();
    let Some(reference) = head.strip_prefix("ref: ") else {
        return Some(("HEAD".into(), head.to_string()));
    };
    let branch = reference
        .strip_prefix("refs/heads/")
        .unwrap_or(reference)
        .to_string();
    let loose = fs::read_to_string(git.join(reference))
        .ok()
        .map(|sha| sha.trim().to_string());
    let sha = loose.or_else(|| {
        fs::read_to_string(git.join("packed-refs"))
            .ok()?
            .lines()
            .find_map(|line| {
                let (sha, name) = line.split_once(' ')?;
                (name == reference).then(|| sha.to_string())
            })
    })?;
    Some((branch, sha))
}

/// Probes every rig in parallel: this one directly, the rest over SSH.
pub fn status(
    mailroom: &Mailroom,
    only: &[String],
) -> Result<Vec<(String, Result<RigProbe>, Duration)>> {
    let results = probe_fleet(mailroom, only)?;
    if only.is_empty() {
        write_fleet_cache(mailroom, &results, &mailroom.rigs()?);
    }
    Ok(results)
}

/// [`status`] without the fleet-cache write. The cache carries the
/// fleet-wide `.issues`/`.plans` scan, which costs far more than every probe
/// together (issue 126); views that only render the probes (the rig panel,
/// its status badge) skip it — the watchdog tick keeps the cache fresh.
pub fn probe_fleet(
    mailroom: &Mailroom,
    only: &[String],
) -> Result<Vec<(String, Result<RigProbe>, Duration)>> {
    let rigs = mailroom.rigs()?;
    for name in only {
        if *name != rigs.self_rig && !rigs.rigs.contains_key(name) {
            bail!("unknown rig {name:?}");
        }
    }
    let mut names: Vec<String> = rigs.rigs.keys().cloned().collect();
    if !names.contains(&rigs.self_rig) {
        names.push(rigs.self_rig.clone());
    }
    names.retain(|name| only.is_empty() || only.contains(name));
    let handles: Vec<_> = names
        .into_iter()
        .map(|name| {
            let home = mailroom.home().to_path_buf();
            let rigs = rigs.clone();
            std::thread::spawn(move || {
                let mailroom = Mailroom::new(home);
                let started = Instant::now();
                let outcome = match name == rigs.self_rig {
                    true => Ok(cached_probe(&mailroom)),
                    false => probe_remote(&mailroom, &rigs, &name),
                };
                (name, outcome, started.elapsed())
            })
        })
        .collect();
    let results: Vec<(String, Result<RigProbe>, Duration)> = handles
        .into_iter()
        .filter_map(|handle| handle.join().ok())
        .collect();
    Ok(results)
}

#[derive(Serialize, Deserialize)]
struct FleetCache {
    at: String,
    summary: String,
    /// Per-repo actionable `.issues`/`.plans` item counts (plan 056 W0),
    /// written when the boss lane is on so worker context can name the
    /// unclaimed queue that "lane empty" summaries tend to fold into "gated".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    issues: Option<BTreeMap<String, usize>>,
    /// Per-rig tenant census (issue 088): who holds each box. Absent while no
    /// tenant has a job anywhere, so the cache is byte-identical before that.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    tenants: BTreeMap<String, Vec<crate::tenant::TenantCensus>>,
}

/// QUIET once meant "no unmanaged contenders": managed jobs are excluded
/// from contenders by design, so a rig deep in an 18-hour exclusive
/// benchmark probed as QUIET and every routing consumer read it as free.
/// Running managed jobs are not quiet either. Benchmark cleanliness keeps
/// checking `contention()` directly, which stays purely contention-based.
fn quiet_reasons(mut not_quiet_because: Vec<String>, running_jobs: usize) -> Vec<String> {
    if running_jobs > 0 {
        not_quiet_because.push(format!("{running_jobs} managed job(s) running"));
    }
    not_quiet_because
}

/// Load and job counts instead of a QUIET/BUSY verdict: a consumer routing
/// work reasons on `cpu 172% (load 51.6/30) · gpu 15% · jobs 1 run (1 excl) ·
/// 5 qd` better than on a label that could not see managed jobs.
pub fn rig_facts(probe: &RigProbe, accepts_jobs: bool) -> String {
    let mut facts = vec![cpu_fact(probe)];
    for gpu in &probe.gpus {
        facts.push(format!("gpu {:.0}%", gpu.util_pct));
    }
    if accepts_jobs {
        facts.push(jobs_fact(probe));
    }
    facts.join(" · ")
}

fn cpu_fact(probe: &RigProbe) -> String {
    match probe.load1 {
        Some(load) => {
            let cores = probe.cores.max(1);
            format!(
                "cpu {}% (load {load:.1}/{cores})",
                (load / cores as f64 * 100.0).round() as i64
            )
        }
        None => format!("{} cores", probe.cores),
    }
}

fn jobs_fact(probe: &RigProbe) -> String {
    let exclusive = probe
        .running
        .iter()
        .filter(|job| job.lane.as_deref() == Some("Exclusive"))
        .count();
    let run = match exclusive {
        0 => format!("{} run", probe.running.len()),
        _ => format!("{} run ({exclusive} excl)", probe.running.len()),
    };
    format!("jobs {run} · {} qd", probe.queued.len())
}

/// One line per rig, for an LLM's context: role, load/GPU/job-count facts
/// (no verdict — reason on the numbers), contention notes, what it is busy
/// with, managed jobs. Written by every full `rig status` (the panel, the
/// badge, the watchdog), so readers like auto_prompt's decider cost no
/// extra requests.
pub fn fleet_summary(
    results: &[(String, Result<RigProbe>, Duration)],
    rigs: &crate::Rigs,
) -> String {
    let mut lines = Vec::new();
    let mut sorted: Vec<&(String, Result<RigProbe>, Duration)> = results.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    for (name, outcome, _) in sorted {
        let rig = rigs.rigs.get(name);
        let role = rig.and_then(|rig| rig.role.clone()).unwrap_or_default();
        let no_jobs = match rig.is_some_and(|rig| !rig.accepts_jobs) {
            true => ", takes no jobs",
            false => "",
        };
        let line = match outcome {
            Err(_) => {
                let routes = match rig.map(|rig| rig.ssh.len()).unwrap_or(0) > 1 {
                    true => format!(
                        " (routes: {})",
                        rig.map(|rig| {
                            rig.ssh
                                .iter()
                                .map(|route| route.label(rigs))
                                .collect::<Vec<_>>()
                                .join(" · ")
                        })
                        .unwrap_or_default()
                    ),
                    false => String::new(),
                };
                format!("- {name} ({role}{no_jobs}): offline{routes}")
            }
            Ok(probe) => {
                let mut busy: Vec<String> = Vec::new();
                for contender in &probe.contenders {
                    if contender.name != "rustc" && !busy.contains(&contender.name) {
                        busy.push(contender.name.clone());
                    }
                }
                busy.truncate(3);
                let jobs: Vec<String> = probe
                    .running
                    .iter()
                    .map(|job| truncate_chars(&job.text, 60))
                    .collect();
                format!(
                    "- {name} ({role}{no_jobs}): {}{}{}{}{}",
                    rig_facts(probe, no_jobs.is_empty()),
                    match probe.via.as_deref() {
                        Some(via) => format!(" (via {via})"),
                        None => String::new(),
                    },
                    match probe.not_quiet_because.is_empty() {
                        true => String::new(),
                        false => format!("; not quiet: {}", probe.not_quiet_because.join(", ")),
                    },
                    match busy.is_empty() {
                        true => String::new(),
                        false => format!("; heavy: {}", busy.join(", ")),
                    },
                    match jobs.is_empty() {
                        true => String::new(),
                        false => format!("; running: {}", jobs.join(" | ")),
                    }
                )
            }
        };
        lines.push(line);
    }
    lines.join("\n")
}

fn write_fleet_cache(
    mailroom: &Mailroom,
    results: &[(String, Result<RigProbe>, Duration)],
    rigs: &crate::Rigs,
) {
    let config = mailroom.watch_config();
    let issues = config.boss.then(|| {
        let exclude: std::collections::BTreeSet<String> =
            config.boss_exclude_repos.iter().cloned().collect();
        crate::boss::actionable_issue_counts(
            &crate::watch::repo_roots(),
            chrono::Utc::now(),
            &exclude,
        )
    });
    let tenants = results
        .iter()
        .filter_map(|(name, outcome, _)| {
            let census = outcome.as_ref().ok()?.tenants.clone();
            (!census.is_empty()).then(|| (name.clone(), census))
        })
        .collect();
    let cache = FleetCache {
        at: chrono::Utc::now().to_rfc3339(),
        summary: fleet_summary(results, rigs),
        issues,
        tenants,
    };
    let path = mailroom.home().join("fleet-cache.json");
    if let Ok(bytes) = serde_json::to_vec(&cache) {
        let staged = path.with_extension("tmp");
        if fs::write(&staged, bytes).is_ok() {
            fs::rename(&staged, &path).ok();
        }
    }
}

/// The cached fleet summary, if some view refreshed it within `max_age`.
pub fn cached_fleet_summary(mailroom: &Mailroom, max_age: chrono::Duration) -> Option<String> {
    let cache: FleetCache =
        serde_json::from_slice(&fs::read(mailroom.home().join("fleet-cache.json")).ok()?).ok()?;
    let at = chrono::DateTime::parse_from_rfc3339(&cache.at).ok()?;
    (chrono::Utc::now().signed_duration_since(at) <= max_age && !cache.summary.is_empty())
        .then_some(cache.summary)
}

/// The cached per-repo actionable-issue counts (plan 056 W0), if some view
/// refreshed them within `max_age` and any are non-empty.
pub fn cached_fleet_issues(
    mailroom: &Mailroom,
    max_age: chrono::Duration,
) -> Option<BTreeMap<String, usize>> {
    let cache: FleetCache =
        serde_json::from_slice(&fs::read(mailroom.home().join("fleet-cache.json")).ok()?).ok()?;
    let at = chrono::DateTime::parse_from_rfc3339(&cache.at).ok()?;
    if chrono::Utc::now().signed_duration_since(at) > max_age {
        return None;
    }
    cache.issues.filter(|issues| !issues.is_empty())
}

fn probe_remote(mailroom: &Mailroom, rigs: &crate::Rigs, name: &str) -> Result<RigProbe> {
    let rig = rigs.rigs.get(name).context("unknown rig")?;
    let command = format!("{} rig probe", rig.bin.as_deref().unwrap_or("agent-mail"));
    let mut failures = Vec::new();
    for route in &rig.ssh {
        match mailroom.ssh(route, &command, PROBE_END) {
            Ok(lines) => {
                let json = lines
                    .iter()
                    .rev()
                    .find(|line| line.trim_start().starts_with('{'))
                    .context("probe printed no JSON (agent-mail too old there?)")?;
                let mut probe: RigProbe =
                    serde_json::from_str(json).context("unparseable probe")?;
                probe.via = route.via_label(rigs);
                return Ok(probe);
            }
            Err(error) => failures.push(format!("{route}: {error:#}")),
        }
    }
    bail!("offline: {}", failures.join("; "))
}

fn orchestrator_line(last_tick: Option<&str>) -> String {
    let last = last_tick.and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok());
    match last {
        Some(at) => {
            let age = chrono::Utc::now().signed_duration_since(at).num_minutes();
            match age > STALE_ORCHESTRATOR_MINUTES {
                true => format!("STALE: last watchdog tick {age} min ago"),
                false => format!("last watchdog tick {age} min ago"),
            }
        }
        None => "STALE: the watchdog has never run".into(),
    }
}

/// Human-readable report, one block per rig.
pub fn render(results: &[(String, Result<RigProbe>, Duration)], rigs: &crate::Rigs) -> String {
    let mut out = String::new();
    let mut sorted: Vec<&(String, Result<RigProbe>, Duration)> = results.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    for (name, outcome, elapsed) in sorted {
        let rig = rigs.rigs.get(name);
        let role = rig.and_then(|rig| rig.role.clone()).unwrap_or_default();
        let jobs = match rig.is_none_or(|rig| rig.accepts_jobs) {
            true => "",
            false => " · no jobs",
        };
        let probe = match outcome {
            Ok(probe) => probe,
            Err(error) => {
                out.push_str(&format!(
                    "{name:<5} {role}{jobs} · OFFLINE ({} ms): {}\n",
                    elapsed.as_millis(),
                    truncate_chars(&format!("{error:#}"), 160)
                ));
                continue;
            }
        };
        let mut facts = Vec::new();
        facts.push(cpu_fact(probe));
        if rig.is_none_or(|rig| rig.accepts_jobs) {
            facts.push(jobs_fact(probe));
        }
        if let (Some(free), Some(total)) = (probe.mem_free_gb, probe.mem_total_gb) {
            facts.push(format!("mem {free:.0}/{total:.0} GB free"));
        }
        if let Some(disk) = probe.disk_free_gb {
            facts.push(format!("disk {disk:.0} GB free"));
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
        if !probe.not_quiet_because.is_empty() {
            facts.push(format!("not quiet: {}", probe.not_quiet_because.join(", ")));
        }
        out.push_str(&format!(
            "{name:<5} {role}{jobs} · {} · {} ms\n",
            facts.join(" · "),
            elapsed.as_millis()
        ));
        // Many same-named workers (a build's rustc fan-out) collapse into one
        // line so the command that owns them stays visible.
        let mut groups: Vec<(&str, Vec<&Contender>)> = Vec::new();
        for contender in &probe.contenders {
            match groups.iter_mut().find(|(name, _)| *name == contender.name) {
                Some((_, members)) => members.push(contender),
                None => groups.push((&contender.name, vec![contender])),
            }
        }
        for (name, members) in groups {
            if members.len() >= COLLAPSE_AT {
                let cpu: f64 = members.iter().map(|member| member.cpu_pct).sum();
                let rss: f64 = members.iter().map(|member| member.rss_gb).sum();
                out.push_str(&format!(
                    "      heavy  {name} ×{} ({cpu:.0}% cpu, {rss:.1} GB total)\n",
                    members.len()
                ));
                continue;
            }
            for contender in members {
                out.push_str(&format!(
                    "      heavy  {} (pid {}, {:.0}% cpu, {:.1} GB, {}){}{}{}\n",
                    contender.name,
                    contender.pid,
                    contender.cpu_pct,
                    contender.rss_gb,
                    contender.arm,
                    contender
                        .source
                        .as_deref()
                        .map(|source| format!(", {source}"))
                        .unwrap_or_default(),
                    contender
                        .cwd
                        .as_deref()
                        .map(|cwd| format!(" in {cwd}"))
                        .unwrap_or_default(),
                    contender
                        .command
                        .as_deref()
                        .map(|command| format!(" `{command}`"))
                        .unwrap_or_default(),
                ));
            }
        }
        for job in &probe.running {
            out.push_str(&format!("      job    RUNNING {}\n", job.text));
        }
        for job in &probe.queued {
            out.push_str(&format!("      job    queued  {}\n", job.text));
        }
        if let Some(starvation) = &probe.starvation {
            out.push_str(&format!("      starved {}\n", starvation));
        }
        // Issue 088: the standing per-tenant census, one line per tenant, so
        // the fairness claim is read off the status, never asserted.
        for tenant in &probe.tenants {
            out.push_str(&format!("      {}\n", tenant.render()));
        }
        for agent in &probe.agents {
            out.push_str(&format!(
                "      agent  {} [{}] {}\n",
                agent.label(),
                agent.status,
                agent.cwd
            ));
        }
        for (target, count) in &probe.outbox {
            out.push_str(&format!(
                "      outbox {count} message(s) waiting for {target}\n"
            ));
        }
        if probe.owner_mail > 0 {
            out.push_str(&format!(
                "      owner  {} escalation(s) waiting: `agent-mail recv --as {OWNER_INBOX}`\n",
                probe.owner_mail
            ));
        }
        if rigs.orchestrator.as_deref() == Some(name.as_str()) {
            out.push_str(&format!(
                "      orchestrator {}\n",
                orchestrator_line(probe.watch_last_tick.as_deref())
            ));
        }
        if let Some(boss) = &probe.boss {
            out.push_str(&format!("      boss     {}\n", boss_line(boss)));
        }
    }
    out
}

/// One line for `rig status`: the watchdog's heartbeat and, when the boss lane
/// is on there, the queue it last judged.
fn boss_line(boss: &crate::watch::BossBeat) -> String {
    let mut parts = vec![format!(
        "boss lane {}: {}",
        if boss.enabled { "on" } else { "off" },
        boss.heartbeat
    )];
    parts.push(format!("{} tick(s) total", boss.ticks));
    if let Some(snapshot) = &boss.snapshot {
        parts.push(format!(
            "{} open item(s) in {} repo(s), {} stale inbox(es)",
            snapshot.open_work_total(),
            snapshot.open_work.len(),
            snapshot.stale_mail_inboxes
        ));
        if let Some((active, cap)) = snapshot.continuation_census {
            let cap = match cap {
                0 => "unlimited".to_string(),
                cap => format!("{cap} per provider"),
            };
            let lanes = snapshot
                .continuation_lanes
                .map(|lanes| {
                    format!(
                        " [{}]",
                        crate::census::Provider::ALL
                            .into_iter()
                            .map(|provider| format!(
                                "{} {}",
                                provider.as_str(),
                                lanes.get(provider)
                            ))
                            .collect::<Vec<_>>()
                            .join(" · ")
                    )
                })
                .unwrap_or_default();
            parts.push(format!("threads: {active} active / cap {cap}{lanes}"));
        }
    }
    parts.join(" · ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_lookup_appends_the_platform_executable_suffix() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("windows-tool.exe"), b"").unwrap();
        std::fs::write(dir.path().join("unix-tool"), b"").unwrap();
        let search_path =
            std::env::join_paths([dir.path().join("absent"), dir.path().to_path_buf()]).unwrap();

        assert!(executable_in(&search_path, "windows-tool", ".exe"));
        assert!(executable_in(&search_path, "windows-tool.exe", ".exe"));
        assert!(!executable_in(&search_path, "windows-tool", ""));
        assert!(executable_in(&search_path, "unix-tool", ""));
    }

    #[test]
    fn a_pile_of_git_processes_outside_the_job_trees_is_not_quiet() {
        let row = |pid: u32, name: &str| ProcessRow {
            pid,
            parent: Some(1),
            group: None,
            name: name.into(),
            cpu_pct: 0.0,
            rss_bytes: 0,
            cputime_min: 0.0,
            command: String::new(),
        };
        let mut rows: Vec<ProcessRow> = (100..100 + GIT_PILE_AT as u32)
            .map(|pid| row(pid, "git"))
            .collect();
        rows.push(row(1, "launchd"));
        let none = std::collections::HashSet::new();
        assert_eq!(
            git_pile(&rows, &none).as_deref(),
            Some("24 git processes (likely orphaned)")
        );
        let a_job_owns_one: std::collections::HashSet<u32> = [100].into_iter().collect();
        assert_eq!(
            git_pile(&rows, &a_job_owns_one),
            None,
            "job-owned git is work"
        );

        for row in &mut rows {
            row.command = "/usr/bin/git -c gc.auto=0 fsmonitor--daemon run".into();
        }
        assert_eq!(git_pile(&rows, &none), None, "idle watchers are not a pile");

        rows.extend((200..200 + GIT_PILE_AT as u32).map(|pid| row(pid, "git")));
        assert_eq!(
            git_pile(&rows, &none).as_deref(),
            Some("24 git processes (likely orphaned)"),
            "watchers do not hide a real pile"
        );
    }

    fn row(name: &str, cpu_pct: f64, rss_gb: f64, cputime_min: f64) -> ProcessRow {
        ProcessRow {
            pid: 1,
            parent: None,
            group: None,
            name: name.into(),
            cpu_pct,
            rss_bytes: (rss_gb * GIB) as u64,
            cputime_min,
            command: String::new(),
        }
    }

    fn vocabulary() -> Vocabulary {
        Vocabulary::from_patterns(
            "cargo|rustc|bench_.*",
            "plan545_.*|llama-server",
            Some("zed|Zed"),
            Some("com.apple.Virtualization.VirtualMachine|qemu-system-.*"),
        )
        .unwrap()
    }

    #[test]
    fn the_vm_class_matches_infrastructure_names_only() {
        let vocab = vocabulary();
        assert!(vocab.is_vm_infrastructure("com.apple.Virtualization.VirtualMachine"));
        assert!(vocab.is_vm_infrastructure("qemu-system-x86_64"));
        assert!(!vocab.is_vm_infrastructure("cargo"));
        assert!(!vocab.is_vm_infrastructure("VirtIO")); // anchored: prefix never matches
    }

    #[test]
    fn classifies_like_riir_ai_perf_rematch() {
        let (vocab, limits) = (vocabulary(), Thresholds::from_env());
        // NAME arm fires at any load.
        assert_eq!(
            classify(&row("cargo", 0.0, 0.0, 0.0), &vocab, &limits),
            Some("name")
        );
        assert_eq!(
            classify(&row("bench_prefill", 1.0, 0.1, 0.0), &vocab, &limits),
            Some("name")
        );
        // GPU-class arm: name-gated at >= 5% cpu.
        assert_eq!(
            classify(&row("plan545_x", 25.7, 1.0, 0.0), &vocab, &limits),
            Some("gpu-class")
        );
        assert_eq!(
            classify(&row("llama-server", 1.0, 9.0, 0.0), &vocab, &limits),
            None
        );
        // RESOURCE arm needs both cpu and memory.
        assert_eq!(
            classify(&row("mystery", 90.0, 3.0, 0.0), &vocab, &limits),
            Some("resource")
        );
        assert_eq!(
            classify(&row("mystery", 90.0, 1.0, 0.0), &vocab, &limits),
            None
        );
        // Editor exemption only under its own bound; the resource arm is
        // reached only at >= 80% cpu, so an exempt editor there is editor-hot.
        assert_eq!(
            classify(&row("zed", 184.5, 3.0, 0.0), &vocab, &limits),
            Some("editor-hot")
        );
        // SUSTAINED tier: >= 100% for >= 10 cpu-minutes, any RSS.
        assert_eq!(
            classify(
                &row("qemu-system-xtensa", 169.0, 0.0, 1334.0),
                &vocab,
                &limits
            ),
            Some("sustained")
        );
        assert_eq!(
            classify(&row("qemu-system-xtensa", 169.0, 0.0, 2.0), &vocab, &limits),
            None
        );
    }

    #[test]
    fn identity_skips_wrappers_and_names_interpreted_scripts() {
        assert_eq!(
            process_identity("env RIIR_X=1 nice ./driver --fast").as_deref(),
            Some("driver")
        );
        assert_eq!(
            process_identity("nohup /usr/bin/cargo build").as_deref(),
            Some("cargo")
        );
        assert_eq!(
            process_identity("A=1 B=2 ./bench_prefill").as_deref(),
            Some("bench_prefill")
        );
        assert_eq!(
            process_identity("/opt/homebrew/bin/python3.12 scripts/rapid-mlx.py --x").as_deref(),
            Some("rapid-mlx.py")
        );
        assert_eq!(process_identity("uv run x").as_deref(), Some("run"));
        assert_eq!(
            process_identity("C:\\tools\\bench.exe").as_deref(),
            Some("bench.exe")
        );
    }

    #[test]
    fn parses_ps_rows_and_cpu_time() {
        let rows = parse_ps(
            "  101  1  101  230.5  4194304  12:34.56 /usr/bin/cargo build --release\n\
             202  1  202   0.0     1024   1-02:03:04 /sbin/launchd\n\
             garbage line\n",
        );
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].name, "cargo");
        assert_eq!(rows[0].group, Some(101));
        assert_eq!(rows[0].rss_bytes, 4 * 1024 * 1024 * 1024);
        assert_eq!(rows[0].cputime_min, 12.0);
        assert_eq!(rows[1].cputime_min, 24.0 * 60.0 + 2.0 * 60.0 + 3.0);
    }

    /// sprint!087 F3: a job's `rustc` whose `cargo` parent exited between
    /// probe ticks re-parents to launchd (ppid 1) — the parent chain loses
    /// it, the process group keeps it. A foreign build in its own group
    /// still counts, and so does a foreign child of launchd.
    #[test]
    fn job_tree_keeps_orphaned_children_by_process_group() {
        let rows = parse_ps(
            "  500     1   500   0.0  1024  0:00.10 agent-mail rig exec j\n\
             600   500   600   0.0  1024  0:00.10 bash -lc cargo build\n\
             610     1   600  99.0  4194304  3:00.00 /bin/rustc --crate-name orphan\n\
             611   610   600  99.0  4194304  3:00.00 /usr/bin/clang -c x.c\n\
             700     1   700  99.0  4194304  3:00.00 /bin/rustc --crate-name foreign\n\
             701     1   701  99.0  4194304  3:00.00 /usr/bin/ld foreign\n",
        );
        let tree = job_tree(&rows, &[500, 600], &[]);
        assert!(
            tree.contains(&610),
            "the re-parented rustc stays the job's own"
        );
        assert!(tree.contains(&611), "and so does its child");
        assert!(
            !tree.contains(&700) && !tree.contains(&701),
            "foreign builds stay contenders"
        );
        // The pre-087 snapshot-descendant arm loses the orphan — the defect.
        let old = descendants(&rows, &[500, 600]);
        assert!(
            !old.contains(&610),
            "the parent chain alone cannot see the orphan"
        );
    }

    /// riir-ai 1263 (2026-11-26): on Windows a child of an exited MSYS fork
    /// stub keeps `parent` pointing at an absent pid forever (no reparent).
    /// The job's own cargo/rustc must rejoin the owned tree through the
    /// payload-marker affinity arm; a broken-parentage row without a marker
    /// hit stays a contender (fail-safe), and a live-parent row is untouched.
    #[test]
    fn broken_parentage_rows_rejoin_through_payload_markers() {
        let rows = parse_ps(
            "  500     1   500   0.0  1024  0:00.10 agent-mail rig exec j\n\
             600   500   600   0.0  1024  0:00.10 powershell -File /e/tmp/t2_gpu_leg_run.ps1\n\
             610  999999   610  99.0 4194304  3:00.00 cargo.exe bench --bench bench_734_stub\n\
             611   610   610  99.0 4194304  3:00.00 rustc --crate-name=bench_734_stub\n\
             700  888888   700  99.0 4194304  3:00.00 cargo.exe test --manifest-path E:\\other\\repo\\Cargo.toml\n\
             900       1   900   0.0  1024  0:00.01 init-spawned monitor\n\
             800   900   800  99.0 4194304  3:00.00 cargo.exe build --release\n",
        );
        let argv = vec![
            "powers".to_string(),
            "-File".to_string(),
            "/e/tmp/t2_gpu_leg_run.ps1 --bench bench_734_stub".to_string(),
        ];
        let markers = payload_markers(&argv);
        assert!(
            markers.iter().any(|m| m.contains("t2_gpu_leg_run.ps1")),
            "the payload script path is a marker, got {markers:?}"
        );
        assert!(
            markers.iter().any(|m| m.contains("bench_734_stub")),
            "the bench target is a marker, got {markers:?}"
        );
        let tree = job_tree(&rows, &[500, 600], &markers);
        assert!(
            tree.contains(&610),
            "the stub-orphaned cargo carries the payload marker and rejoins"
        );
        assert!(
            tree.contains(&611),
            "its live rustc child rejoins through the descendant walk"
        );
        assert!(
            !tree.contains(&700),
            "a broken-parentage foreign build without a marker hit stays a contender"
        );
        assert!(
            !tree.contains(&800),
            "a live-parent row (parent present, outside the tree) is untouched by the affinity arm"
        );
        // The old two-arg shape: no markers, no affinity — both stay foreign.
        let plain = job_tree(&rows, &[500, 600], &[]);
        assert!(
            !plain.contains(&610),
            "markers off: the stub class poisons as before"
        );
    }

    #[test]
    fn payload_markers_keep_only_distinctive_tokens() {
        let argv = vec![
            "bash".to_string(),
            "-lc".to_string(),
            "cargo bench --bench bench_947 --features deltanet_ternary_inference".to_string(),
            "/e/tmp/driver.sh".to_string(),
        ];
        let markers = payload_markers(&argv);
        assert!(
            markers.iter().any(|m| m.contains("driver.sh")),
            "path token kept, got {markers:?}"
        );
        assert!(
            markers
                .iter()
                .any(|m| m.contains("deltanet_ternary_inference")),
            "long feature token kept, got {markers:?}"
        );
        assert!(
            !markers.iter().any(|m| m.contains("cargo"))
                && !markers.iter().any(|m| m.contains("bash")),
            "short generic words dropped, got {markers:?}"
        );
    }

    fn prow(pid: u32, parent: Option<u32>, name: &str) -> ProcessRow {
        ProcessRow {
            pid,
            parent,
            group: None,
            name: name.into(),
            cpu_pct: 0.0,
            rss_bytes: 1024,
            cputime_min: 0.0,
            command: format!("/usr/sbin/{name}"),
        }
    }

    /// i240 T2: a battery child that created its own process group AND
    /// re-parented to the reaper (launchd) escapes both the group arm and
    /// the broken-parentage arm — its parent IS live. A reaper-parented row
    /// whose command carries one of the job's own markers seeds into the
    /// owned tree; without a marker hit it still poisons (fail-safe), and a
    /// live non-reaper parent is untouched.
    #[test]
    fn reaper_parented_battery_children_rejoin_through_payload_markers() {
        let rows = parse_ps(
            "  500     1   500   0.0  1024  0:00.10 agent-mail rig exec j\n\
             600   500   600   0.0  1024  0:00.10 cargo test --release trigger_vote_safetensors\n\
             610     1   700   99.0 4194304  3:00.00 /w/target/release/deps/trigger_vote_safetensors-8926a1b --test-threads 26\n\
             611   610   700   99.0 4194304  3:00.00 /w/target/release/deps/trigger_vote_safetensors-8926a1b case_a\n\
             700     1   800   99.0 4194304  3:00.00 /other/repo/target/release/deps/trigger_vote_sad_case-1111111 case_x\n",
        );
        let argv = vec![
            "cargo".to_string(),
            "test".to_string(),
            "--release".to_string(),
            "trigger_vote_safetensors".to_string(),
        ];
        let markers = payload_markers(&argv);
        assert!(
            markers
                .iter()
                .any(|m| m.contains("trigger_vote_safetensors")),
            "the test name is a marker, got {markers:?}"
        );
        let tree = job_tree(&rows, &[500, 600], &markers);
        assert!(
            tree.contains(&610),
            "the reaper-parented own battery child (own group 700, launchd parent) rejoins"
        );
        assert!(
            tree.contains(&611),
            "and its in-group sibling joins through the descendant walk"
        );
        assert!(
            !tree.contains(&700),
            "a reaper-parented foreign battery without a marker hit stays a contender"
        );
    }

    /// i240 T2: the declared-payload join — a token the argv does not spell
    /// is supplied by `--payload` and joined into the marker set,
    /// containment-deduped against the derived markers.
    #[test]
    fn with_declared_markers_joins_and_dedups() {
        let derived = payload_markers(&[
            "bash".to_string(),
            "-lc".to_string(),
            "cargo bench --bench bench_734_stub --manifest-path /e/tmp/wt/Cargo.toml".to_string(),
        ]);
        let joined = with_declared_markers(derived.clone(), &["BENCH_734_STUB".to_string()]);
        assert_eq!(
            joined, derived,
            "a declared token covered by a derived marker is dropped (containment dedup)"
        );
        let joined = with_declared_markers(
            derived,
            &[
                "trigger_vote".to_string(),
                "  ".to_string(),
                "trigger_vote_x".to_string(),
            ],
        );
        assert!(
            joined.iter().any(|m| m == "trigger_vote"),
            "a fresh declared token joins, lowercased"
        );
        assert!(
            !joined.iter().any(|m| m == "trigger_vote_x"),
            "a token contained by an already-kept one is dropped"
        );
        assert!(joined.len() <= 16, "the cap holds");
    }

    #[test]
    fn ancestry_chain_runs_from_the_sshd_session_down_to_the_poisoner() {
        let rows = [
            prow(1, None, "launchd"),
            prow(210, Some(1), "sshd-session"),
            prow(220, Some(210), "zsh"),
            prow(230, Some(220), "python3"),
        ];
        let by_pid: std::collections::HashMap<u32, &ProcessRow> =
            rows.iter().map(|row| (row.pid, row)).collect();
        assert_eq!(
            ancestry_chain(&by_pid, 230, 210),
            "sshd-session(210) > zsh(220) > python3(230)"
        );
    }

    /// i240 T2: the sshd-ancestor walk — a contender under an sshd session
    /// resolves its ancestor; a GUI-session process has none.
    #[test]
    fn sshd_ancestor_walk_finds_the_session() {
        let rows = [
            prow(1, None, "launchd"),
            prow(200, Some(1), "sshd"),
            prow(210, Some(200), "sshd-session"),
            prow(220, Some(210), "zsh"),
            prow(230, Some(220), "cargo"),
            prow(300, Some(1), "Zed"),
            prow(310, Some(300), "cargo"),
        ];
        let by_pid: std::collections::HashMap<u32, &ProcessRow> =
            rows.iter().map(|row| (row.pid, row)).collect();
        // The nearest sshd-named ancestor is the per-connection session
        // process: it holds the ESTABLISHED socket the peer lookup reads; the
        // listening daemon above it only holds LISTEN.
        assert_eq!(sshd_ancestor(&by_pid, 230), Some(210));
        assert_eq!(sshd_ancestor(&by_pid, 220), Some(210));
        assert_eq!(sshd_ancestor(&by_pid, 210), Some(200));
        assert_eq!(
            sshd_ancestor(&by_pid, 310),
            None,
            "a GUI tree has no sshd ancestor"
        );
        assert_eq!(
            sshd_ancestor(&by_pid, 200),
            None,
            "sshd itself walks to nothing here"
        );
    }

    /// i240 T2: the lsof peer parser — the ESTABLISHED TCP line's foreign
    /// address names the calling box; loopback and wildcard ends never do.
    #[test]
    fn parse_lsof_peer_reads_the_calling_box() {
        let output = "COMMAND   PID USER   FD   TYPE DEVICE SIZE/OFF NODE NAME\n\
sshd 200 katopz  8u  IPv4 0xtw      0t0  TCP 100.85.179.44:22->100.125.16.103:52345 (ESTABLISHED)\n\
sshd 200 katopz  9u  IPv6 0xtw6     0t0  TCP *:22 (LISTEN)\n";
        assert_eq!(parse_lsof_peer(output), Some("100.125.16.103".into()));
        let loopback =
            "sshd 200 katopz  8u  IPv4 0xtw 0t0 TCP 127.0.0.1:22->127.0.0.1:50000 (ESTABLISHED)\n";
        assert_eq!(
            parse_lsof_peer(loopback),
            None,
            "a loopback session names no box"
        );
        let closed =
            "sshd 200 katopz  8u  IPv4 0xtw 0t0 TCP 100.85.179.44:22->10.0.0.9:52345 (CLOSED)\n";
        assert_eq!(
            parse_lsof_peer(closed),
            None,
            "a closed session names nothing"
        );
    }

    #[test]
    fn missing_vocabulary_is_blind_not_quiet() {
        let dir = tempfile::tempdir().unwrap();
        assert!(Vocabulary::load(dir.path()).is_err());
        fs::write(
            dir.path().join("contender_names.txt"),
            "# only comments\n\n",
        )
        .unwrap();
        fs::write(dir.path().join("contender_gpu_names.txt"), "gpu\n").unwrap();
        assert!(Vocabulary::load(dir.path()).is_err());
        fs::write(dir.path().join("contender_names.txt"), "cargo\n").unwrap();
        assert!(
            Vocabulary::load(dir.path()).is_ok(),
            "the exemption list is optional"
        );
    }

    #[test]
    fn fleet_summary_is_one_line_per_rig_and_cached() {
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        room.init("amo").unwrap();
        let rigs: crate::Rigs = serde_json::from_str(
            r#"{"self":"amo","rigs":{"amo":{"ssh":["katopz@100.111.186.76"]},"bmo":{"ssh":["katopz@100.100.117.44",{"target":"katopz@192.168.10.2","jump":"katopz@100.111.186.76"}],"role":"runner"},"m3":{"ssh":[],"role":"orchestrator","accepts_jobs":false}}}"#,
        )
        .unwrap();
        let bmo: RigProbe = serde_json::from_str(
            r#"{"rig":"bmo","os":"macos","at":"","cores":30,"quiet":false,"not_quiet_because":["1 contender(s)"],
                "contenders":[{"pid":1,"name":"bench_809","cpu_pct":90.0,"rss_gb":8.0,"arm":"name"}],
                "running":[{"id":"x","text":"0e6ffdbe Shared 9 min · zed release build"}],"via":"amo"}"#,
        )
        .unwrap();
        let results = vec![
            ("bmo".to_string(), Ok(bmo), Duration::ZERO),
            (
                "m3".to_string(),
                Err(anyhow::anyhow!("down")),
                Duration::ZERO,
            ),
        ];
        let summary = fleet_summary(&results, &rigs);
        assert_eq!(
            summary,
            "- bmo (runner): 30 cores · jobs 1 run · 0 qd (via amo); not quiet: 1 contender(s); heavy: bench_809; running: 0e6ffdbe Shared 9 min · zed release build\n- m3 (orchestrator, takes no jobs): offline"
        );

        // A multi-route rig that is down names its routes in the offline line.
        let results = vec![(
            "bmo".to_string(),
            Err(anyhow::anyhow!(
                "offline: katopz@100.100.117.44: timeout; katopz@192.168.10.2 via katopz@100.111.186.76: timeout"
            )),
            Duration::ZERO,
        )];
        assert_eq!(
            fleet_summary(&results, &rigs),
            "- bmo (runner): offline (routes: 100.100.117.44 · 192.168.10.2 via amo)"
        );

        // Online through the jump: the winner is named; direct winners are not.
        let quiet_probe = |via: Option<&str>| RigProbe {
            via: via.map(str::to_string),
            ..serde_json::from_str::<RigProbe>(
                r#"{"rig":"bmo","os":"macos","at":"","cores":30,"quiet":true}"#,
            )
            .unwrap()
        };
        let results = vec![(
            "bmo".to_string(),
            Ok(quiet_probe(Some("amo"))),
            Duration::ZERO,
        )];
        assert_eq!(
            fleet_summary(&results, &rigs),
            "- bmo (runner): 30 cores · jobs 0 run · 0 qd (via amo)"
        );
        let results = vec![("bmo".to_string(), Ok(quiet_probe(None)), Duration::ZERO)];
        assert_eq!(
            fleet_summary(&results, &rigs),
            "- bmo (runner): 30 cores · jobs 0 run · 0 qd"
        );

        write_fleet_cache(&room, &results, &rigs);
        assert_eq!(
            cached_fleet_summary(&room, chrono::Duration::minutes(5)),
            Some("- bmo (runner): 30 cores · jobs 0 run · 0 qd".to_string())
        );
        assert_eq!(
            cached_fleet_summary(&room, chrono::Duration::seconds(-1)),
            None,
            "stale cache is ignored"
        );
    }

    #[test]
    fn running_managed_jobs_are_not_quiet_and_read_as_facts() {
        // bmo once probed QUIET while an 18-hour exclusive census ran: managed
        // jobs are not contenders, so the verdict could not see them. The probe
        // names them as a not-quiet reason and the summary carries raw numbers.
        assert!(quiet_reasons(Vec::new(), 0).is_empty());
        assert_eq!(
            quiet_reasons(vec!["1 contender(s)".into()], 2),
            vec!["1 contender(s)", "2 managed job(s) running"]
        );
        let probe: RigProbe = serde_json::from_str(
            r#"{"rig":"bmo","os":"macos","at":"","cores":30,"load1":51.6,"quiet":false,
                "not_quiet_because":["1 managed job(s) running"],
                "running":[{"id":"x","text":"8aaf2bc9 Exclusive 753 min · i1241 census","lane":"Exclusive"}],
                "queued":[{"id":"y","text":"61f26ae8 Shared · probe"}]}"#,
        )
        .unwrap();
        assert!(!probe.quiet);
        assert_eq!(
            rig_facts(&probe, true),
            "cpu 172% (load 51.6/30) · jobs 1 run (1 excl) · 1 qd"
        );
        // A rig that takes no jobs shows capacity facts only.
        assert_eq!(rig_facts(&probe, false), "cpu 172% (load 51.6/30)");
        // The status block reports the same numbers; the not-quiet reason
        // replaces the old BUSY/QUIET verdict slot.
        let rigs: crate::Rigs = serde_json::from_str(
            r#"{"self":"amo","rigs":{"bmo":{"ssh":["katopz@bmo"],"role":"runner"}}}"#,
        )
        .unwrap();
        assert_eq!(
            render(&[("bmo".to_string(), Ok(probe), Duration::ZERO)], &rigs),
            "bmo   runner · cpu 172% (load 51.6/30) · jobs 1 run (1 excl) · 1 qd · not quiet: 1 managed job(s) running · 0 ms\n      job    RUNNING 8aaf2bc9 Exclusive 753 min · i1241 census\n      job    queued  61f26ae8 Shared · probe\n"
        );
        let idle: RigProbe =
            serde_json::from_str(r#"{"rig":"bmo","os":"macos","at":"","cores":30,"quiet":true}"#)
                .unwrap();
        assert_eq!(
            render(&[("bmo".to_string(), Ok(idle), Duration::ZERO)], &rigs),
            "bmo   runner · 30 cores · jobs 0 run · 0 qd · 0 ms\n"
        );
    }

    #[test]
    fn starvation_is_rendered_under_the_queue_it_explains() {
        // Sprint!346 (issue 100): the starvation line rides the probe and
        // renders only when present; probes without it keep their bytes.
        let rigs: crate::Rigs =
            serde_json::from_str(r#"{"self":"amo","rigs":{"amo":{"ssh":[]}}}"#).unwrap();
        let starved: RigProbe = serde_json::from_str(
            r##"{"rig":"amo","os":"macos","at":"","cores":30,"quiet":false,
                "not_quiet_because":["2 contender(s)"],
                "queued":[{"id":"0199a7a8-0000","text":"#1 0199a7a8 Exclusive · bench · est 30m","lane":"Exclusive"}],
                "starvation":"2 queued job(s) above the 30m backfill cap cannot start while the box is not quiet (head 0199a7a8 Exclusive waits on quiet)"}"##,
        )
        .unwrap();
        let rendered = render(&[("amo".to_string(), Ok(starved), Duration::ZERO)], &rigs);
        assert!(
            rendered.contains("      starved 2 queued job(s) above the 30m backfill cap"),
            "{rendered}"
        );
        // Absent field (older probe caches) renders nothing extra.
        let plain: RigProbe = serde_json::from_str(
            r#"{"rig":"amo","os":"macos","at":"","cores":30,"quiet":false,
                "not_quiet_because":["2 contender(s)"]}"#,
        )
        .unwrap();
        assert!(plain.starvation.is_none());
        let rendered = render(&[("amo".to_string(), Ok(plain), Duration::ZERO)], &rigs);
        assert!(!rendered.contains("starved"), "{rendered}");
    }

    /// Issue 088: `rig status` and `fleet-cache.json` carry the tenant column
    /// and the standing per-tenant census, and stay byte-identical while no
    /// tenant has a job anywhere.
    #[test]
    fn status_and_fleet_cache_carry_the_tenant_column_and_census() {
        let dir = tempfile::tempdir().unwrap();
        let room = Mailroom::new(dir.path().to_path_buf());
        room.init("amo").unwrap();
        let rigs: crate::Rigs = serde_json::from_str(
            r#"{"self":"amo","rigs":{"amo":{"ssh":[]},"bmo":{"ssh":["katopz@bmo"],"role":"runner"}}}"#,
        )
        .unwrap();
        let tenant_probe: RigProbe = serde_json::from_str(
            r##"{"rig":"bmo","os":"macos","at":"","cores":30,"quiet":false,
                "not_quiet_because":["1 managed job(s) running"],
                "running":[{"id":"r1","text":"aaaa1111 Shared · tenant partner-a · 5 min · build · for -","lane":"Shared","tenant":"partner-a"}],
                "queued":[{"id":"q1","text":"#1 bbbb2222 Shared · tenant partner-b · hours · est 10m · probe · for -","lane":"Shared","tenant":"partner-b"}],
                "tenants":[{"tenant":"partner-a","running":1,"queued":0,"done":3,"oldest_waited_secs":null},
                           {"tenant":"partner-b","running":0,"queued":1,"done":0,"oldest_waited_secs":7200}]}"##,
        )
        .unwrap();
        assert_eq!(tenant_probe.tenants.len(), 2);
        assert_eq!(tenant_probe.queued[0].tenant.as_deref(), Some("partner-b"));
        let results = vec![("bmo".to_string(), Ok(tenant_probe), Duration::ZERO)];
        let rendered = render(&results, &rigs);
        assert!(
            rendered.contains(
                "job    RUNNING aaaa1111 Shared · tenant partner-a · 5 min · build · for -\n"
            ),
            "{rendered}"
        );
        assert!(rendered.contains("job    queued  #1 bbbb2222 Shared · tenant partner-b · hours · est 10m · probe · for -\n"), "{rendered}");
        assert!(
            rendered.contains("      tenant partner-a · waiting 0 · running 1 · finished 3\n"),
            "{rendered}"
        );
        assert!(
            rendered.contains(
                "      tenant partner-b · waiting 1 (oldest 2h) · running 0 · finished 0\n"
            ),
            "{rendered}"
        );
        // A probe from a pre-tenancy build decodes with an empty census.
        let old: RigProbe =
            serde_json::from_str(r#"{"rig":"bmo","os":"macos","at":"","cores":30,"quiet":true}"#)
                .unwrap();
        assert!(old.tenants.is_empty());

        write_fleet_cache(&room, &results, &rigs);
        let cache: serde_json::Value =
            serde_json::from_slice(&fs::read(dir.path().join("fleet-cache.json")).unwrap())
                .unwrap();
        assert_eq!(cache["tenants"]["bmo"][0]["tenant"], "partner-a");
        assert_eq!(cache["tenants"]["bmo"][1]["queued"], 1);
        assert_eq!(cache["tenants"]["bmo"][1]["oldest_waited_secs"], 7200);

        // Byte identity: an all-first-party fleet writes no `tenants` key.
        let first_party: RigProbe =
            serde_json::from_str(r#"{"rig":"bmo","os":"macos","at":"","cores":30,"quiet":true}"#)
                .unwrap();
        let results = vec![("bmo".to_string(), Ok(first_party), Duration::ZERO)];
        write_fleet_cache(&room, &results, &rigs);
        let bytes = fs::read_to_string(dir.path().join("fleet-cache.json")).unwrap();
        assert!(!bytes.contains("tenants"), "{bytes}");
        let cache: serde_json::Value = serde_json::from_str(&bytes).unwrap();
        // Only pre-088 keys remain (`issues` is written whenever the boss lane
        // finds open work in this box's ~/git, so it is environment-dependent).
        let mut keys: Vec<&str> = cache
            .as_object()
            .map(|object| object.keys().map(String::as_str).collect())
            .unwrap_or_default();
        keys.sort();
        assert!(
            keys.iter()
                .all(|key| ["at", "summary", "issues"].contains(key)),
            "{keys:?}"
        );
        assert!(
            keys.contains(&"at") && keys.contains(&"summary"),
            "{keys:?}"
        );
    }
}
