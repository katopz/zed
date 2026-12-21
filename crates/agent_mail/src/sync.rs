//! `agent-mail rig sync` (issue 086 part A): keep a rig's workspace clones
//! fresh with fast-forwards only, never touching a clone that holds state.
//!
//! Gates read sibling clones as-is, so a clone nobody works in rots (bmo sat
//! 653 behind; a 6-behind seal-std on amo made a fake gate RED). This is the
//! deterministic body of the boss checklist's git-hygiene step; the watchdog
//! queues it on every rig, and only the residue it reports needs an agent.
//!
//! Rules, in order, per main clone (`<root>/<name>/.git` is a directory —
//! linked worktrees are someone's working area and are never visited):
//! - a dirty TRACKED file blocks everything (never stashed), except a
//!   lockfile-class artefact: when every dirty file is a `Cargo.lock` older
//!   than [`LOCKFILE_STALE`], it is restored and the clone proceeds;
//! - commits no remote has (HEAD or the local default branch) block
//!   everything: a pull or checkout could strand them;
//! - a clean, off-branch clone with nothing unpushed goes back to its default
//!   branch — unless HEAD moved within [`RECENT_CHECKOUT`] (a live checkout);
//! - on the default branch, `merge --ff-only` its upstream.

use anyhow::{Context as _, Result};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// A dirty `Cargo.lock` older than this is a build artefact, not WIP.
pub const LOCKFILE_STALE: Duration = Duration::from_secs(3 * 24 * 3600);
/// A HEAD that moved this recently is someone's live checkout: leave it.
pub const RECENT_CHECKOUT: Duration = Duration::from_secs(2 * 3600);
/// Fixed title of the watchdog-queued sync job; the dedupe key on a rig.
pub const SYNC_JOB_TITLE: &str = "rig sync (issue 086)";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Fast-forwarded (possibly after a lockfile restore or a branch return).
    Synced,
    /// Already at its upstream.
    Fresh,
    /// Report-only: tracked files changed.
    Dirty,
    /// Report-only: commits no remote has.
    Unpushed,
    /// Report-only: off its default branch with a recent HEAD move.
    InUse,
    /// Report-only: no origin, no default branch, or no upstream.
    NoRemote,
    /// Report-only: a git step failed (fetch, checkout, diverged history).
    Failed,
}

impl Verdict {
    pub fn label(self) -> &'static str {
        match self {
            Verdict::Synced => "synced",
            Verdict::Fresh => "fresh",
            Verdict::Dirty => "DIRTY",
            Verdict::Unpushed => "UNPUSHED",
            Verdict::InUse => "IN-USE",
            Verdict::NoRemote => "no-remote",
            Verdict::Failed => "FAILED",
        }
    }

    /// Whether an agent has to look at this clone.
    pub fn is_residue(self) -> bool {
        matches!(
            self,
            Verdict::Dirty | Verdict::Unpushed | Verdict::InUse | Verdict::Failed
        )
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    pub name: String,
    pub verdict: Verdict,
    pub detail: String,
}

fn git(repo: &Path, args: &[&str]) -> Result<String> {
    crate::bounded::git(repo, args, crate::bounded::GIT_STEP_DEADLINE)
}

fn count(repo: &Path, args: &[&str]) -> usize {
    git(repo, args)
        .ok()
        .and_then(|out| out.parse().ok())
        .unwrap_or(0)
}

/// ssh options every sync fetch carries (issue 148, the fleet ssh law): a dead
/// host fails in seconds instead of the OS's ~75 s TCP connect timeout, and a
/// key/host prompt can never wait on a terminal nobody watches.
const BOUNDED_SSH_OPTS: &str =
    "-o BatchMode=yes -o ConnectTimeout=5 -o ServerAliveInterval=15 -o ServerAliveCountMax=3";
/// Same-repo remotes tried, in order, when `origin`'s host is unreachable —
/// the amo↔bmo Thunderbolt bridge outlives a down tailscaled (issue 148).
const FALLBACK_REMOTES: [&str; 2] = ["bridge", "lan"];

/// Per-run fetch state shared across clones: a host that refused a connect
/// once is skipped for the rest of the run, so one dead host costs one
/// connect timeout, not one per clone (issue 148 T2).
#[derive(Debug, Default)]
pub struct FetchState {
    unreachable: HashSet<String>,
    ssh_command: Option<String>,
}

