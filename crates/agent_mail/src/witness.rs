//! Send-time remote-state witness (seal-sprints sprint!438).
//!
//! A coordination mail that asserts REMOTE repo state ("6731cfd1 is on
//! origin/develop", "the push erased it") must carry mechanical evidence or
//! be marked UNVERIFIED. The 2026-12-09 hearsay night showed the rule alone
//! decays: a phantom sha survived two hops and became a false force-push
//! incident. So `agent-mail send` mechanizes it: when a body pairs a commit
//! hash with remote-state vocabulary, every cited hash is checked against
//! the sender's git checkout and the result is appended as a footer the
//! reader can trust (it is machine-stamped, never typed by the claimant).
//!
//! The witness reads LOCAL refs only (no fetch, no network): it states what
//! the sender's checkout can prove and how old its last fetch is. A hash
//! that does not resolve is reported MISSING in that named repo — honest
//! for a cross-repo citation too, since the footer names the repo it read.

use regex::Regex;
use std::path::Path;
use std::sync::LazyLock;
use std::time::{Duration, SystemTime};

/// The footer's marker: a body already carrying one (a forward, a quote)
/// is not re-witnessed.
pub const MARKER: &str = "[agent-mail witness";
/// Cap on witnessed hashes per mail (bounded spawns, bounded footer).
pub const MAX_SHAS: usize = 8;
/// Per git step; local plumbing answers in milliseconds.
const STEP: Duration = Duration::from_secs(5);

static SHA: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b[0-9a-f]{7,40}\b").expect("sha regex"));
static REMOTE_VOCAB: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(origin|upstream|pushed|push|unpushed|ls-remote|reflog|force[- ]?push(ed)?|rewr(i|o)te|rewritten|erased?|tip|landed|fast[- ]?forward|ff)\b",
    )
    .expect("vocab regex")
});

/// Commit-hash tokens a body cites, deduped in order, capped at
/// [`MAX_SHAS`]. A token needs a digit AND a letter: letters-only hex is an
/// English word ("facade", "decade"), digits-only is a number or an epoch.
pub fn cited_shas(body: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for found in SHA.find_iter(body) {
        let token = found.as_str();
        let has_digit = token.bytes().any(|b| b.is_ascii_digit());
        let has_letter = token.bytes().any(|b| b.is_ascii_lowercase());
        if has_digit && has_letter && !out.iter().any(|seen| seen == token) {
            out.push(token.to_string());
            if out.len() == MAX_SHAS {
                break;
            }
        }
    }
    out
}

/// Does the body assert remote state? (vocabulary + at least one hash, and
/// not already witnessed.)
pub fn needs_witness(body: &str) -> bool {
    !body.contains(MARKER) && REMOTE_VOCAB.is_match(body) && !cited_shas(body).is_empty()
}

/// What the sender's checkout proves about one hash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Finding {
    /// Resolves to a commit; the remote-tracking branches containing it
    /// (empty = local-only, unpushed, or rewritten away).
    Commit { remotes: Vec<String> },
    /// Resolves, but to a non-commit object (blob/tree/tag).
    Other(String),
    /// Not in this checkout's object store.
    Missing,
    /// More than one object matches the abbreviation.
    Ambiguous,
}

/// One footer line per finding — pure, so the wording is testable.
pub fn render(repo: &str, fetch_age: Option<Duration>, rows: &[(String, Finding)]) -> String {
    let age = match fetch_age {
        Some(age) => format!("last fetch {} ago", human(age)),
        None => "never fetched".to_string(),
    };
    let mut out = format!("\n\n--\n{MARKER}: {repo}, local refs, {age}, no network]");
    for (sha, finding) in rows {
        let line = match finding {
            Finding::Commit { remotes } if remotes.is_empty() => {
                "commit, on NO remote branch (local-only, unpushed, or rewritten)".to_string()
            }
            Finding::Commit { remotes } => format!("commit, on {}", remotes.join(", ")),
            Finding::Other(kind) => format!("{kind}, not a commit"),
            Finding::Missing => {
                format!("MISSING from {repo} (never fetched here, or never existed)")
            }
            Finding::Ambiguous => "AMBIGUOUS abbreviation".to_string(),
        };
        out.push_str(&format!("\n  {sha} {line}"));
    }
    out
}

/// The footer for a body sent from `cwd`, or `None` when the body asserts
/// no remote state. A cwd outside any git checkout yields an UNVERIFIED
/// footer: the claim travels marked, never silently as fact.
pub fn footer(body: &str, cwd: &Path) -> Option<String> {
    if !needs_witness(body) {
        return None;
    }
    let shas = cited_shas(body);
    let Ok(top) = crate::bounded::git(cwd, &["rev-parse", "--show-toplevel"], STEP) else {
        return Some(format!(
            "\n\n--\n{MARKER}: UNVERIFIED, sender cwd {} is not a git checkout; not witnessed: {}]",
            cwd.display(),
            shas.join(" ")
        ));
    };
    let top = Path::new(top.trim());
    let repo = top
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| top.display().to_string());
    let rows = shas
        .iter()
        .map(|sha| (sha.clone(), probe(top, sha)))
        .collect::<Vec<_>>();
    Some(render(&repo, fetch_age(top), &rows))
}

