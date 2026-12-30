//! Fully-declared sibling pairs for a job worktree (issue 095).
//!
//! A `--worktree repo@sha` job resolves `../<sibling>` path deps against the
//! LIVE sibling checkouts (issue 087) — fine for one repo, a lie for a gate:
//! the build silently depends on whatever dirty tree happens to sit there.
//! `--mirror lib@sha2,render@sha3` pins every sibling too: the primary and
//! each declared sibling are worktree-added under ONE per-job root as
//! `<root>/<repo>`, so `../lib` from `<root>/app` lands on the mirrored `lib`,
//! and a path dep that leaves the root fails the job instead of escaping to a
//! live checkout.
//!
//! Everything here is pure (no `Mailroom`, no I/O) so the refusals, the
//! identity, and the isolation guarantee are unit-testable; [`crate::jobs`]
//! owns the git worktree adds, the rollback, and the SSH probe.
//!
//! Two layers guard a mirror: [`undeclared_path_dep`] refuses what the
//! primary's OWN manifest names, and [`missing_mirror_names`] (issue 160)
//! walks every staged manifest — roots, workspace members, path-dep
//! targets — so a transitive sibling refuses at setup with the whole list,
//! before the job's preflight or command can burn a rig window.

use anyhow::{Context as _, Result, anyhow};
use std::path::{Component, Path, PathBuf};

/// Siblings a mirror may declare before `--allow-big-mirror` is required.
/// Each is a checkout-sized clone; the cap keeps a typo from queueing a
/// fleet-wide disk fill.
pub const MAX_SIBLINGS: usize = 8;

/// Where a rig keeps its clones — the root the resolvability probe asks about
/// on the target box (its `$HOME`, not this one's).
pub const REMOTE_GIT_ROOT: &str = "$HOME/git";

/// One `repo@sha` of a `--worktree` / `--mirror` list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub repo: String,
    pub sha: String,
}

impl Target {
    pub fn parse(spec: &str) -> Result<Self> {
        let (repo, sha) = spec
            .split_once('@')
            .ok_or_else(|| anyhow!("{spec:?} is not repo@sha"))?;
        let repo = crate::validate_name(repo)?;
        anyhow::ensure!(
            is_valid_revision(sha),
            "invalid revision {sha:?} in {spec:?}: use [A-Za-z0-9._/-]"
        );
        Ok(Self {
            repo: repo.to_string(),
            sha: sha.to_string(),
        })
    }
}

impl std::fmt::Display for Target {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}@{}", self.repo, self.sha)
    }
}

/// The revision charset `jobs::worktree::prepare_worktree_under` accepts — one guard
/// for every path that names a revision, so the probe refuses what the add
/// would refuse.
pub fn is_valid_revision(revision: &str) -> bool {
    !revision.is_empty()
        && revision
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'/'))
}

/// Parses a `--mirror` list (`lib@sha2,render@sha3`) in declared order — the
/// log and the rollback follow what the user typed.
pub fn parse(mirror: &str) -> Result<Vec<Target>> {
    let mut siblings = Vec::new();
    for entry in mirror.split(',') {
        let entry = entry.trim();
        anyhow::ensure!(!entry.is_empty(), "--mirror has an empty entry");
        siblings.push(Target::parse(entry).context("--mirror")?);
    }
    anyhow::ensure!(!siblings.is_empty(), "--mirror needs repo@sha");
    Ok(siblings)
}

/// The submit-side refusals (issue 095's condition 4): a malformed entry, a
/// duplicate sibling, the primary listed as its own sibling, and — unless
/// `allow_big` — more than [`MAX_SIBLINGS`] siblings. Everything names the
/// offending entry; nothing here touches the rig.
pub fn validate(worktree: Option<&str>, mirror: &str, allow_big: bool) -> Result<Vec<Target>> {
    let primary = worktree.context("--mirror needs --worktree repo@sha")?;
    let primary = Target::parse(primary).context("--worktree")?;
    let siblings = parse(mirror)?;
    let mut seen: Vec<&str> = Vec::new();
    for sibling in &siblings {
        anyhow::ensure!(
            !seen.contains(&sibling.repo.as_str()),
            "duplicate mirror sibling {}",
            sibling.repo
        );
        seen.push(&sibling.repo);
        anyhow::ensure!(
            sibling.repo != primary.repo,
            "mirror sibling {} is the primary repo — drop it from --mirror",
            sibling.repo
        );
    }
    anyhow::ensure!(
        allow_big || siblings.len() <= MAX_SIBLINGS,
        "--mirror lists {} siblings; the cap is {MAX_SIBLINGS} — pass --allow-big-mirror to override",
        siblings.len()
    );
    Ok(siblings)
}

/// The mirror set as the key referee sees it (condition 6). Only the mirror
/// is folded in: a job without one keeps the key it was given, byte for byte,
/// so records claimed by pre-095 builds still match.
///
/// The set is hashed rather than spelled out: the referee files a key under
/// a file name that rewrites every non-`[A-Za-z0-9.-]` byte, so a spelled-out
/// `lib@fea/ture` and `lib@fea_ture` would collapse onto the same record and
/// share a run — exactly what this exists to prevent.
pub fn referee_suffix(mirror: &str) -> Result<String> {
    let mut canonical: Vec<String> = parse(mirror)?
        .into_iter()
        .map(|target| target.to_string())
        .collect();
    canonical.sort();
    let digest = blake3::hash(canonical.join("|").as_bytes()).to_hex();
    Ok(format!("|mirror:{}", &digest[..MIRROR_DIGEST_CHARS]))
}

/// Hex digits kept from the mirror digest: 64 bits, and short enough that the
/// referee's 120-char file-name cap never clips it off a realistic key.
const MIRROR_DIGEST_CHARS: usize = 16;

/// Every `repo@sha` a job needs on its rig, primary first.
pub fn resolve_targets(worktree: &str, mirror: Option<&str>) -> Result<Vec<Target>> {
    let primary = Target::parse(worktree)?;
    let siblings = match mirror {
        Some(mirror) => parse(mirror)?,
        None => Vec::new(),
    };
    Ok(std::iter::once(primary).chain(siblings).collect())
}

/// Ends the resolvability probe's output; always printed, so the transport
/// succeeds and the verdict is carried by the lines before it.
pub const PROBE_END: &str = "WT-END";
const PROBE_OK: &str = "WT-OK ";

/// ONE POSIX shell command asking whether `<git_root>/<repo>` holds each
/// target's revision — the whole list in a single probe, not one per repo
/// (condition 3). Every name and revision is re-validated here (this string
/// runs on another machine) and then quoted; the two quoting forms must not
/// be mixed — a single quote is LITERAL inside double quotes, which is how
/// `d="$HOME/git/'app'"` would point at a directory that never exists. So
/// the root is a double-quoted expression and each validated value is a
/// single-quoted bare word. The marker line always prints, and one status
/// line per target precedes it so a refusal can name the sibling that failed.
///
/// `git_root` is a shell expression (`$HOME/git`) evaluated on the TARGET.
/// The Windows login shell (PowerShell 5.1) cannot parse this form — see
/// [`probe_command_windows`].
pub fn probe_command(targets: &[Target], git_root: &str) -> Result<String> {
    anyhow::ensure!(!targets.is_empty(), "nothing to probe");
    let mut command = String::new();
    for target in targets {
        let checked = Target::parse(&target.to_string())?;
        let repo = shell_quote(&checked.repo);
        let sha = shell_quote(&checked.sha);
        command.push_str(&format!(
            "d=\"{git_root}\"/{repo}; if [ -d \"$d\" ] && git -C \"$d\" cat-file -e {sha} 2>/dev/null; then printf '{PROBE_OK}%s\\n' {repo}; else printf 'WT-MISSING %s\\n' {repo}; fi; "
        ));
    }
    command.push_str(&format!("printf '{PROBE_END}\\n'"));
    Ok(command)
}