impl FetchState {
    /// `GIT_SSH_COMMAND` for this run: the caller's own command (env, else
    /// global `core.sshCommand`, else `ssh`) with [`BOUNDED_SSH_OPTS`]
    /// appended. ssh takes the FIRST value of an option, so a caller that
    /// already pins one keeps it.
    fn ssh_command(&mut self, repo: &Path) -> &str {
        self.ssh_command.get_or_insert_with(|| {
            let base = std::env::var("GIT_SSH_COMMAND")
                .ok()
                .filter(|cmd| !cmd.trim().is_empty())
                .or_else(|| {
                    git(repo, &["config", "--get", "core.sshCommand"])
                        .ok()
                        .filter(|cmd| !cmd.is_empty())
                })
                .unwrap_or_else(|| "ssh".into());
            format!("{base} {BOUNDED_SSH_OPTS}")
        })
    }
}

/// The network host of a git remote URL (`host` or `host:port`), or `None`
/// for a local path / `file://` URL. Handles `scheme://[user@]host[:port]/…`
/// and scp-like `[user@]host:path`.
fn url_host(url: &str) -> Option<String> {
    if let Some((scheme, rest)) = url.split_once("://") {
        if scheme == "file" {
            return None;
        }
        let authority = rest.split('/').next()?;
        let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
        return (!host.is_empty()).then(|| host.to_string());
    }
    let (head, _) = url.split_once(':')?;
    // `C:\…` is a Windows path, `/a:b` or `./a:b` a local one.
    if head.len() <= 1 || head.contains('/') || head.contains('\\') {
        return None;
    }
    let host = head.rsplit_once('@').map_or(head, |(_, h)| h);
    (!host.is_empty()).then(|| host.to_string())
}

/// The repo name a remote URL points at: last path component, `.git` stripped.
fn url_repo_name(url: &str) -> Option<&str> {
    let path = url.trim_end_matches('/');
    let tail = path.rsplit(['/', ':', '\\']).next()?;
    let name = tail.strip_suffix(".git").unwrap_or(tail);
    (!name.is_empty()).then_some(name)
}

/// Whether a fetch failure means the HOST could not be reached (as opposed to
/// a repo/auth/ref problem on a live host).
fn is_connect_failure(error: &str) -> bool {
    [
        "ssh: connect to host",
        "Could not resolve hostname",
        "Could not resolve host",
        "Connection timed out during banner exchange",
        "Failed to connect to",
        "Network is unreachable",
        "No route to host",
        "killed after",
    ]
    .iter()
    .any(|needle| error.contains(needle))
}

/// Fetches `origin` with bounded ssh; when origin's host is unreachable,
/// fetches the first same-repo [`FALLBACK_REMOTES`] entry INTO
/// `refs/remotes/origin/*`, so every later verdict (default branch, behind
/// count, fast-forward) reads the same refs it always does. Returns a note
/// when a fallback served the fetch.
fn fetch_origin(repo: &Path, state: &mut FetchState) -> Result<Option<String>> {
    let ssh = state.ssh_command(repo).to_string();
    let envs = [("GIT_SSH_COMMAND", ssh.as_str())];
    // The fallback carries an explicit refspec and NO --prune: pruning
    // `refs/remotes/origin/*` against another remote's heads could drop the
    // `origin/HEAD` symref; a stale branch ref is harmless until origin is back.
    let fetch = |remote: &str, refspec: Option<&str>| {
        let mut args = vec!["fetch", "--quiet", remote];
        match refspec {
            Some(refspec) => args.push(refspec),
            None => args.insert(1, "--prune"),
        }
        crate::bounded::git_with_env(repo, &args, &envs, crate::bounded::GIT_STEP_DEADLINE)
    };
    let url_of = |remote: &str| git(repo, &["remote", "get-url", remote]).ok();
    let origin_url = url_of("origin").unwrap_or_default();
    let origin_host = url_host(&origin_url);

    let origin_error = match origin_host
        .as_ref()
        .filter(|host| state.unreachable.contains(*host))
    {
        Some(host) => format!("origin host {host} unreachable earlier this run"),
        None => match fetch("origin", None) {
            Ok(_) => return Ok(None),
            Err(error) => {
                let error = format!("{error:#}");
                if !is_connect_failure(&error) {
                    anyhow::bail!(error);
                }
                if let Some(host) = &origin_host {
                    state.unreachable.insert(host.clone());
                }
                error
            }
        },
    };

    let wanted = url_repo_name(&origin_url);
    for remote in FALLBACK_REMOTES {
        let Some(url) = url_of(remote) else { continue };
        if wanted.is_none() || url_repo_name(&url) != wanted {
            continue; // never refresh origin's refs from a different repo
        }
        let host = url_host(&url);
        if host.as_ref().is_some_and(|h| state.unreachable.contains(h)) {
            continue;
        }
        match fetch(remote, Some("+refs/heads/*:refs/remotes/origin/*")) {
            Ok(_) => {
                return Ok(Some(format!(
                    "fetched via {remote} (origin {})",
                    origin_host.as_deref().unwrap_or("?")
                )));
            }
            Err(error) => {
                if let Some(host) = host
                    && is_connect_failure(&format!("{error:#}"))
                {
                    state.unreachable.insert(host);
                }
            }
        }
    }
    anyhow::bail!(origin_error)
}

