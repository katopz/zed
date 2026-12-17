//! `agent-mail rig branch-check` (issue 086 part B): measure parked branches
//! while their drift is small, so "rebase later" stops failing late.
//!
//! For every unmerged `origin/*` branch idle past the threshold, in every
//! main clone under the workspace root: test-rebase a DETACHED copy of its
//! tip onto `origin/develop` in a throwaway worktree, then run the touched
//! crates' `cargo check` + `cargo test`. The verdict is `CLEAN+GREEN`,
//! `CLEAN+RED`, or `CONFLICT <files>`. Nothing is ever pushed and no branch
//! ref moves: the worktree is detached, and the rebase rewrites only its own
//! HEAD. Verdicts are cached by `(branch sha, develop sha)`, so a repeat run
//! over an unchanged fleet costs fetches and nothing else.
//!
//! Routing is the orchestrator's: the run mails it the verdict table (owner =
//! last committer) — land the green ones, hand the conflicts to their owner
//! while they are small, propose `archive/<branch>` retirement for dead ones.
//!
//! Stand-downs (owner rulings 2026-12-09 + 2026-12-10): a branch whose sprint
//! ticket holds a LIVE `**Claimed:**` lease, and a branch whose tip is younger
//! than 48h, are booked/live work the drift counters cannot see — the alarm
//! class is replaced by an informational STAND-DOWN row so crossings do not
//! refuse work off a stale record.

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Title of the watchdog-queued job; the dedupe key on a rig.
pub const BRANCH_CHECK_JOB_TITLE: &str = "rig branch-check (issue 086)";
/// A branch with no new commit for this long is parked.
pub const DEFAULT_IDLE: Duration = Duration::from_secs(24 * 3600);
const TEST_TIMEOUT: Duration = Duration::from_secs(40 * 60);
/// Past either bound a branch is a retirement candidate, not a landing
/// candidate: a daily test-rebase of a year-old fork branch costs a full
/// build to learn what its age already says.
const ABANDONED_IDLE_HOURS: u64 = 30 * 24;
const ABANDONED_BEHIND: usize = 1000;
/// A tip committed this recently is a live surface regardless of the counters
/// (owner ruling 2026-12-10: shop-chaos-lane read ABANDONED at 27h idle off a
/// yesterday commit — the behind arm fired on an active wip surface).
const FRESH_TIP_HOURS: u64 = 48;
/// Branches parked by a live booking chain the sweep cannot see: the
/// riir-infer issue-1259 chain keeps the i1254 branch pair booked in
/// WHICHEVER clone holds it (owner adjudication 2026-12-09; the branches
/// migrate between riir-infer and riir-infer-core). Listing them as
/// landing/retirement candidates is noise, and an Abandoned verdict here
/// would propose retiring a branch someone is using.
const STAY_PARKED_REPOS: &[&str] = &["riir-infer", "riir-infer-core"];
const STAY_PARKED_BRANCHES: &[&str] = &["i1254-diag", "i1254-p0a-p0b"];

fn is_stay_parked(repo: &str, branch: &str) -> bool {
    STAY_PARKED_REPOS.contains(&repo) && STAY_PARKED_BRANCHES.contains(&branch)
}

/// The fleet claim-lease grammar: `**Claimed:** <session>, <epoch>, expires
/// <ISO-UTC>` on its own line. `2026-12-12T08:52Z` (minutes, no seconds) and
/// full RFC 3339 both parse.
pub(crate) fn parse_expires(token: &str) -> Option<chrono::DateTime<chrono::FixedOffset>> {
    let token = token.trim().trim_matches(['*', '`']);
    chrono::DateTime::parse_from_rfc3339(token)
        .or_else(|_| chrono::DateTime::parse_from_str(token, "%Y-%m-%dT%H:%M%#z"))
        .ok()
        .or_else(|| {
            chrono::NaiveDateTime::parse_from_str(token, "%Y-%m-%dT%H:%M")
                .ok()
                .map(|date| date.and_utc().fixed_offset())
        })
}