/// Which shell parses the probe string where it RUNS. The remote probe leg
/// learns this from the target rig's status probe (`os: windows`); the local
/// lane reads the platform this binary runs on (issue 1278: a POSIX-probe
/// string sent to a Windows rig dies in its login shell before the probe
/// runs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeShell {
    /// POSIX sh — the historical form ([`probe_command`]).
    Posix,
    /// Windows PowerShell 5.1 — the fleet's configured Windows ssh login
    /// shell ([`probe_command_windows`]).
    WindowsPowerShell,
}

impl ProbeShell {
    /// The probe shell for a rig's reported `os` (the status probe's field).
    /// Anything unknown reads POSIX — the historical behavior, never a
    /// refusal.
    pub fn for_rig_os(os: &str) -> Self {
        if os.eq_ignore_ascii_case("windows") {
            Self::WindowsPowerShell
        } else {
            Self::Posix
        }
    }
}

/// The probe in PowerShell 5.1 form: the same validated targets, the same
/// quoting guards (a single-quoted PowerShell string is literal, exactly as
/// in POSIX) and the same line contract — one `WT-OK <repo>` per resolved
/// target, `WT-MISSING <repo>` otherwise, `WT-END` always — spelled without
/// the constructs PowerShell 5.1 cannot parse (`&&`, `[ … ]`, `if [`).
/// `$LASTEXITCODE` is the native command's exit status; a bare `if (git …)`
/// would test OUTPUT truthiness, which a quiet `cat-file -e` never gives.
pub fn probe_command_windows(targets: &[Target], git_root: &str) -> Result<String> {
    anyhow::ensure!(!targets.is_empty(), "nothing to probe");
    let mut command = String::new();
    for target in targets {
        let checked = Target::parse(&target.to_string())?;
        let repo = ps_quote(&checked.repo);
        let sha = ps_quote(&checked.sha);
        let ok = ps_quote(&format!("{PROBE_OK}{}", checked.repo));
        let missing = ps_quote(&format!("WT-MISSING {}", checked.repo));
        command.push_str(&format!(
            "$d = \"{git_root}/\" + {repo}; if (Test-Path -LiteralPath $d) {{ git -C $d cat-file -e {sha} 2>$null; if ($LASTEXITCODE -eq 0) {{ Write-Output {ok} }} else {{ Write-Output {missing} }} }} else {{ Write-Output {missing} }}; "
        ));
    }
    command.push_str(&format!("Write-Output {}", ps_quote(PROBE_END)));
    Ok(command)
}

/// [`probe_command`] or [`probe_command_windows`] by the shell that will
/// parse the string (issue 1278).
pub fn probe_command_for(shell: ProbeShell, targets: &[Target], git_root: &str) -> Result<String> {
    match shell {
        ProbeShell::Posix => probe_command(targets, git_root),
        ProbeShell::WindowsPowerShell => probe_command_windows(targets, git_root),
    }
}

/// Single-quotes `value` for a POSIX shell. The charset guards make the
/// escape branch unreachable today; it stays so the helper is correct for any
/// input rather than only for validated ones.
fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Single-quotes `value` for PowerShell — a literal string, with the quote
/// doubled to escape. Same guard shape as [`shell_quote`].
fn ps_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// Reads the probe's status lines: `Ok` when every target reported `WT-OK`,
/// else an error naming each target the rig cannot resolve. A rig that
/// printed the marker but no status line for a target is treated as missing
/// it — never as resolving it.
pub fn probe_verdict(lines: &[String], targets: &[Target], rig: &str) -> Result<()> {
    // The WHOLE line must be `WT-OK <repo>`: a prefix match would let a
    // `WT-OK lib-extra` line vouch for `lib`.
    let unresolved: Vec<String> = targets
        .iter()
        .filter(|target| !lines.contains(&format!("{PROBE_OK}{}", target.repo)))
        .map(|target| target.to_string())
        .collect();
    anyhow::ensure!(
        unresolved.is_empty(),
        "rig {rig} cannot resolve {} (repo or sha missing)",
        unresolved.join(", ")
    );
    Ok(())
}