/// Main clones under `root`, sorted. A linked worktree's `.git` is a file.
pub fn workspace_clones(root: &Path) -> Result<Vec<PathBuf>> {
    let mut clones = std::fs::read_dir(root)
        .with_context(|| format!("workspace root {}", root.display()))?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.join(".git").is_dir())
        .collect::<Vec<_>>();
    clones.sort();
    Ok(clones)
}

/// The branch the fleet works on: `develop` whenever origin has it (the
/// fleet law — several repos' `origin/HEAD` still says `main`, and returning
/// those clones to `main` would park them off the working line), else
/// `origin/HEAD`, else `main`/`master`.
fn default_branch(repo: &Path) -> Option<String> {
    let on_origin = |branch: &str| {
        git(
            repo,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/remotes/origin/{branch}"),
            ],
        )
        .is_ok()
    };
    if on_origin("develop") {
        return Some("develop".into());
    }
    if let Ok(head) = git(
        repo,
        &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"],
    ) && let Some(branch) = head.strip_prefix("origin/")
    {
        return Some(branch.to_string());
    }
    ["main", "master"]
        .into_iter()
        .find(|branch| on_origin(branch))
        .map(str::to_string)
}

fn age(path: &Path, now: SystemTime) -> Option<Duration> {
    let modified = std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()?;
    Some(now.duration_since(modified).unwrap_or_default())
}

fn format_age(age: Duration) -> String {
    let hours = age.as_secs() / 3600;
    match hours {
        0 => format!("{}m", age.as_secs() / 60),
        hours if hours < 48 => format!("{hours}h"),
        hours => format!("{}d", hours / 24),
    }
}

/// Syncs one clone. `dry_run` fetches nothing and changes nothing: it
/// reports what a real run would do against the refs already on disk.
pub fn sync_clone(repo: &Path, dry_run: bool, now: SystemTime) -> Outcome {
    sync_clone_with(repo, dry_run, now, &mut FetchState::default())
}

/// [`sync_clone`] sharing `state` (the unreachable-host cache) across clones.
pub fn sync_clone_with(
    repo: &Path,
    dry_run: bool,
    now: SystemTime,
    state: &mut FetchState,
) -> Outcome {
    let name = repo
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| repo.display().to_string());
    let (verdict, detail) = match sync_clone_inner(repo, dry_run, now, state) {
        Ok(result) => result,
        Err(error) => (Verdict::Failed, format!("{error:#}")),
    };
    Outcome {
        name,
        verdict,
        detail,
    }
}