fn probe(repo: &Path, sha: &str) -> Finding {
    let input = format!("{sha}\n").into_bytes();
    let output = crate::bounded::output_with_input(
        crate::command("git")
            .args(["cat-file", "--batch-check"])
            .current_dir(repo),
        input,
        STEP,
    );
    let Ok(output) = output else {
        return Finding::Missing;
    };
    let line = String::from_utf8_lossy(&output.stdout);
    let mut fields = line.split_whitespace();
    let (_, kind) = (fields.next(), fields.next().unwrap_or("missing"));
    match kind {
        "commit" => {
            let remotes = crate::bounded::git(
                repo,
                &[
                    "branch",
                    "-r",
                    "--contains",
                    sha,
                    "--format=%(refname:short)",
                ],
                STEP,
            )
            .map(|out| {
                out.lines()
                    .map(str::trim)
                    // `origin/HEAD` shortens to a bare `origin`: real branches carry a `/`.
                    .filter(|name| name.contains('/') && !name.ends_with("/HEAD"))
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
            Finding::Commit { remotes }
        }
        "missing" => Finding::Missing,
        "ambiguous" => Finding::Ambiguous,
        other => Finding::Other(other.to_string()),
    }
}

/// Age of the checkout's last fetch (FETCH_HEAD mtime; worktree-aware).
fn fetch_age(repo: &Path) -> Option<Duration> {
    let common = crate::bounded::git(repo, &["rev-parse", "--git-common-dir"], STEP).ok()?;
    let common = repo.join(common.trim());
    let modified = std::fs::metadata(common.join("FETCH_HEAD"))
        .ok()?
        .modified()
        .ok()?;
    SystemTime::now().duration_since(modified).ok()
}

fn human(age: Duration) -> String {
    match age.as_secs() {
        secs if secs < 120 => format!("{secs}s"),
        secs if secs < 2 * 3600 => format!("{}m", secs / 60),
        secs if secs < 2 * 86400 => format!("{}h", secs / 3600),
        secs => format!("{}d", secs / 86400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cited_shas_skip_words_and_numbers() {
        let body = "the facade decade 1796861700 at 6731cfd1 and 19aa185e, again 6731cfd1";
        assert_eq!(cited_shas(body), vec!["6731cfd1", "19aa185e"]);
    }

    #[test]
    fn cited_shas_cap() {
        let body = (0..20)
            .map(|i| format!("abc{i:04}"))
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(cited_shas(&body).len(), MAX_SHAS);
    }

    #[test]
    fn needs_witness_wants_vocab_and_a_sha() {
        assert!(needs_witness("6731cfd1 is on origin/develop"));
        assert!(needs_witness("the push erased 19aa185e"));
        assert!(!needs_witness("look at 19aa185e when you can"));
        assert!(!needs_witness("pushed the fix, see the plan"));
        let witnessed = format!("on origin 19aa185e\n{MARKER}: x]");
        assert!(!needs_witness(&witnessed));
    }

    #[test]
    fn render_names_repo_and_verdicts() {
        let rows = vec![
            ("6731cfd1".to_string(), Finding::Missing),
            (
                "19aa185e".to_string(),
                Finding::Commit {
                    remotes: vec!["origin/develop".into()],
                },
            ),
            ("61ecf338".to_string(), Finding::Commit { remotes: vec![] }),
        ];
        let text = render("seal-sprints", Some(Duration::from_secs(720)), &rows);
        assert!(text.contains("seal-sprints, local refs, last fetch 12m ago"));
        assert!(text.contains("6731cfd1 MISSING from seal-sprints"));
        assert!(text.contains("19aa185e commit, on origin/develop"));
        assert!(text.contains("61ecf338 commit, on NO remote branch"));
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        crate::bounded::git(dir, args, STEP).expect("git")
    }

    #[test]
    fn footer_witnesses_a_real_checkout() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        git(root, &["init", "-q", "-b", "develop"]);
        git(
            root,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "a",
            ],
        );
        // `cited_shas` skips digit-only (and letter-only) tokens by design,
        // and ~2.3% of 8-char hashes are digit-only — re-commit until the
        // head is citable (runs in the same second share the hash, so the
        // flake clustered).
        let mut head = git(root, &["rev-parse", "--short=8", "HEAD"])
            .trim()
            .to_string();
        let mut attempt = 0;
        while cited_shas(&head).is_empty() {
            attempt += 1;
            let message = format!("a{attempt}");
            git(
                root,
                &[
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@t",
                    "commit",
                    "-q",
                    "--amend",
                    "--allow-empty",
                    "-m",
                    &message,
                ],
            );
            head = git(root, &["rev-parse", "--short=8", "HEAD"])
                .trim()
                .to_string();
        }
        let head = head.as_str();
        // A fake remote-tracking ref makes HEAD "pushed".
        git(root, &["update-ref", "refs/remotes/origin/develop", "HEAD"]);
        // origin/HEAD shortens to a bare `origin`; it must not list as a branch.
        git(
            root,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/develop",
            ],
        );
        let mut phantom = String::from("0badc0de");
        if head == phantom {
            phantom = "0badc0df".into();
        }
        let body = format!("origin/develop tip is {head}; {phantom} was pushed and erased");
        let text = footer(&body, root).expect("witnessed");
        assert!(
            text.contains(&format!("{head} commit, on origin/develop\n")),
            "{text}"
        );
        assert!(text.contains(&format!("{phantom} MISSING")), "{text}");
        assert!(text.contains("never fetched"), "{text}");
        assert!(footer("nothing remote here", root).is_none());
    }

    #[test]
    fn footer_outside_a_checkout_is_unverified() {
        let dir = tempfile::tempdir().expect("tempdir");
        let text = footer("6731cfd1 is on origin", dir.path()).expect("marked");
        assert!(text.contains("UNVERIFIED"), "{text}");
        assert!(text.contains("6731cfd1"), "{text}");
    }
}