/// Lexically normalizes `path` (folds `..` and `.`) without touching the
/// filesystem — the check must not depend on what exists, or an undeclared
/// sibling that happens to be checked out would pass it. A leading `..` that
/// climbs above the input's root is KEPT: dropping it would turn
/// `../../live` into a plausible sibling name.
pub fn normalize(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => match normalized.components().next_back() {
                Some(Component::Normal(_)) => {
                    normalized.pop();
                }
                _ => normalized.push(".."),
            },
            Component::CurDir => {}
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

/// Stands in for the primary's directory (`<root>/<repo>`) while an entry is
/// resolved: what is left of it says where the entry landed.
const PRIMARY_ANCHOR: &str = "<primary>";

/// Where a manifest `path` entry points, relative to the mirror layout.
#[derive(Debug, PartialEq, Eq)]
pub enum PathDep {
    /// Inside the primary repo (`crates/x`, `.`, `../app/crates/x`).
    WithinPrimary,
    /// `<root>/<name>`: a sibling directory in the mirror.
    Sibling(String),
    /// Past the root, to a live checkout (`../../lib`) or an absolute path,
    /// naming the repo it reaches: the first hop past the root, or the last
    /// component of an absolute path.
    Outside(String),
}

/// Classifies one manifest `path` literal, resolved against the primary's
/// directory `<root>/<repo>`. The sentinel-anchored form of
/// [`classify_path_dep_under`].
pub fn classify_path_dep(entry: &str) -> PathDep {
    classify_path_dep_under(PRIMARY_ANCHOR, entry, PRIMARY_ANCHOR)
}

/// [`classify_path_dep`] resolved against `anchor` — the manifest-owning
/// directory relative to the mirror root (`app` for the primary's own
/// manifest, `app/crates/x` for a workspace member's, `lib` for a
/// sibling's). A resolution whose first component is `primary` stays inside
/// the primary tree; one that survives a leading `..` leaves the root for
/// good; any other first component names the repo it lands on.
pub fn classify_path_dep_under(anchor: &str, entry: &str, primary: &str) -> PathDep {
    if Path::new(entry).is_absolute() {
        return PathDep::Outside(component_name(entry).unwrap_or_else(|| entry.to_string()));
    }
    let resolved = normalize(&Path::new(anchor).join(entry));
    let first = resolved
        .components()
        .next()
        .map(|component| component.as_os_str().to_string_lossy().into_owned());
    match first.as_deref() {
        Some(name) if name == primary => PathDep::WithinPrimary,
        // `..` survived: the entry climbed past the root. Whatever follows the
        // whole climb is the repo it was aiming at.
        Some("..") => PathDep::Outside(
            resolved
                .components()
                .find_map(|component| match component {
                    Component::Normal(name) => Some(name.to_string_lossy().into_owned()),
                    _ => None,
                })
                .unwrap_or_else(|| entry.to_string()),
        ),
        None => PathDep::WithinPrimary,
        Some(name) => PathDep::Sibling(name.to_string()),
    }
}

/// The last normal component of `path` (`/abs/lib` -> `lib`).
fn component_name(path: &str) -> Option<String> {
    Path::new(path)
        .components()
        .rev()
        .find_map(|component| match component {
            Component::Normal(name) => Some(name.to_string_lossy().into_owned()),
            _ => None,
        })
}

/// The isolation guarantee (condition 2): the primary's manifest is scanned
/// as plain text for `path = "..."` literals, and every one must resolve
/// inside the mirror — to the primary itself or to a declared sibling. A path
/// that leaves the root reaches a live checkout; one that names an unlisted
/// directory in the root has nothing behind it. Either way it is undeclared,
/// and the first offender's sibling name is returned.
///
/// Limits, on purpose (std-only, no TOML crate): the scan is line-based and
/// key-name-based, and TABLE-SCOPED to the dependency families — a `path`
/// key under `[[bench]]`/`[[bin]]`/`[[test]]`/`[[example]]`/`[lib]`/
/// `[package]` (or any non-dep table) names a source file cargo reads at
/// build time, never a cross-tree dep, and is not seen. Within a dep table
/// it sees a `path = "…"` key that starts a line or follows `{` / `,` —
/// inline tables and `[patch]` rows alike — but it is not a parser: a key
/// split across lines, a multi-line `'''` string, or escaped quotes is not seen. A manifest beyond
/// this one — a sibling's own, or a workspace member's — is
/// [`missing_mirror_names`]'s walk, run right after this check at setup
/// (issue 160).
pub fn undeclared_path_dep(manifest: &str, primary: &str, siblings: &[Target]) -> Option<String> {
    path_entries(manifest)
        .into_iter()
        .find_map(|entry| match classify_path_dep(&entry) {
            PathDep::WithinPrimary => None,
            // `../app/...` is the primary reaching into itself.
            PathDep::Sibling(name) if name == primary => None,
            PathDep::Sibling(name) => {
                let declared = siblings.iter().any(|sibling| sibling.repo == name);
                (!declared).then_some(name)
            }
            // Past the root always: `../../lib` aims at the LIVE lib, not the
            // mirrored one, so a declared sibling of that name does not cover it.
            PathDep::Outside(name) => Some(name),
        })
}

/// Every `path = "…"` string literal of a DEPENDENCY table in `manifest`,
/// in file order. A whole comment line is skipped; a trailing comment
/// after a value is not parsed.
///
/// Table-scoped (the measured false positive behind it: riir-gpu's
/// `[[bench]] path = "benches/bench_283_spectral_adaptive.rs"` — a
/// target-section `path` names a SOURCE FILE cargo reads at build time,
/// never a cross-tree dep; the unscoped scan fed it to the closure walk,
/// which queued it as a manifest anchor and refused a rig job at setup).
/// A line that is a table header (`[table]`, `[[table]]`,
/// `[target.'cfg'.table]`) re-scopes the scan; entries are collected only
/// under the dependency families — `dependencies`, `dev-dependencies`,
/// `build-dependencies`, `patch.*`, and `workspace.dependencies` (the
/// shared table's path rows resolve within the tree, so the walk treats
/// them as within-primary anchors) — never under
/// `[[bench]]`/`[[bin]]`/`[[test]]`/`[[example]]`/`[lib]`/`[package]` or
/// anything else. A `path` key before the first header (invalid TOML for
/// cargo) is not seen.
fn path_entries(manifest: &str) -> Vec<String> {
    let mut entries = Vec::new();
    let mut section = String::new();
    for line in manifest.lines() {
        let mut rest = line.trim_start();
        if rest.starts_with('#') {
            continue;
        }
        if rest.starts_with('[') {
            section = table_path(rest);
            continue;
        }
        if !is_dependency_section(&section) {
            continue;
        }
        while let Some(after) = split_key_after(rest, "path")
            && let Some(entry) = quoted(after.trim_start_matches([' ', '\t']))
        {
            entries.push(entry);
            rest = after;
        }
    }
    entries
}

/// The dotted table path of a header line — `[ workspace . dependencies ]`,
/// `[[patch.crates-io]]`, `[target.'cfg(unix)'.dependencies]` →
/// `target.'cfg(unix)'.dependencies` (the quoted cfg stays as spelled; the
/// dependency family is matched by the LAST segment). A non-header line
/// yields `""`.
fn table_path(header: &str) -> String {
    let Some(body) = header.strip_prefix('[') else {
        return String::new();
    };
    let body = body.strip_prefix('[').unwrap_or(body);
    let Some(end) = body.rfind(']') else {
        return String::new();
    };
    // A `[[table]]` header carries two closing brackets; trim whatever the
    // opening side spent.
    body[..end].trim_end_matches(']').trim().to_string()
}

/// Whether `section` names a table whose `path` keys are dependency path
/// deps: the three dependency families (which sit FIRST in the dotted
/// spellings — `[dependencies.foo]` — and LAST in
/// `[target.'cfg'.dependencies]` / `[workspace.dependencies]`), and the
/// `[patch.*]` tables. `[workspace.dependencies]`'s path rows resolve
/// within the tree; the walk handles them as within-primary anchors.
fn is_dependency_section(section: &str) -> bool {
    const FAMILIES: [&str; 3] = ["dependencies", "dev-dependencies", "build-dependencies"];
    // A family sits FIRST in `[dependencies.foo]` (the dep name follows)
    // and LAST in `[target.'cfg'.dependencies]` / `[workspace.dependencies]`
    // (the table the section filters rides before it).
    let family_first = FAMILIES.iter().any(|family| {
        section == *family
            || section
                .strip_prefix(*family)
                .is_some_and(|rest| rest.starts_with('.'))
    });
    let family_last = FAMILIES
        .iter()
        .any(|family| section.rsplit('.').next() == Some(*family));
    family_first || family_last || section == "patch" || section.starts_with("patch.")
}

/// Splits `rest` at the next `key` — one preceded by nothing, whitespace,
/// `{`, or `,`, so `some_path` and `foo.path` are other keys — returning the
/// text after its `=`.
fn split_key_after<'a>(rest: &'a str, key: &str) -> Option<&'a str> {
    let mut search = 0;
    while let Some(offset) = rest[search..].find(key) {
        let at = search + offset;
        let boundary_ok = match rest[..at].chars().next_back() {
            None | Some(' ') | Some('\t') | Some('{') | Some(',') => true,
            Some(_) => false,
        };
        let after = &rest[at + key.len()..];
        let trimmed = after.trim_start_matches([' ', '\t']);
        if boundary_ok && let Some(after_equals) = trimmed.strip_prefix('=') {
            return Some(after_equals);
        }
        search = at + key.len();
    }
    None
}

/// The body of the `"…"` starting at the head of `text`, honoring `\"`,
/// with the text after its closing quote.
fn quoted_and_rest(text: &str) -> Option<(String, &str)> {
    let body = text.strip_prefix('"')?;
    let mut out = String::new();
    let mut chars = body.char_indices();
    while let Some((at, character)) = chars.next() {
        match character {
            '"' => return Some((out, &body[at + 1..])),
            '\\' => {
                if let Some((_, escaped)) = chars.next() {
                    out.push(escaped);
                }
            }
            _ => out.push(character),
        }
    }
    None
}

/// The body of the `"…"` starting at the head of `text`, honoring `\"`.
fn quoted(text: &str) -> Option<String> {
    quoted_and_rest(text).map(|(body, _)| body)
}