fn sync_clone_inner(
    repo: &Path,
    dry_run: bool,
    now: SystemTime,
    state: &mut FetchState,
) -> Result<(Verdict, String)> {
    if git(repo, &["remote", "get-url", "origin"]).is_err() {
        return Ok((Verdict::NoRemote, "no origin remote".into()));
    }
    let mut notes = Vec::new();
    if !dry_run {
        notes.extend(fetch_origin(repo, state).context("fetch")?);
    }
    let Some(default) = default_branch(repo) else {
        return Ok((
            Verdict::NoRemote,
            "origin has no develop/main/master".into(),
        ));
    };

    let dirty = git(repo, &["diff", "--name-only", "HEAD"])?
        .lines()
        .map(str::to_string)
        .collect::<Vec<_>>();
    if !dirty.is_empty() {
        let ages = dirty
            .iter()
            .map(|file| age(&repo.join(file), now))
            .collect::<Vec<_>>();
        let lockfile_only = dirty.iter().zip(&ages).all(|(file, age)| {
            Path::new(file)
                .file_name()
                .is_some_and(|name| name == "Cargo.lock")
                && age.is_some_and(|age| age >= LOCKFILE_STALE)
        });
        if !lockfile_only {
            let newest = ages.iter().flatten().min().copied();
            return Ok((
                Verdict::Dirty,
                format!(
                    "{} dirty file(s), newest {} ago: {}",
                    dirty.len(),
                    newest.map(format_age).unwrap_or_else(|| "?".into()),
                    dirty.join(", ")
                ),
            ));
        }
        if dry_run {
            notes.push(format!("would restore stale {}", dirty.join(", ")));
        } else {
            let mut args = vec!["checkout", "--"];
            args.extend(dirty.iter().map(String::as_str));
            git(repo, &args).context("lockfile restore")?;
            notes.push(format!("restored stale {}", dirty.join(", ")));
        }
    }

    let unpushed = count(repo, &["rev-list", "--count", "HEAD", "--not", "--remotes"]);
    if unpushed > 0 {
        return Ok((
            Verdict::Unpushed,
            format!("{unpushed} commit(s) on HEAD that no remote has"),
        ));
    }

    let branch = git(repo, &["symbolic-ref", "--quiet", "--short", "HEAD"]).ok();
    if branch.as_deref() != Some(default.as_str()) {
        let here = branch.unwrap_or_else(|| "DETACHED".into());
        if age(&repo.join(".git/HEAD"), now).is_some_and(|age| age < RECENT_CHECKOUT) {
            return Ok((
                Verdict::InUse,
                format!(
                    "on {here}, checked out within {} — a live checkout",
                    format_age(RECENT_CHECKOUT)
                ),
            ));
        }
        let local_default = format!("refs/heads/{default}");
        if git(repo, &["rev-parse", "--verify", "--quiet", &local_default]).is_ok() {
            let stranded = count(
                repo,
                &["rev-list", "--count", &default, "--not", "--remotes"],
            );
            if stranded > 0 {
                return Ok((
                    Verdict::Unpushed,
                    format!("on {here}; local {default} has {stranded} commit(s) no remote has"),
                ));
            }
        }
        if dry_run {
            notes.push(format!("would return {here} → {default}"));
        } else {
            git(repo, &["checkout", "--quiet", &default]).context("return to default branch")?;
            notes.push(format!("returned {here} → {default}"));
        }
    }

    let upstream = git(
        repo,
        &["rev-parse", "--abbrev-ref", &format!("{default}@{{u}}")],
    )
    .unwrap_or_else(|_| format!("origin/{default}"));
    let behind = count(
        repo,
        &["rev-list", "--count", &format!("{default}..{upstream}")],
    );
    if behind == 0 {
        let verdict = match notes.is_empty() {
            true => Verdict::Fresh,
            false => Verdict::Synced,
        };
        notes.push(format!("{default} at {upstream}"));
        return Ok((verdict, notes.join("; ")));
    }
    if dry_run {
        notes.push(format!(
            "would fast-forward {behind} commit(s) on {default}"
        ));
        return Ok((Verdict::Synced, notes.join("; ")));
    }
    git(repo, &["merge", "--ff-only", "--quiet", &upstream])
        .with_context(|| format!("{default} cannot fast-forward to {upstream}"))?;
    notes.push(format!("fast-forwarded {behind} commit(s) on {default}"));
    Ok((Verdict::Synced, notes.join("; ")))
}

pub fn sync_workspace(root: &Path, dry_run: bool) -> Result<Vec<Outcome>> {
    sync_workspace_with(root, dry_run, |_| {})
}

/// [`sync_workspace`], calling `on_each` as every clone finishes — a job
/// killed at its timeout still leaves a log of where it got to (issue 148 T4).
pub fn sync_workspace_with(
    root: &Path,
    dry_run: bool,
    mut on_each: impl FnMut(&Outcome),
) -> Result<Vec<Outcome>> {
    let now = SystemTime::now();
    let mut state = FetchState::default();
    Ok(workspace_clones(root)?
        .iter()
        .map(|repo| {
            let outcome = sync_clone_with(repo, dry_run, now, &mut state);
            on_each(&outcome);
            outcome
        })
        .collect())
}