/// Live-lease read of one `**Claimed:**` remainder: unexpired → the
/// stand-down reason; unparsable → fail-closed (treated live, named). An
/// expired lease is not live.
fn claim_line_live(rest: &str, now: i64) -> Option<String> {
    let mut fields = rest.trim_start().splitn(3, ',');
    let session = fields.next()?.trim();
    fields.next()?; // the epoch is bookkeeping; the expiry is the authority
    let expiry = fields.next()?.trim();
    let token = expiry
        .strip_prefix("expires")
        .map(str::trim)
        .unwrap_or(expiry)
        .split_whitespace()
        .next()
        .unwrap_or_default();
    match parse_expires(token) {
        Some(expires) if expires.timestamp() > now => Some(format!("{session} until {token}")),
        Some(_) => None,
        None => Some(format!(
            "{session} — unparsable expiry '{token}'; treated live (fail-closed)"
        )),
    }
}

/// The sprint-ticket lease plane (owner ruling 2026-12-10): a parked branch
/// whose sprint id maps to a ticket holding a LIVE `**Claimed:**` line is
/// booked work the drift counter cannot see. Searched: the clone's own
/// `.issues`/`.plans`, then the fleet's `seal-sprints` ticket repo beside the
/// workspace root.
fn live_lease_reason(root: &Path, repo: &Path, branch: &str, now: i64) -> Option<String> {
    let digits: String = branch
        .chars()
        .skip_while(|c| !c.is_ascii_digit())
        .take_while(|c| c.is_ascii_digit())
        .collect();
    let number: u32 = digits.parse().ok()?;
    let mut ticket_dirs = vec![repo.join(".issues"), repo.join(".plans")];
    let sprints = root.join("seal-sprints");
    if sprints != repo {
        ticket_dirs.push(sprints.join(".issues"));
        ticket_dirs.push(sprints.join(".plans"));
    }
    for dir in ticket_dirs {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let file_name = entry.file_name();
            let name = file_name.to_string_lossy();
            if !name.ends_with(".md")
                || !(name.starts_with(&format!("{number}_"))
                    || name.starts_with(&format!("{number:03}_")))
            {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(entry.path()) else {
                continue;
            };
            for line in text.lines() {
                let Some(at) = line.find("**Claimed:**") else {
                    continue;
                };
                if let Some(reason) = claim_line_live(&line[at + "**Claimed:**".len()..], now) {
                    return Some(format!("{name}: {reason}"));
                }
            }
        }
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Verdict {
    CleanGreen,
    CleanRed {
        crates: Vec<String>,
    },
    Conflict {
        files: Vec<String>,
    },
    /// Too old or too far behind to be worth a rebase: propose retirement.
    Abandoned,
    /// Booked or live work the counters cannot see: informational, never an
    /// alarm a crossing should act on.
    StandDown {
        reason: String,
    },
    /// The rebase or the check could not run (not a property of the branch).
    Error {
        detail: String,
    },
}

impl Verdict {
    pub fn label(&self) -> String {
        match self {
            Verdict::CleanGreen => "CLEAN+GREEN".into(),
            Verdict::CleanRed { crates } => format!("CLEAN+RED {}", crates.join(",")),
            Verdict::Conflict { files } => format!("CONFLICT {}", files.join(",")),
            Verdict::Abandoned => "ABANDONED (retire: archive/<branch> tag + remote delete)".into(),
            Verdict::StandDown { reason } => format!("STAND-DOWN {reason}"),
            Verdict::Error { detail } => format!("ERROR {detail}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BranchReport {
    pub repo: String,
    pub branch: String,
    pub branch_sha: String,
    pub develop_sha: String,
    pub idle_hours: u64,
    pub behind: usize,
    pub owner: String,
    pub verdict: Verdict,
}

fn git(repo: &Path, args: &[&str]) -> Result<String> {
    crate::bounded::git(repo, args, crate::bounded::GIT_STEP_DEADLINE)
}

/// Parked branches of one clone: on origin, not merged into
/// `origin/develop`, last commit older than `idle`.
fn parked_branches(repo: &Path, idle: Duration, now: i64) -> Result<Vec<(String, u64)>> {
    let listing = git(
        repo,
        &[
            "for-each-ref",
            "--no-merged=origin/develop",
            "--format=%(refname:strip=3) %(committerdate:unix)",
            "refs/remotes/origin",
        ],
    )?;
    Ok(listing
        .lines()
        .filter_map(|line| {
            let (branch, at) = line.rsplit_once(' ')?;
            let at: i64 = at.parse().ok()?;
            let idle_secs = u64::try_from(now - at).ok()?;
            (branch != "HEAD" && idle_secs >= idle.as_secs())
                .then(|| (branch.to_string(), idle_secs / 3600))
        })
        .collect())
}

/// Package names whose directories contain the changed files: the nearest
/// `Cargo.toml` with a `[package]` table above each file.
fn touched_crates(worktree: &Path, files: &[String]) -> Vec<String> {
    let mut crates = BTreeSet::new();
    for file in files {
        let mut dir = worktree.join(file);
        while dir.pop() && dir.starts_with(worktree) {
            let Ok(manifest) = std::fs::read_to_string(dir.join("Cargo.toml")) else {
                continue;
            };
            if let Some(name) = package_name(&manifest) {
                crates.insert(name);
                break;
            }
        }
    }
    crates.into_iter().collect()
}

fn package_name(manifest: &str) -> Option<String> {
    let mut in_package = false;
    for line in manifest.lines().map(str::trim) {
        if line.starts_with('[') {
            in_package = line == "[package]";
            continue;
        }
        if in_package
            && let Some(value) = line.strip_prefix("name")
            && let Some(value) = value.trim_start().strip_prefix('=')
        {
            return Some(value.trim().trim_matches('"').to_string());
        }
    }
    None
}

/// `cargo check` + `cargo test` for each touched crate; the red ones.
#[allow(clippy::disallowed_methods)]
fn red_crates(worktree: &Path, crates: &[String], target_dir: &Path) -> Result<Vec<String>> {
    let mut red = Vec::new();
    for package in crates {
        for verb in ["check", "test"] {
            let mut child = crate::command("cargo")
                .args([verb, "--quiet", "-p", package])
                .current_dir(worktree)
                .env("CARGO_TARGET_DIR", target_dir)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .with_context(|| format!("cargo {verb} -p {package}"))?;
            let deadline = std::time::Instant::now() + TEST_TIMEOUT;
            let status = loop {
                if let Some(status) = child.try_wait()? {
                    break Some(status);
                }
                if std::time::Instant::now() > deadline {
                    child.kill().ok();
                    child.wait().ok();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(500));
            };
            if !status.is_some_and(|status| status.success()) {
                red.push(package.clone());
                break;
            }
        }
    }
    Ok(red)
}

/// Test-rebases one branch in a throwaway detached worktree.
fn check_branch(repo: &Path, branch: &str, scratch: &Path, target_dir: &Path) -> Verdict {
    let worktree = scratch.join(format!(
        "{}-{}",
        repo.file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default(),
        branch.replace('/', "_")
    ));
    if worktree.exists() {
        git(
            repo,
            &["worktree", "remove", "--force", &worktree.to_string_lossy()],
        )
        .ok();
        std::fs::remove_dir_all(&worktree).ok();
    }
    let worktree_arg = worktree.to_string_lossy().into_owned();
    if let Err(error) = git(
        repo,
        &[
            "worktree",
            "add",
            "--quiet",
            "--detach",
            &worktree_arg,
            &format!("origin/{branch}"),
        ],
    ) {
        return Verdict::Error {
            detail: format!("{error:#}"),
        };
    }
    let verdict = rebase_and_test(&worktree, target_dir);
    git(repo, &["worktree", "remove", "--force", &worktree_arg]).ok();
    std::fs::remove_dir_all(&worktree).ok();
    git(repo, &["worktree", "prune"]).ok();
    verdict
}

fn rebase_and_test(worktree: &Path, target_dir: &Path) -> Verdict {
    let identity = [
        "-c",
        "user.name=branch-check",
        "-c",
        "user.email=branch-check@agent-mail",
    ];
    let mut args = identity.to_vec();
    args.extend(["rebase", "--quiet", "origin/develop"]);
    if git(worktree, &args).is_err() {
        let files = git(worktree, &["diff", "--name-only", "--diff-filter=U"])
            .map(|out| out.lines().map(str::to_string).collect::<Vec<_>>())
            .unwrap_or_default();
        git(worktree, &["rebase", "--abort"]).ok();
        return Verdict::Conflict { files };
    }
    let changed = match git(worktree, &["diff", "--name-only", "origin/develop", "HEAD"]) {
        Ok(out) => out.lines().map(str::to_string).collect::<Vec<_>>(),
        Err(error) => {
            return Verdict::Error {
                detail: format!("{error:#}"),
            };
        }
    };
    let crates = touched_crates(worktree, &changed);
    match red_crates(worktree, &crates, target_dir) {
        Ok(red) if red.is_empty() => Verdict::CleanGreen,
        Ok(crates) => Verdict::CleanRed { crates },
        Err(error) => Verdict::Error {
            detail: format!("{error:#}"),
        },
    }
}

/// Checks every parked branch under `root`. `cache` maps
/// `repo/branch` → the last report; an unchanged `(branch, develop)` pair
/// reuses its verdict. `run_checks == false` measures idle/behind only.
pub fn check_workspace(
    root: &Path,
    state_dir: &Path,
    idle: Duration,
    run_checks: bool,
    cache: &BTreeMap<String, BranchReport>,
) -> Result<Vec<BranchReport>> {
    let now = chrono::Utc::now().timestamp();
    let scratch = state_dir.join("worktrees");
    std::fs::create_dir_all(&scratch)?;
    let mut reports = Vec::new();
    for repo in crate::sync::workspace_clones(root)? {
        let repo_name = repo
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        if git(&repo, &["fetch", "--prune", "--quiet", "origin"]).is_err() {
            continue;
        }
        let Ok(develop_sha) = git(&repo, &["rev-parse", "origin/develop"]) else {
            continue;
        };
        let target_dir = state_dir.join(format!("target-{repo_name}"));
        for (branch, idle_hours) in parked_branches(&repo, idle, now)? {
            if is_stay_parked(&repo_name, &branch) {
                continue;
            }
            let remote = format!("origin/{branch}");
            let branch_sha = git(&repo, &["rev-parse", &remote])?;
            let behind = git(
                &repo,
                &["rev-list", "--count", &format!("{remote}..origin/develop")],
            )
            .ok()
            .and_then(|count| count.parse().ok())
            .unwrap_or(0);
            let owner =
                git(&repo, &["log", "-1", "--format=%an <%ae>", &remote]).unwrap_or_default();
            let key = format!("{repo_name}/{branch}");
            // Live lease + fresh-tip stand-downs are recomputed every run:
            // both are time-sensitive, so neither may ride the sha cache.
            let lease = live_lease_reason(root, &repo, &branch, now);
            let fresh_tip = idle_hours < FRESH_TIP_HOURS;
            let cached = cache.get(&key).filter(|report| {
                report.branch_sha == branch_sha
                    && report.develop_sha == develop_sha
                    && !matches!(
                        report.verdict,
                        Verdict::Error { .. } | Verdict::StandDown { .. }
                    )
            });
            let abandoned = idle_hours >= ABANDONED_IDLE_HOURS || behind >= ABANDONED_BEHIND;
            let verdict = if let Some(reason) = lease {
                Verdict::StandDown { reason }
            } else if fresh_tip {
                match cached.map(|report| &report.verdict) {
                    Some(Verdict::CleanGreen) => Verdict::CleanGreen,
                    _ => Verdict::StandDown {
                        reason: format!(
                            "tip {idle_hours}h old (<{FRESH_TIP_HOURS}h — live surface)"
                        ),
                    },
                }
            } else {
                match (cached, run_checks) {
                    _ if abandoned => Verdict::Abandoned,
                    (Some(report), _) => report.verdict.clone(),
                    (None, true) => check_branch(&repo, &branch, &scratch, &target_dir),
                    (None, false) => Verdict::Error {
                        detail: "not checked (--no-test)".into(),
                    },
                }
            };
            reports.push(BranchReport {
                repo: repo_name.clone(),
                branch,
                branch_sha,
                develop_sha: develop_sha.clone(),
                idle_hours,
                behind,
                owner,
                verdict,
            });
        }
    }
    Ok(reports)
}

/// The verdict table, green first (those just need landing).
pub fn report(reports: &[BranchReport]) -> String {
    let mut ordered = reports.iter().collect::<Vec<_>>();
    ordered.sort_by_key(|report| match report.verdict {
        Verdict::CleanGreen => 0,
        Verdict::Conflict { .. } => 1,
        Verdict::CleanRed { .. } => 2,
        Verdict::Error { .. } => 3,
        Verdict::Abandoned => 4,
        Verdict::StandDown { .. } => 5,
    });
    let mut lines = ordered
        .iter()
        .map(|report| {
            format!(
                "{}@{} — {} · idle {}h · {} behind develop · owner {}",
                report.repo,
                report.branch,
                report.verdict.label(),
                report.idle_hours,
                report.behind,
                report.owner
            )
        })
        .collect::<Vec<_>>();
    let stand_downs = reports
        .iter()
        .filter(|report| matches!(report.verdict, Verdict::StandDown { .. }))
        .count();
    lines.push(if stand_downs > 0 {
        format!(
            "{} parked branch(es) measured, {} stand-down (live lease or fresh tip); nothing was pushed and no branch ref moved",
            reports.len(),
            stand_downs
        )
    } else {
        format!(
            "{} parked branch(es) measured; nothing was pushed and no branch ref moved",
            reports.len()
        )
    });
    lines.join("\n")
}

pub fn state_dir(mailroom: &crate::Mailroom) -> PathBuf {
    mailroom.home().join("branch-upkeep")
}

pub fn load_cache(state_dir: &Path) -> BTreeMap<String, BranchReport> {
    std::fs::read(state_dir.join("last.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Vec<BranchReport>>(&bytes).ok())
        .unwrap_or_default()
        .into_iter()
        .map(|report| (format!("{}/{}", report.repo, report.branch), report))
        .collect()
}

pub fn save(state_dir: &Path, reports: &[BranchReport]) -> Result<()> {
    std::fs::create_dir_all(state_dir)?;
    std::fs::write(
        state_dir.join("last.json"),
        serde_json::to_vec_pretty(reports)?,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(repo: &Path, args: &[&str]) -> String {
        git(repo, args).unwrap()
    }

    #[allow(clippy::disallowed_methods)]
    fn commit(repo: &Path, file: &str, body: &str, days_ago: i64) {
        std::fs::write(repo.join(file), body).unwrap();
        run(repo, &["add", "."]);
        let date = (chrono::Utc::now() - chrono::Duration::days(days_ago)).to_rfc3339();
        let output = crate::command("git")
            .args(["commit", "-q", "-m", file])
            .env("GIT_COMMITTER_DATE", &date)
            .env("GIT_AUTHOR_DATE", &date)
            .current_dir(repo)
            .output()
            .unwrap();
        assert!(output.status.success());
    }

    #[test]
    fn three_parked_branches_get_three_verdicts_and_never_move() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let origin = root.join("origin");
        std::fs::create_dir_all(origin.join("crates/ok/src")).unwrap();
        std::fs::create_dir_all(origin.join("crates/bad/src")).unwrap();
        run(&origin, &["init", "-q", "-b", "develop"]);
        run(&origin, &["config", "user.email", "t@t"]);
        run(&origin, &["config", "user.name", "t"]);
        std::fs::write(
            origin.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/ok\", \"crates/bad\"]\nresolver = \"2\"\n",
        )
        .unwrap();
        for name in ["ok", "bad"] {
            std::fs::write(
                origin.join(format!("crates/{name}/Cargo.toml")),
                format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
            )
            .unwrap();
            std::fs::write(
                origin.join(format!("crates/{name}/src/lib.rs")),
                "pub fn f() {}\n",
            )
            .unwrap();
        }
        commit(&origin, "shared.txt", "base\n", 5);

        run(&origin, &["checkout", "-q", "-b", "clean"]);
        commit(
            &origin,
            "crates/ok/src/lib.rs",
            "pub fn f() {}\npub fn g() {}\n",
            3,
        );
        run(&origin, &["checkout", "-q", "develop"]);
        run(&origin, &["checkout", "-q", "-b", "red"]);
        commit(
            &origin,
            "crates/bad/src/lib.rs",
            "#[test]\nfn fails() { assert!(false) }\n",
            3,
        );
        run(&origin, &["checkout", "-q", "develop"]);
        run(&origin, &["checkout", "-q", "-b", "conflict"]);
        commit(&origin, "shared.txt", "theirs\n", 3);
        run(&origin, &["checkout", "-q", "develop"]);
        commit(&origin, "shared.txt", "ours\n", 2);
        run(&origin, &["checkout", "-q", "-b", "ancient"]);
        commit(&origin, "ancient.txt", "old\n", 45);
        run(&origin, &["checkout", "-q", "develop"]);
        run(&origin, &["checkout", "-q", "-b", "fresh"]);
        commit(&origin, "fresh.txt", "new\n", 0);
        run(&origin, &["checkout", "-q", "develop"]);

        let workspace = root.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        run(
            root,
            &[
                "clone",
                "-q",
                origin.to_str().unwrap(),
                workspace.join("repo").to_str().unwrap(),
            ],
        );
        let tips = |name: &str| run(&origin, &["rev-parse", name]);
        let before = ["clean", "red", "conflict"].map(tips);

        let state = root.join("state");
        let reports =
            check_workspace(&workspace, &state, DEFAULT_IDLE, true, &BTreeMap::new()).unwrap();
        let verdict = |branch: &str| {
            reports
                .iter()
                .find(|report| report.branch == branch)
                .map(|report| report.verdict.clone())
        };
        assert_eq!(verdict("clean"), Some(Verdict::CleanGreen), "{reports:#?}");
        assert_eq!(
            verdict("red"),
            Some(Verdict::CleanRed {
                crates: vec!["bad".into()]
            })
        );
        assert_eq!(
            verdict("conflict"),
            Some(Verdict::Conflict {
                files: vec!["shared.txt".into()]
            })
        );
        assert_eq!(
            verdict("fresh"),
            None,
            "a branch with a commit today is not parked"
        );
        assert_eq!(verdict("ancient"), Some(Verdict::Abandoned));
        assert_eq!(["clean", "red", "conflict"].map(tips), before);
        let clone = workspace.join("repo");
        assert_eq!(
            run(&clone, &["worktree", "list", "--porcelain"])
                .lines()
                .filter(|line| line.starts_with("worktree "))
                .count(),
            1,
            "every throwaway worktree is removed"
        );

        // A repeat over unchanged shas reuses the cached verdicts.
        let cache = reports
            .iter()
            .map(|report| (format!("{}/{}", report.repo, report.branch), report.clone()))
            .collect();
        let again = check_workspace(&workspace, &state, DEFAULT_IDLE, false, &cache).unwrap();
        assert_eq!(again, reports);
    }

    #[test]
    fn stay_parked_branches_are_hidden_in_whichever_clone_holds_them() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let origin = root.join("origin");
        std::fs::create_dir_all(&origin).unwrap();
        run(&origin, &["init", "-q", "-b", "develop"]);
        run(&origin, &["config", "user.email", "t@t"]);
        run(&origin, &["config", "user.name", "t"]);
        commit(&origin, "base.txt", "base\n", 5);
        for (branch, file) in [("i1254-diag", "diag.txt"), ("i1254-p0a-p0b", "p0.txt")] {
            run(&origin, &["checkout", "-q", "-b", branch]);
            commit(&origin, file, "body\n", 3);
            run(&origin, &["checkout", "-q", "develop"]);
        }

        let workspace = root.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        for name in ["plain", "riir-infer"] {
            run(
                root,
                &[
                    "clone",
                    "-q",
                    origin.to_str().unwrap(),
                    workspace.join(name).to_str().unwrap(),
                ],
            );
        }

        let reports = check_workspace(
            &workspace,
            &root.join("state"),
            DEFAULT_IDLE,
            false,
            &BTreeMap::new(),
        )
        .unwrap();
        let listed = |repo: &str, branch: &str| {
            reports
                .iter()
                .any(|report| report.repo == repo && report.branch == branch)
        };
        for branch in ["i1254-diag", "i1254-p0a-p0b"] {
            assert!(
                !listed("riir-infer", branch),
                "stay-parked is excluded in whichever clone holds it: {reports:#?}"
            );
            assert!(
                listed("plain", branch),
                "the exclusion is repo-scoped, not global: {reports:#?}"
            );
        }
    }

    #[test]
    fn live_leases_and_fresh_tips_stand_the_alarm_down() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let origin = root.join("origin");
        std::fs::create_dir_all(&origin).unwrap();
        run(&origin, &["init", "-q", "-b", "develop"]);
        run(&origin, &["config", "user.email", "t@t"]);
        run(&origin, &["config", "user.name", "t"]);
        commit(&origin, "base.txt", "base\n", 10);
        for (branch, file, days) in [
            ("s167", "a.txt", 3),
            ("s168", "b.txt", 1),
            ("s169", "c.txt", 3),
            ("s170", "d.txt", 3),
        ] {
            run(&origin, &["checkout", "-q", "-b", branch]);
            commit(&origin, file, "body\n", days);
            run(&origin, &["checkout", "-q", "develop"]);
        }

        let workspace = root.join("ws");
        let tickets = workspace.join("seal-sprints").join(".issues");
        std::fs::create_dir_all(&tickets).unwrap();
        let now = chrono::Utc::now().timestamp();
        let stamp = |offset_secs: i64| {
            chrono::DateTime::from_timestamp(now + offset_secs, 0)
                .unwrap()
                .format("%Y-%m-%dT%H:%MZ")
                .to_string()
        };
        std::fs::write(
            tickets.join("167_sprint.md"),
            format!(
                "**Status:** open\n**Claimed:** katgpt-rs-14@amo, 1796892746, expires {}\n",
                stamp(48 * 3600)
            ),
        )
        .unwrap();
        std::fs::write(
            tickets.join("170_sprint.md"),
            format!(
                "**Status:** open\n**Claimed:** gone@amo, 1796892746, expires {}\n",
                stamp(-3600)
            ),
        )
        .unwrap();

        run(
            root,
            &[
                "clone",
                "-q",
                origin.to_str().unwrap(),
                workspace.join("plain").to_str().unwrap(),
            ],
        );

        let reports = check_workspace(
            &workspace,
            &root.join("state"),
            DEFAULT_IDLE,
            false,
            &BTreeMap::new(),
        )
        .unwrap();
        let verdict = |branch: &str| {
            reports
                .iter()
                .find(|report| report.branch == branch)
                .map(|report| report.verdict.clone())
        };
        let leased = verdict("s167");
        assert!(
            matches!(&leased, Some(Verdict::StandDown { reason })
                if reason.contains("167_sprint.md") && reason.contains("katgpt-rs-14@amo")),
            "{leased:?}"
        );
        let fresh = verdict("s168");
        assert!(
            matches!(&fresh, Some(Verdict::StandDown { reason }) if reason.contains("live surface")),
            "{fresh:?}"
        );
        assert_eq!(
            verdict("s169"),
            Some(Verdict::Error {
                detail: "not checked (--no-test)".into()
            }),
            "no ticket, old tip: the ordinary path"
        );
        assert_eq!(
            verdict("s170"),
            Some(Verdict::Error {
                detail: "not checked (--no-test)".into()
            }),
            "an expired lease is not live"
        );
    }

    #[test]
    fn package_names_come_from_the_package_table_only() {
        let manifest =
            "[workspace]\nname = \"no\"\n[package]\nname = \"seal-view\"\nversion = \"1\"\n";
        assert_eq!(package_name(manifest).as_deref(), Some("seal-view"));
        assert_eq!(package_name("[workspace]\nmembers = []\n"), None);
    }
}