/// One entry of a root manifest's `members = [...]`.
#[derive(Debug, PartialEq, Eq)]
pub enum WorkspaceMember {
    /// A spelled member path relative to the tree root (`crates/x`, `.`).
    Path(String),
    /// A one-level glob (`crates/*`): the caller enumerates that directory's
    /// child directories on disk — the only glob shape this std-only scan
    /// can prove.
    StarDir(String),
    /// Any other glob (`a/*/b`, `tools/**`): not enumerable here; the walk
    /// refuses rather than scan blind.
    WideGlob(String),
}

/// Every `members = [...]` string literal of a root manifest, in file order.
/// Line-based like [`path_entries`] — a members key that neither starts a
/// line nor follows `{`/`,`, a member spelled in a multi-line string
/// literal, or a `]` inside a member path is not seen. `default-members` is
/// another key (the key boundary keeps it out), `members = []` is an empty
/// roster, and the root-package member `.` survives as
/// [`WorkspaceMember::Path`].
pub fn workspace_members(manifest: &str) -> Vec<WorkspaceMember> {
    array_literals_after_key(manifest, "members")
        .into_iter()
        .map(|entry| {
            if let Some(dir) = entry.strip_suffix("/*") {
                if dir.is_empty() || dir.contains('*') {
                    WorkspaceMember::WideGlob(entry)
                } else {
                    WorkspaceMember::StarDir(dir.to_string())
                }
            } else if entry.contains('*') {
                WorkspaceMember::WideGlob(entry)
            } else {
                WorkspaceMember::Path(entry)
            }
        })
        .collect()
}

/// Every `exclude = [...]` string literal of a root manifest — the members
/// cargo does NOT load, so the closure walk must not either. Same
/// line-based limits as [`workspace_members`].
pub fn workspace_excludes(manifest: &str) -> Vec<String> {
    array_literals_after_key(manifest, "exclude")
}

/// The string literals of a TOML inline array starting at `text` (just
/// after its `[`), with whether the closing `]` was seen. A `]` outside any
/// literal ends the array; one inside a literal cannot — the scanner
/// consumes whole literals.
fn array_literals(mut text: &str) -> (Vec<String>, bool) {
    let mut out = Vec::new();
    loop {
        match text.find(['"', ']']) {
            None => return (out, false),
            Some(at) => {
                if text[at..].starts_with(']') {
                    return (out, true);
                }
                match quoted_and_rest(&text[at..]) {
                    Some((literal, rest)) => {
                        out.push(literal);
                        text = rest;
                    }
                    None => return (out, false),
                }
            }
        }
    }
}

/// Every quoted literal of every `key = [...]` array in `manifest`, in file
/// order. Comment lines are skipped whole — one inside an array neither
/// contributes a literal nor ends it.
fn array_literals_after_key(manifest: &str, key: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut lines = manifest.lines();
    while let Some(line) = lines.next() {
        if line.trim_start().starts_with('#') {
            continue;
        }
        let Some(after_key) = split_key_after(line.trim_start(), key) else {
            continue;
        };
        let Some(after_bracket) = after_key.trim_start().strip_prefix('[') else {
            continue; // not an array value — not seen
        };
        let (literals, mut closed) = array_literals(after_bracket);
        out.extend(literals);
        while !closed {
            let Some(line) = lines.next() else { break };
            if line.trim_start().starts_with('#') {
                continue;
            }
            let (more, done) = array_literals(line);
            out.extend(more);
            closed = done;
        }
    }
    out
}

/// A sibling the mirror lacks, named by a staged manifest.
#[derive(Debug, PartialEq, Eq)]
pub struct MissingDep {
    /// The repo the mirror lacks.
    pub name: String,
    /// The staged manifest's anchor (its directory relative to the mirror
    /// root) that named it — where to look when the list surprises you.
    pub named_by: String,
}

/// Why the closure walk refused instead of answering.
#[derive(Debug, PartialEq, Eq)]
pub enum ClosureWalkError {
    /// A manifest the walk needed is absent from the staged trees — cargo
    /// would die reading it at build time (issue 160's measured
    /// `failed to read …/Cargo.toml` class), so the job refuses at setup.
    AbsentManifest { anchor: String },
    /// More manifests than [`MAX_CLOSURE_MANIFESTS`] — refusing to scan
    /// blind rather than truncating the guarantee.
    TooManyManifests { cap: usize },
}

/// The manifests one closure walk may read before it refuses. A fleet tree
/// is tens of manifests; the cap keeps a pathological tree from turning the
/// setup check into an unbounded read.
pub const MAX_CLOSURE_MANIFESTS: usize = 1024;