/// Verdict for a workspace whose target rig holds a running Exclusive job:
/// the cycle is deferred whole, never partial (sprint!509 — the sync must be
/// exclusive-window-aware; the 2026-12-14 15:17Z incident class).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowVerdict {
    /// No running Exclusive job: sync proceeds.
    Clear,
    /// A running Exclusive job holds the clones: the whole cycle defers.
    Held(&'static str),
}

/// Reads THIS rig's job table directly (the same source `rig status` renders):
/// any RUNNING job in the Exclusive lane holds the window. The queued-but-not-
/// started tail does not — those wait behind the window themselves, and the
/// watchdog's `sync_due_rigs` already refuses to queue a sync under one.
pub fn window_verdict(mailroom: &crate::Mailroom) -> WindowVerdict {
    let jobs = mailroom.job_summary();
    let held = jobs
        .running
        .iter()
        .find(|job| job.lane.as_deref() == Some("Exclusive"));
    match held {
        None => WindowVerdict::Clear,
        Some(job) => {
            let title = job.title.clone().unwrap_or_else(|| job.text.clone());
            let mut short = title.as_str();
            if short.floor_char_boundary(60) != short.len() || short.len() > 60 {
                short = &short[..short.floor_char_boundary(60)];
            }
            WindowVerdict::Held(Box::leak(short.to_string().into_boxed_str()))
        }
    }
}