/// Resolves `entry` against `anchor` (both slash-separated, relative to the
/// mirror root) to the anchor string the walk queues — lexically, the same
/// resolution [`classify_path_dep_under`] performs, with `/` separators so
/// the reader splits them back apart on every platform.
fn anchor_join(anchor: &str, entry: &str) -> String {
    normalize(&Path::new(anchor).join(entry))
        .components()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

/// A dep may legally spell its target's manifest file (`path =
/// "../x/Cargo.toml"`); the walk anchors at directories, so a trailing
/// manifest file name folds away.
fn manifest_anchor(anchor: &str, entry: &str) -> String {
    let joined = anchor_join(anchor, entry);
    joined
        .strip_suffix("/Cargo.toml")
        .unwrap_or(&joined)
        .to_string()
}

/// Issue 160: the transitive closure check over the whole mirror. Every
/// staged manifest — the primary's and each declared sibling's roots, their
/// `members`, and every within-tree path-dep target — is scanned with
/// [`path_entries`], and every `path` dep must resolve to the primary or a
/// declared sibling. A dep that names anything else, or climbs past the
/// root, is missing — and the walk returns EVERY such name at once, each
/// with the manifest that named it, so one refusal carries the whole
/// closure instead of the measured one-repo-per-retry chain.
///
/// `seeds` lists the anchors to walk (tree roots and member manifests,
/// slash-separated relative to the mirror root — `app`,
/// `app/crates/engine`, `lib`); `read_manifest` returns a staged tree's
/// manifest text for an anchor, or `None` when absent — which is
/// [`ClosureWalkError::AbsentManifest`], never a pass. The walk also
/// follows covered siblings' and within-tree dep targets, and stops at the
/// declared set: a missing name has no staged manifest to walk, so the
/// fixed point is the mirror itself.
pub fn missing_mirror_names(
    primary: &str,
    siblings: &[Target],
    seeds: &[String],
    read_manifest: &mut dyn FnMut(&str) -> Option<String>,
) -> Result<Vec<MissingDep>, ClosureWalkError> {
    let mut covered: Vec<&str> = vec![primary];
    covered.extend(siblings.iter().map(|sibling| sibling.repo.as_str()));
    let mut queue: std::collections::VecDeque<String> = std::collections::VecDeque::new();
    let mut seen: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for anchor in seeds {
        if seen.insert(anchor.clone()) {
            queue.push_back(anchor.clone());
        }
    }
    let mut missing: Vec<MissingDep> = Vec::new();
    let mut walked = 0usize;
    while let Some(anchor) = queue.pop_front() {
        walked += 1;
        if walked > MAX_CLOSURE_MANIFESTS {
            return Err(ClosureWalkError::TooManyManifests {
                cap: MAX_CLOSURE_MANIFESTS,
            });
        }
        let Some(text) = read_manifest(&anchor) else {
            return Err(ClosureWalkError::AbsentManifest { anchor });
        };
        for entry in path_entries(&text) {
            match classify_path_dep_under(&anchor, &entry, primary) {
                PathDep::WithinPrimary => {
                    let dir = manifest_anchor(&anchor, &entry);
                    if seen.insert(dir.clone()) {
                        queue.push_back(dir);
                    }
                }
                PathDep::Sibling(name) => {
                    if covered.contains(&name.as_str()) {
                        if seen.insert(name.clone()) {
                            queue.push_back(name);
                        }
                    } else if !missing.iter().any(|dep| dep.name == name) {
                        missing.push(MissingDep {
                            name,
                            named_by: anchor.clone(),
                        });
                    }
                }
                // Past the root always: `../../lib` aims at the LIVE lib,
                // exactly as the one-level check spells it.
                PathDep::Outside(name) => {
                    if !missing.iter().any(|dep| dep.name == name) {
                        missing.push(MissingDep {
                            name,
                            named_by: anchor.clone(),
                        });
                    }
                }
            }
        }
    }
    Ok(missing)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(spec: &str) -> Target {
        Target::parse(spec).expect("a valid target")
    }

    // ── parsing and the submit-side refusals (conditions 3, 4) ──

    #[test]
    fn a_target_needs_a_valid_name_and_revision() {
        assert_eq!(
            target("app.pkg_1@fea/ture-1_2.3"),
            Target {
                repo: "app.pkg_1".into(),
                sha: "fea/ture-1_2.3".into()
            }
        );
        for junk in [
            "app",
            "@sha",
            "app@",
            "../app@sha",
            "app@sha;rm -rf /",
            "app@sha`id`",
            "app@$(id)",
            "app@a b",
            "app@'sha'",
            "app@\"sha\"",
            "-app@sha",
            "app@sha\\n",
        ] {
            assert!(Target::parse(junk).is_err(), "{junk:?} must be refused");
        }
    }

    #[test]
    fn the_mirror_list_keeps_declared_order_and_refuses_empty_entries() {
        let siblings = parse(" render@b, lib@a ").unwrap();
        assert_eq!(
            siblings.iter().map(ToString::to_string).collect::<Vec<_>>(),
            ["render@b", "lib@a"]
        );
        assert!(parse("").is_err(), "empty list");
        assert!(parse("lib@a,").is_err(), "trailing comma");
        assert!(parse("lib@a,,render@b").is_err(), "hole in the list");
    }

    #[test]
    fn mirror_refusals_name_the_offending_sibling() {
        // The happy shape.
        assert_eq!(
            validate(Some("app@a"), "lib@b,render@c", false)
                .unwrap()
                .len(),
            2
        );
        // --mirror without --worktree.
        let error = validate(None, "lib@b", false).unwrap_err();
        assert!(
            error.to_string().contains("--mirror needs --worktree"),
            "{error:#}"
        );
        // Duplicate sibling.
        let error = validate(Some("app@a"), "lib@b,lib@c", false).unwrap_err();
        assert!(
            error.to_string().contains("duplicate mirror sibling lib"),
            "{error:#}"
        );
        // The primary listed as its own sibling.
        let error = validate(Some("app@a"), "lib@b,app@a", false).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("mirror sibling app is the primary repo"),
            "{error:#}"
        );
        // A malformed sibling is named too, not just the list. (`to_string`
        // prints only the outermost context, so read the whole chain.)
        let error = validate(Some("app@a"), "lib@b;rm -rf /", false).unwrap_err();
        assert!(format!("{error:#}").contains("lib@b;rm -rf /"), "{error:#}");
    }

    #[test]
    fn the_sibling_cap_arms_at_eight_unless_allowed() {
        let eight: Vec<String> = (0..8).map(|index| format!("s{index}@sha")).collect();
        assert!(validate(Some("app@a"), &eight.join(","), false).is_ok());
        let nine = eight
            .iter()
            .chain(std::iter::once(&"s8@sha".to_string()))
            .cloned()
            .collect::<Vec<_>>();
        let error = validate(Some("app@a"), &nine.join(","), false).unwrap_err();
        assert!(
            error.to_string().contains("9 siblings; the cap is 8"),
            "{error:#}"
        );
        assert!(
            error.to_string().contains("--allow-big-mirror"),
            "{error:#}"
        );
        // The same list passes once the caller owns the decision.
        assert!(validate(Some("app@a"), &nine.join(","), true).is_ok());
    }

    // ── the key identity (condition 6) ──

    #[test]
    fn the_mirror_set_joins_the_key_identity_order_independently() {
        let ab = referee_suffix("lib@a,render@b").unwrap();
        let ba = referee_suffix("render@b,lib@a").unwrap();
        assert_eq!(ab, ba, "a mirror is a set: order is not identity");
        assert_ne!(ab, referee_suffix("lib@a,render@c").unwrap());
        assert_ne!(ab, referee_suffix("lib@b,render@b").unwrap());
        assert_ne!(ab, referee_suffix("lib@a").unwrap());
        // The spelled-out form would collide under the referee's lossy file
        // name (`/` and `_` both rewrite to `_`); the digest does not.
        assert_ne!(
            referee_suffix("lib@fea/ture").unwrap(),
            referee_suffix("lib@fea_ture").unwrap()
        );
        assert!(ab.starts_with("|mirror:"), "{ab}");
        assert_eq!(ab.len(), "|mirror:".len() + MIRROR_DIGEST_CHARS);
    }

    // ── the isolation guarantee (condition 2) ──

    #[test]
    fn a_path_dep_is_classified_against_the_mirror_layout() {
        use PathDep::*;
        assert_eq!(classify_path_dep("crates/x"), WithinPrimary);
        assert_eq!(classify_path_dep("."), WithinPrimary);
        // The primary reaching into itself lands in its own sibling SLOT; the
        // "that is the primary" exemption is applied one layer up.
        assert_eq!(classify_path_dep("../app/crates/x"), Sibling("app".into()));
        assert_eq!(classify_path_dep("../lib"), Sibling("lib".into()));
        assert_eq!(classify_path_dep("../lib/"), Sibling("lib".into()));
        // Out to the sibling slot and back is still the sibling slot.
        assert_eq!(classify_path_dep("../lib/../lib"), Sibling("lib".into()));
        // ...but a second climb leaves the root for good, wherever it ends.
        assert_eq!(classify_path_dep("../lib/../../lib"), Outside("lib".into()));
        // Past the root: the first hop after the climb is the repo aimed at.
        assert_eq!(classify_path_dep("../../lib"), Outside("lib".into()));
        assert_eq!(classify_path_dep("../../../riir/x"), Outside("riir".into()));
        // An absolute path is outside whatever it names.
        assert_eq!(
            classify_path_dep("/Users/kat/git/lib"),
            Outside("lib".into())
        );
    }

    #[test]
    fn normalize_keeps_a_leading_climb_instead_of_dropping_it() {
        assert_eq!(
            normalize(Path::new("../../live")),
            PathBuf::from("../../live")
        );
        assert_eq!(normalize(Path::new("a/../../b")), PathBuf::from("../b"));
        assert_eq!(
            normalize(Path::new("<primary>/../lib")),
            PathBuf::from("lib")
        );
        assert_eq!(normalize(Path::new("./a/./b/.")), PathBuf::from("a/b"));
    }

    #[test]
    fn an_undeclared_path_dep_is_named_and_a_declared_one_passes() {
        let siblings = [target("lib@b"), target("render@c")];
        let clean = "\n[package]\nname = \"app\"\n\n[dependencies]\nlib = { path = \"../lib\", version = \"1\" }\n\
                  [dev-dependencies]\nrender = { path = \"../render\" }\n\
                  [workspace]\nmembers = [\"crates/x\"]\n";
        assert_eq!(undeclared_path_dep(clean, "app", &siblings), None);
        // Workspace-internal and self-referential paths are never siblings.
        let internal = "[dependencies]\nx = { path = \"crates/x\" }\ny = { path = \"../app/crates/y\" }\nz = { path = \".\" }\n";
        assert_eq!(undeclared_path_dep(internal, "app", &siblings), None);
        // A second path dep NOT in --mirror is named.
        let manifest =
            "[dependencies]\nlib = { path = \"../lib\" }\nextra = { path = \"../extra\" }\n";
        assert_eq!(
            undeclared_path_dep(manifest, "app", &siblings),
            Some("extra".into())
        );
        // A dep that climbs PAST the root reaches a live checkout: refused even
        // when a sibling of that name is declared.
        let escape = "[dependencies]\nlib = { path = \"../../lib\" }\n";
        assert_eq!(
            undeclared_path_dep(escape, "app", &siblings),
            Some("lib".into())
        );
        // An absolute path dep is outside the mirror too.
        let absolute = "[dependencies]\nlib = { path = \"/Users/kat/git/lib\" }\n";
        assert_eq!(
            undeclared_path_dep(absolute, "app", &siblings),
            Some("lib".into())
        );
        // Without any mirror declared, the first offender wins.
        let first = "[dependencies]\na = { path = \"../a\" }\nb = { path = \"../b\" }\n";
        assert_eq!(undeclared_path_dep(first, "app", &[]), Some("a".into()));
    }

    #[test]
    fn the_manifest_scan_is_text_based_with_known_limits() {
        // `[patch]` rows and dep-table keys are seen.
        assert_eq!(
            path_entries("[patch.crates-io]\nlib = { path = \"../lib\" }\n"),
            ["../lib"]
        );
        assert_eq!(
            path_entries("[dependencies.lib]\npath = \"../lib\"\n"),
            ["../lib"]
        );
        // Several on one line, an escaped quote, and a key that merely ENDS in
        // `path` (another key) is not taken.
        assert_eq!(
            path_entries(
                "[dependencies]\na = { path = \"../a\", optional = true } b = { path = \"../b\" }\n\
                      some_path = \"../nope\"\nfoo.path = \"../nope\"\n"
            ),
            ["../a", "../b"]
        );
        // A whole comment line is skipped.
        assert!(path_entries("# path = \"../old\"\n").is_empty());
        // Escapes inside the literal are decoded.
        assert_eq!(
            path_entries("[dependencies]\na = { path = \"crates\\\\x\" }\n"),
            ["crates\\x"]
        );
    }

    /// The measured false positive (the rig refusal that opened this): a
    /// `[[bench]] path` names a SOURCE FILE cargo reads at build time —
    /// never a cross-tree dep — and target sections, `[lib]`, `[package]`
    /// and `[profile.*]` rows are the same shape. Only the dependency
    /// families' `path` keys cross the walk.
    #[test]
    fn target_and_non_dep_table_paths_are_never_seen() {
        // The bench that broke the rig job: a [[bench]] path + a later
        // real dep on the same manifest — the dep survives, the bench does
        // not.
        let manifest = "[[bench]]\nname = \"bench_283\"\npath = \"benches/bench_283.rs\"\n\
               [dependencies]\nlib = { path = \"../lib\" }\n";
        assert_eq!(path_entries(manifest), ["../lib"]);
        // The whole target-section family + lib/package/profile rows.
        let manifest = "[[bin]]\npath = \"src/main.rs\"\n[[test]]\npath = \"tests/x.rs\"\n\
               [[example]]\npath = \"examples/x.rs\"\n[lib]\npath = \"src/lib.rs\"\n\
               [package]\nbuild = \"build.rs\"\n[profile.release]\nlto = true\n";
        assert!(path_entries(manifest).is_empty());
        // The workspace's shared dependency table IS a dependency family:
        // its path rows resolve within the tree and the walk follows them
        // as within-primary anchors.
        assert_eq!(
            path_entries(
                "[workspace]\nmembers = []\n[workspace.dependencies]\nfoo = { path = \"crates/foo\" }\n"
            ),
            ["crates/foo"]
        );
        // Target-filtered dep tables are dep tables (the cfg stays in the
        // section name; the last segment matches).
        assert_eq!(
            path_entries(
                "[target.'cfg(unix)'.dependencies]\nun = { path = \"../un\" }\n\
                 [target.'cfg(windows)'.dev-dependencies]\nwin = { path = \"../win\" }\n"
            ),
            ["../un", "../win"]
        );
        // A section re-scope: a dep after a non-dep section is seen, a
        // non-dep after a dep section is dropped, and a key before any
        // header (invalid TOML for cargo) is not seen.
        assert_eq!(
            path_entries(
                "path = \"../orphan\"\n[features]\npath = \"../nope\"\n[dependencies]\nseen = { path = \"../seen\" }\n[[bench]]\npath = \"b.rs\"\n"
            ),
            ["../seen"]
        );
        // The dotted-table helpers the scan rides.
        assert_eq!(
            table_path("[ workspace . dependencies ]"),
            "workspace . dependencies"
        );
        assert_eq!(table_path("[[patch.crates-io]]"), "patch.crates-io");
        assert_eq!(
            table_path("[target.'cfg(unix)'.dev-dependencies]"),
            "target.'cfg(unix)'.dev-dependencies"
        );
        assert_eq!(table_path("path = \"../x\""), "");
        assert!(is_dependency_section("dependencies"));
        assert!(is_dependency_section(
            "target.'cfg(unix)'.build-dependencies"
        ));
        assert!(is_dependency_section("patch.crates-io"));
        assert!(is_dependency_section("workspace.dependencies"));
        assert!(!is_dependency_section("bench"));
        assert!(!is_dependency_section("package"));
        assert!(!is_dependency_section("workspace"));
        assert!(!is_dependency_section("target.'cfg(unix)'.lints"));
        assert!(!is_dependency_section(""));
    }

    // ── the one bounded probe (condition 3) ──

    #[test]
    fn the_probe_is_one_command_with_every_value_quoted() {
        let targets = [target("app@a"), target("lib@b")];
        let command = probe_command(&targets, "$HOME/git").unwrap();
        // One `cat-file` per target, one marker, no unquoted interpolation.
        assert_eq!(command.matches("cat-file -e").count(), 2);
        assert_eq!(command.matches(PROBE_END).count(), 1);
        assert!(command.ends_with("printf 'WT-END\\n'"), "{command}");
        assert!(command.contains("d=\"$HOME/git\"/'app';"), "{command}");
        assert!(command.contains("d=\"$HOME/git\"/'lib';"), "{command}");
        assert!(command.contains("cat-file -e 'a' 2>/dev/null"), "{command}");
        assert!(command.contains("cat-file -e 'b' 2>/dev/null"), "{command}");
        assert!(command.contains("printf 'WT-OK %s\\n' 'app'"), "{command}");
        // Never the shape that broke: a single quote is LITERAL inside a
        // double-quoted string, so `d="$HOME/git/'app'"` would name a
        // directory that is not there. The root's closing quote comes first.
        assert!(command.contains("d=\"$HOME/git\"/'app';"), "{command}");
        assert!(
            !command.contains("git/'app'\""),
            "a single-quoted name inside the double-quoted root: {command}"
        );
        assert!(probe_command(&[], "$HOME/git").is_err(), "nothing to probe");
    }

    #[test]
    fn the_windows_probe_spells_the_same_contract_without_posix_constructs() {
        let targets = [target("app@a"), target("lib@b")];
        let command = probe_command_windows(&targets, "$HOME/git").unwrap();
        // One `cat-file` per target, one marker, same quoting discipline.
        assert_eq!(command.matches("cat-file -e").count(), 2);
        assert!(
            command.contains("$d = \"$HOME/git/\" + 'app';"),
            "{command}"
        );
        assert!(
            command.contains("$d = \"$HOME/git/\" + 'lib';"),
            "{command}"
        );
        assert!(command.contains("Test-Path -LiteralPath $d"), "{command}");
        assert!(command.contains("cat-file -e 'a' 2>$null"), "{command}");
        assert!(command.contains("cat-file -e 'b' 2>$null"), "{command}");
        assert!(command.contains("if ($LASTEXITCODE -eq 0)"), "{command}");
        assert!(command.contains("Write-Output 'WT-OK app'"), "{command}");
        assert!(command.contains("Write-Output 'WT-OK lib'"), "{command}");
        // Every target carries its own MISSING branch; the marker is last.
        assert_eq!(command.matches("WT-MISSING").count(), 4);
        assert!(command.ends_with("Write-Output 'WT-END'"), "{command}");
        // Never the constructs PowerShell 5.1 cannot parse.
        assert!(!command.contains("&&"), "{command}");
        assert!(!command.contains("if ["), "{command}");
        assert!(!command.contains("printf"), "{command}");
        assert!(!command.contains("2>/dev/null"), "{command}");
        // The dispatcher hands each form to its shell.
        assert_eq!(
            probe_command_for(ProbeShell::Posix, &targets, "$HOME/git").unwrap(),
            probe_command(&targets, "$HOME/git").unwrap()
        );
        assert_eq!(
            probe_command_for(ProbeShell::WindowsPowerShell, &targets, "$HOME/git").unwrap(),
            command
        );
        // The rig's reported os maps to a shell kind; anything unknown is
        // POSIX — the historical behavior.
        assert_eq!(
            ProbeShell::for_rig_os("windows"),
            ProbeShell::WindowsPowerShell
        );
        assert_eq!(
            ProbeShell::for_rig_os("Windows"),
            ProbeShell::WindowsPowerShell
        );
        assert_eq!(ProbeShell::for_rig_os("macos"), ProbeShell::Posix);
        assert_eq!(ProbeShell::for_rig_os(""), ProbeShell::Posix);
        assert!(
            probe_command_windows(&[], "$HOME/git").is_err(),
            "nothing to probe"
        );
    }

    #[test]
    fn the_windows_probe_refuses_what_the_posix_one_refuses() {
        // A Target built by hand, bypassing `parse`: the command builder is
        // the last gate before another machine runs the string — the same
        // gate both forms carry.
        let forged = [Target {
            repo: "app'$(id)".into(),
            sha: "a".into(),
        }];
        let error = probe_command_windows(&forged, "$HOME/git").unwrap_err();
        assert!(error.to_string().contains("invalid name"), "{error:#}");
        let forged = [Target {
            repo: "app".into(),
            sha: "a;id".into(),
        }];
        let error = probe_command_windows(&forged, "$HOME/git").unwrap_err();
        assert!(error.to_string().contains("invalid revision"), "{error:#}");
    }

    #[test]
    fn the_probe_refuses_what_it_would_interpolate() {
        // A Target built by hand, bypassing `parse`: the command builder is
        // the last gate before another machine runs the string.
        let forged = [Target {
            repo: "app'$(id)".into(),
            sha: "a".into(),
        }];
        let error = probe_command(&forged, "$HOME/git").unwrap_err();
        assert!(error.to_string().contains("invalid name"), "{error:#}");
        let forged = [Target {
            repo: "app".into(),
            sha: "a;id".into(),
        }];
        let error = probe_command(&forged, "$HOME/git").unwrap_err();
        assert!(error.to_string().contains("invalid revision"), "{error:#}");
        // The list resolver validates the sha too — the gap 095 closed: the
        // old probe interpolated it without ever checking it.
        assert!(resolve_targets("app@a;b", None).is_err());
        assert!(resolve_targets("app", None).is_err());
        assert!(resolve_targets("app@a", Some("lib;b")).is_err());
        assert_eq!(
            resolve_targets("app@a", Some("lib@b,render@c"))
                .unwrap()
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            ["app@a", "lib@b", "render@c"],
            "primary first, then the siblings in declared order"
        );
    }

    #[test]
    fn the_probe_verdict_names_every_unresolved_target() {
        let targets = [target("app@a"), target("lib@b"), target("render@c")];
        let ok = ["WT-OK app", "WT-OK lib", "WT-OK render", PROBE_END].map(str::to_string);
        assert!(probe_verdict(&ok, &targets, "bmo").is_ok());
        // One missing: named, and the others are not.
        let lines = ["WT-OK app", "WT-MISSING lib", "WT-OK render", PROBE_END].map(str::to_string);
        let error = probe_verdict(&lines, &targets, "bmo").unwrap_err();
        assert_eq!(
            error.to_string(),
            "rig bmo cannot resolve lib@b (repo or sha missing)"
        );
        // Fail closed: a rig that printed only the marker resolved nothing.
        let bare = [PROBE_END.to_string()];
        let error = probe_verdict(&bare, &targets, "bmo").unwrap_err();
        assert!(
            error.to_string().contains("app@a, lib@b, render@c"),
            "{error:#}"
        );
        // A prefix look-alike (`lib-extra`) does not vouch for `lib`.
        let look_alike = ["WT-OK lib-extra", PROBE_END].map(str::to_string);
        let error = probe_verdict(&look_alike, &[target("lib@b")], "bmo").unwrap_err();
        assert!(error.to_string().contains("lib@b"), "{error:#}");
    }

    // ── issue 160: the transitive closure walk ──

    /// Runs the walk against an in-memory staged tree.
    fn walk(
        primary: &str,
        siblings: &[Target],
        seeds: &[&str],
        manifests: &[(&str, &str)],
    ) -> Result<Vec<MissingDep>, ClosureWalkError> {
        let map: std::collections::HashMap<&str, &str> = manifests.iter().copied().collect();
        let mut read = move |anchor: &str| map.get(anchor).map(|text| text.to_string());
        let owned: Vec<String> = seeds.iter().map(|seed| seed.to_string()).collect();
        missing_mirror_names(primary, siblings, &owned, &mut read)
    }

    #[test]
    fn a_dep_is_classified_from_its_own_manifest_anchor() {
        use PathDep::*;
        // The primary's own manifest, anchored at its real name.
        assert_eq!(
            classify_path_dep_under("app", "../lib", "app"),
            Sibling("lib".into())
        );
        // A member's manifest: three climbs to reach the sibling slot.
        assert_eq!(
            classify_path_dep_under("app/crates/engine", "../../../ndb", "app"),
            Sibling("ndb".into())
        );
        // A member reaching inside its own tree stays inside the primary.
        assert_eq!(
            classify_path_dep_under("app/crates/engine", "core", "app"),
            WithinPrimary
        );
        assert_eq!(
            classify_path_dep_under("app/crates/engine", "../shared", "app"),
            WithinPrimary
        );
        // A sibling's manifest naming the primary's own slot is inside the
        // primary — covered by its name either way.
        assert_eq!(
            classify_path_dep_under("lib", "../app/crates/x", "app"),
            WithinPrimary
        );
        // A sibling's own internal dep lands in its own sibling slot —
        // covered, never walked twice.
        assert_eq!(
            classify_path_dep_under("lib", "crates/sub", "app"),
            Sibling("lib".into())
        );
        // Two climbs from the primary leave the root, wherever they land.
        assert_eq!(
            classify_path_dep_under("app", "../../lib", "app"),
            Outside("lib".into())
        );
        // The sentinel form is byte-for-byte the old behavior.
        assert_eq!(classify_path_dep("../lib"), Sibling("lib".into()));
        assert_eq!(classify_path_dep("../app/crates/x"), Sibling("app".into()));
        assert_eq!(classify_path_dep("../../lib"), Outside("lib".into()));
    }

    #[test]
    fn members_and_excludes_are_read_from_the_root_manifest_text() {
        let manifest = "[workspace]\nresolver = \"2\"\nmembers = [\n    \
# a comment naming \"crates/ghost\" must not become a member\n    \
\"crates/engine\",\n    \"crates/util\",\n]\nexclude = [\"repro/old\", \"tools/x\"]\n\n\
[package]\nname = \"app\"\ndefault-members = [\"crates/engine\"]\n";
        assert_eq!(
            workspace_members(manifest),
            [
                WorkspaceMember::Path("crates/engine".into()),
                WorkspaceMember::Path("crates/util".into()),
            ]
        );
        assert_eq!(workspace_excludes(manifest), ["repro/old", "tools/x"]);
        // `default-members` is another key and was never captured above.
        // The one-level glob enumerates a directory; anything wider refuses.
        assert_eq!(
            workspace_members("members = [\"crates/*\", \"a/*/b\", \"tools/**\"]\n"),
            [
                WorkspaceMember::StarDir("crates".into()),
                WorkspaceMember::WideGlob("a/*/b".into()),
                WorkspaceMember::WideGlob("tools/**".into()),
            ]
        );
        // Inline array on one line.
        assert_eq!(
            workspace_members("members = [\"crates/x\", \"crates/y\"]\n"),
            [
                WorkspaceMember::Path("crates/x".into()),
                WorkspaceMember::Path("crates/y".into()),
            ]
        );
        // No members key at all, and an explicitly empty roster.
        assert!(workspace_members("[package]\nname = \"solo\"\n").is_empty());
        assert!(workspace_members("members = []\n").is_empty());
    }

    #[test]
    fn the_walk_names_every_missing_sibling_in_one_pass() {
        let siblings = [target("lib@b")];
        let missing = walk(
            "app",
            &siblings,
            &["app", "lib"],
            &[
                ("app", "[dependencies]\nlib = { path = \"../lib\" }\n"),
                // The declared sibling's own manifest reaches one level
                // further — the measured attempt-3 shape.
                ("lib", "[dependencies]\ngrand = { path = \"../grand\" }\n"),
            ],
        )
        .unwrap();
        assert_eq!(
            missing,
            [MissingDep {
                name: "grand".into(),
                named_by: "lib".into(),
            }]
        );
        // Declaring the grand-child clears the walk.
        assert!(
            walk(
                "app",
                &[target("lib@b"), target("grand@c")],
                &["app", "lib", "grand"],
                &[
                    ("app", "[dependencies]\nlib = { path = \"../lib\" }\n"),
                    ("lib", "[dependencies]\ngrand = { path = \"../grand\" }\n"),
                    ("grand", ""),
                ],
            )
            .unwrap()
            .is_empty()
        );
    }

    #[test]
    fn the_walk_reaches_a_transitive_dep_through_a_member_manifest() {
        // Attempt 2's shape: the primary's ROOT manifest is clean; its
        // MEMBER carries the dep.
        let missing = walk(
            "app",
            &[],
            &["app", "app/crates/engine"],
            &[
                ("app", "[workspace]\nmembers = [\"crates/engine\"]\n"),
                (
                    "app/crates/engine",
                    "[dependencies]\nndb = { path = \"../../../ndb\" }\n",
                ),
            ],
        )
        .unwrap();
        assert_eq!(
            missing,
            [MissingDep {
                name: "ndb".into(),
                named_by: "app/crates/engine".into(),
            }]
        );
    }

    #[test]
    fn the_walk_follows_within_tree_dep_targets_and_refuses_their_deps() {
        // A [patch] target inside the tree is loaded by cargo, so the walk
        // follows it — and its own dep target too. An absent one is the
        // cargo-time `failed to read` class, refused here instead.
        let error = walk(
            "app",
            &[],
            &["app"],
            &[
                (
                    "app",
                    "[patch.crates-io]\nvend = { path = \"vendor/vend\" }\n",
                ),
                (
                    "app/vendor/vend",
                    "[patch.crates-io]\nelsewhere = { path = \"../elsewhere/Cargo.toml\" }\n",
                ),
            ],
        )
        .unwrap_err();
        // The trailing `Cargo.toml` folded away into the anchor.
        assert_eq!(
            error,
            ClosureWalkError::AbsentManifest {
                anchor: "app/vendor/elsewhere".into(),
            }
        );
    }

    #[test]
    fn an_absent_member_manifest_refuses_instead_of_passing() {
        let error = walk(
            "app",
            &[],
            &["app", "app/crates/ghost"],
            &[("app", "[workspace]\nmembers = [\"crates/ghost\"]\n")],
        )
        .unwrap_err();
        assert_eq!(
            error,
            ClosureWalkError::AbsentManifest {
                anchor: "app/crates/ghost".into(),
            }
        );
    }

    #[test]
    fn a_missing_name_is_reported_once_with_its_first_namer() {
        let missing = walk(
            "app",
            &[target("lib@b")],
            &["app", "lib"],
            &[
                ("app", "[dependencies]\na = { path = \"../a\" }\n"),
                ("lib", "[dependencies]\na = { path = \"../a\" }\n"),
            ],
        )
        .unwrap();
        assert_eq!(missing.len(), 1);
        assert_eq!(missing[0].named_by, "app");
    }

    #[test]
    fn an_escape_past_the_root_is_missing_even_when_a_sibling_of_that_name_is_declared() {
        let missing = walk(
            "app",
            &[target("lib@b")],
            &["app"],
            &[("app", "[dependencies]\nlive = { path = \"../../lib\" }\n")],
        )
        .unwrap();
        assert_eq!(
            missing,
            [MissingDep {
                name: "lib".into(),
                named_by: "app".into(),
            }]
        );
    }

    #[test]
    fn a_pathological_tree_refuses_at_the_manifest_cap_instead_of_scanning_blind() {
        // A chain of within-tree dep targets longer than the cap.
        let mut manifests: Vec<(String, String)> = Vec::new();
        manifests.push((
            "app".into(),
            "[dependencies]\na = { path = \"d0\" }\n".into(),
        ));
        let mut anchor = String::from("app");
        for step in 0..=MAX_CLOSURE_MANIFESTS {
            anchor = format!("{anchor}/d{step}");
            manifests.push((
                anchor.clone(),
                format!("[dependencies]\na = {{ path = \"d{}\" }}\n", step + 1),
            ));
        }
        let refs: Vec<(&str, &str)> = manifests
            .iter()
            .map(|(anchor, text)| (anchor.as_str(), text.as_str()))
            .collect();
        let error = walk("app", &[], &["app"], &refs).unwrap_err();
        assert_eq!(
            error,
            ClosureWalkError::TooManyManifests {
                cap: MAX_CLOSURE_MANIFESTS,
            }
        );
    }
}