/// One line per clone, then a totals line. Residue first, so a truncated
/// job log still shows what needs a hand.
pub fn report(outcomes: &[Outcome]) -> String {
    let mut ordered = outcomes.iter().collect::<Vec<_>>();
    ordered.sort_by_key(|outcome| !outcome.verdict.is_residue());
    let mut lines = ordered
        .iter()
        .map(|outcome| {
            format!(
                "{:<28} {:<9} {}",
                outcome.name,
                outcome.verdict.label(),
                outcome.detail
            )
        })
        .collect::<Vec<_>>();
    let tally = |verdict: Verdict| {
        outcomes
            .iter()
            .filter(|outcome| outcome.verdict == verdict)
            .count()
    };
    let residue = outcomes
        .iter()
        .filter(|outcome| outcome.verdict.is_residue())
        .count();
    lines.push(format!(
        "{} clone(s): {} synced, {} fresh, {} residue (never stashed, pushed or forced)",
        outcomes.len(),
        tally(Verdict::Synced),
        tally(Verdict::Fresh),
        residue
    ));
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(repo: &Path, args: &[&str]) -> String {
        git(repo, args).unwrap()
    }

    fn commit(repo: &Path, file: &str, body: &str) {
        std::fs::write(repo.join(file), body).unwrap();
        run(repo, &["add", "."]);
        run(repo, &["commit", "-q", "-m", file]);
    }

    /// An origin with one commit on `develop`, and a fresh clone of it.
    fn fixture(root: &Path, name: &str) -> (PathBuf, PathBuf) {
        let origin = root.join(format!("{name}-origin"));
        std::fs::create_dir_all(&origin).unwrap();
        run(&origin, &["init", "-q", "-b", "develop"]);
        run(&origin, &["config", "user.email", "t@t"]);
        run(&origin, &["config", "user.name", "t"]);
        commit(&origin, "Cargo.lock", "v1\n");
        let clones = root.join("ws");
        std::fs::create_dir_all(&clones).unwrap();
        let clone = clones.join(name);
        run(
            root,
            &[
                "clone",
                "-q",
                origin.to_str().unwrap(),
                clone.to_str().unwrap(),
            ],
        );
        run(&clone, &["config", "user.email", "t@t"]);
        run(&clone, &["config", "user.name", "t"]);
        (origin, clone)
    }

    fn head(repo: &Path) -> String {
        run(repo, &["rev-parse", "HEAD"])
    }

    fn set_age(path: &Path, age: Duration) {
        let file = std::fs::File::options().write(true).open(path).unwrap();
        file.set_modified(SystemTime::now() - age).unwrap();
    }

    #[test]
    fn every_class_lands_in_its_bucket_and_state_never_moves() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let now = SystemTime::now();
        let old = Duration::from_secs(10 * 24 * 3600);

        // stale-clean: fast-forwards.
        let (origin, stale) = fixture(root, "stale");
        commit(&origin, "a.txt", "a\n");
        let outcome = sync_clone(&stale, false, now);
        assert_eq!(outcome.verdict, Verdict::Synced, "{outcome:?}");
        assert_eq!(head(&stale), head(&origin));
        assert_eq!(sync_clone(&stale, false, now).verdict, Verdict::Fresh);

        // stale-dirty: a real edit blocks, nothing moves.
        let (origin, dirty) = fixture(root, "dirty");
        commit(&origin, "a.txt", "a\n");
        std::fs::write(dirty.join("Cargo.lock"), "wip\n").unwrap();
        let before = head(&dirty);
        let outcome = sync_clone(&dirty, false, now);
        assert_eq!(outcome.verdict, Verdict::Dirty, "{outcome:?}");
        assert!(outcome.detail.contains("Cargo.lock"), "{}", outcome.detail);
        assert_eq!(head(&dirty), before);
        assert_eq!(
            std::fs::read_to_string(dirty.join("Cargo.lock")).unwrap(),
            "wip\n"
        );

        // stale-lockfile: an old Cargo.lock regen is restored, then synced.
        let (origin, lockfile) = fixture(root, "lockfile");
        commit(&origin, "a.txt", "a\n");
        std::fs::write(lockfile.join("Cargo.lock"), "regen\n").unwrap();
        set_age(&lockfile.join("Cargo.lock"), old);
        let outcome = sync_clone(&lockfile, false, now);
        assert_eq!(outcome.verdict, Verdict::Synced, "{outcome:?}");
        assert!(outcome.detail.contains("restored"), "{}", outcome.detail);
        assert_eq!(head(&lockfile), head(&origin));

        // off-branch-clean: returns to develop and syncs.
        let (origin, off) = fixture(root, "off");
        run(&off, &["checkout", "-q", "-b", "sprint-sync"]);
        commit(&origin, "a.txt", "a\n");
        set_age(&off.join(".git/HEAD"), old);
        let outcome = sync_clone(&off, false, now);
        assert_eq!(outcome.verdict, Verdict::Synced, "{outcome:?}");
        assert_eq!(run(&off, &["symbolic-ref", "--short", "HEAD"]), "develop");
        assert_eq!(head(&off), head(&origin));

        // off-branch-with-unpushed: never moves.
        let (_origin, unpushed) = fixture(root, "unpushed");
        run(&unpushed, &["checkout", "-q", "-b", "wip"]);
        commit(&unpushed, "b.txt", "b\n");
        set_age(&unpushed.join(".git/HEAD"), old);
        let before = head(&unpushed);
        let outcome = sync_clone(&unpushed, false, now);
        assert_eq!(outcome.verdict, Verdict::Unpushed, "{outcome:?}");
        assert_eq!(head(&unpushed), before);
        assert_eq!(run(&unpushed, &["symbolic-ref", "--short", "HEAD"]), "wip");

        // a fresh checkout off-branch is someone's live work: never moves.
        let (_origin, live) = fixture(root, "live");
        run(&live, &["checkout", "-q", "-b", "feature"]);
        let outcome = sync_clone(&live, false, now);
        assert_eq!(outcome.verdict, Verdict::InUse, "{outcome:?}");
        assert_eq!(run(&live, &["symbolic-ref", "--short", "HEAD"]), "feature");
    }

    #[test]
    fn develop_wins_over_an_origin_head_of_main() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let (origin, clone) = fixture(root, "mainhead");
        run(&origin, &["branch", "-q", "-m", "develop", "main"]);
        run(&origin, &["branch", "-q", "develop"]);
        run(&clone, &["fetch", "-q", "--prune"]);
        run(&clone, &["remote", "set-head", "origin", "main"]);
        run(&clone, &["checkout", "-q", "develop"]);
        set_age(&clone.join(".git/HEAD"), Duration::from_secs(24 * 3600));
        let outcome = sync_clone(&clone, false, SystemTime::now());
        assert_eq!(outcome.verdict, Verdict::Fresh, "{outcome:?}");
        assert_eq!(run(&clone, &["symbolic-ref", "--short", "HEAD"]), "develop");
    }

    #[test]
    fn dry_run_changes_nothing_and_worktrees_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let (origin, clone) = fixture(root, "dry");
        commit(&origin, "a.txt", "a\n");
        run(&clone, &["fetch", "-q"]);
        let before = head(&clone);
        let outcome = sync_clone(&clone, true, SystemTime::now());
        assert!(
            outcome.detail.contains("would fast-forward 1"),
            "{outcome:?}"
        );
        assert_eq!(head(&clone), before);

        run(
            &clone,
            &[
                "worktree",
                "add",
                "-q",
                root.join("ws/dry-wt").to_str().unwrap(),
                "-b",
                "t",
            ],
        );
        let clones = workspace_clones(&root.join("ws")).unwrap();
        assert_eq!(clones, vec![clone]);
    }

    #[test]
    fn remote_urls_parse_to_host_and_repo_name() {
        assert_eq!(
            url_host("katopz@100.111.186.76:git/katgpt-rs").as_deref(),
            Some("100.111.186.76")
        );
        assert_eq!(
            url_host("ssh://t@127.0.0.1:1/srv/x").as_deref(),
            Some("127.0.0.1:1")
        );
        assert_eq!(
            url_host("https://github.com/o/r.git").as_deref(),
            Some("github.com")
        );
        assert_eq!(url_host("/Users/k/git/r"), None);
        assert_eq!(url_host("file:///tmp/r"), None);
        assert_eq!(url_host("C:\\git\\r"), None);
        assert_eq!(
            url_repo_name("katopz@100.111.186.76:git/katgpt-rs"),
            Some("katgpt-rs")
        );
        assert_eq!(
            url_repo_name("katopz@192.168.10.1:/Users/k/git/katgpt-rs/"),
            Some("katgpt-rs")
        );
        assert_eq!(url_repo_name("https://github.com/o/r.git"), Some("r"));
    }

    /// Issue 148: origin's host refuses the connect (bmo's dead tailscaled);
    /// a same-repo `bridge` remote serves the fetch into origin's refs, the
    /// dead host is cached so the next clone never dials it, and a bridge
    /// naming a DIFFERENT repo is never used.
    #[test]
    fn unreachable_origin_falls_back_to_a_same_repo_bridge() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let now = SystemTime::now();
        let mut state = FetchState::default();
        let dead = |name: &str| format!("ssh://t@127.0.0.1:1/srv/{name}-origin");

        let (origin, a) = fixture(root, "fa");
        commit(&origin, "a.txt", "a\n");
        run(&a, &["remote", "set-url", "origin", &dead("fa")]);
        run(&a, &["remote", "add", "bridge", origin.to_str().unwrap()]);
        let started = std::time::Instant::now();
        let outcome = sync_clone_with(&a, false, now, &mut state);
        assert_eq!(outcome.verdict, Verdict::Synced, "{outcome:?}");
        assert!(outcome.detail.contains("fetched via bridge"), "{outcome:?}");
        assert_eq!(head(&a), head(&origin));
        assert!(state.unreachable.contains("127.0.0.1:1"), "{state:?}");

        let (origin, b) = fixture(root, "fb");
        commit(&origin, "b.txt", "b\n");
        run(&b, &["remote", "set-url", "origin", &dead("fb")]);
        run(&b, &["remote", "add", "lan", origin.to_str().unwrap()]);
        let outcome = sync_clone_with(&b, false, now, &mut state);
        assert_eq!(outcome.verdict, Verdict::Synced, "{outcome:?}");
        assert!(outcome.detail.contains("fetched via lan"), "{outcome:?}");

        let (other, c) = fixture(root, "fc");
        run(&c, &["remote", "set-url", "origin", &dead("fc")]);
        run(
            &c,
            &[
                "remote",
                "add",
                "bridge",
                other
                    .to_str()
                    .unwrap()
                    .replace("fc-origin", "fa-origin")
                    .as_str(),
            ],
        );
        let outcome = sync_clone_with(&c, false, now, &mut state);
        assert_eq!(outcome.verdict, Verdict::Failed, "{outcome:?}");
        assert!(
            outcome.detail.contains("unreachable earlier this run"),
            "{outcome:?}"
        );
        // Three clones behind one dead host: well under one OS connect timeout.
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn report_lists_residue_first() {
        let outcomes = [
            Outcome {
                name: "a".into(),
                verdict: Verdict::Fresh,
                detail: String::new(),
            },
            Outcome {
                name: "b".into(),
                verdict: Verdict::Dirty,
                detail: "x".into(),
            },
        ];
        let text = report(&outcomes);
        assert!(text.lines().next().unwrap().starts_with("b "), "{text}");
        assert!(text.ends_with("0 synced, 1 fresh, 1 residue (never stashed, pushed or forced)"));
    }
}
