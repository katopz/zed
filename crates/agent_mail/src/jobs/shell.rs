use super::*;

/// What to print in the job log's `# cwd:` line (issue 093): the job's own
/// cwd when set, otherwise the executor's — the directory a bare relative
/// path in the script would resolve against.
pub(super) fn effective_cwd(job_cwd: Option<&std::path::Path>) -> String {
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
pub(super) fn job_path(
    current: Option<&std::ffi::OsStr>,
    macos: bool,
) -> Option<std::ffi::OsString> {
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

pub(super) fn shell_command(argv: &[String]) -> Command {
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

/// sprint!326 T9: the shell-operator sentinel. The OUTER shell binds
/// `&&`/`||`/`;`/`|` before agent-mail parses argv (plan 663: an unquoted
/// `&&` split the line — the rig queued only the left fragment and ran a
/// 3-hour gate LOCALLY on the submitting box). Two shapes are observable
/// at argv parse and both are always wrong:
/// - an operator that SURVIVED into argv as its own word (a backslash-
///   escaped or programmatically-built submission): whatever shells this
///   tail — the executor's join arm for a shell-needing first word, or a
///   future re-quote — binds it somewhere the submitter did not spell;
/// - a BARE `cd` fragment (the v2 incident: the rig ran `cd <dir>` as an
///   exit-0 no-op while the real command ran locally): a cd-only tail does
///   nothing on the rig under every spawn shape.
/// Quoted operators stay INSIDE one element (`-- 'a && b'`) — the executor
/// shells single-element commands on the rig, which is the documented
/// recipe — and never trip this guard.
pub fn shell_operator_refusal(argv: &[String]) -> Option<String> {
    const OPERATORS: [&str; 5] = ["&&", "||", ";", "|", "&"];
    if let Some(operator) = argv.iter().find(|word| OPERATORS.contains(&word.as_str())) {
        return Some(format!(
            "argv carries a bare shell operator `{operator}` as its own word — the outer shell \
             binds `&&`/`||`/`;`/`|` BEFORE agent-mail parses argv, so an unquoted tail runs its \
             right half LOCALLY on this box and queues only the left fragment. Single-quote the \
             ENTIRE command as ONE argument: -- 'your whole command here'"
        ));
    }
    if argv.first().is_some_and(|first| first == "cd") && argv.len() <= 2 {
        return Some(
            "a bare `cd` tail is a no-op on the rig (a subshell cd, or a binary that does not \
             exist) — this reads as the LEFT FRAGMENT of an `&&` chain the outer shell split. \
             Single-quote the ENTIRE command as ONE argument: -- 'cd dir && the real command'"
                .to_string(),
        );
    }
    None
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
pub(super) fn shell(line: &str) -> Command {
    use std::os::windows::process::CommandExt as _;
    // cmd.exe parses its own command line and does not understand the \"
    // escaping `arg` applies, which mangled quoted paths ("%USERPROFILE%\…"),
    // so the line is passed through untouched.
    let mut command = crate::command("cmd");
    command.raw_arg("/S /C \"").raw_arg(line).raw_arg("\"");
    command
}

#[cfg(not(windows))]
pub(super) fn shell(line: &str) -> Command {
    let mut command = crate::command("sh");
    command.arg("-c").arg(line);
    command
}

/// The LOCAL probe runner (issue 1278): the shell that actually parses the
/// resolvability probe on this rig. Off Windows that is [`shell`] (sh -c);
/// on Windows it is PowerShell, because cmd.exe — what [`shell`] hands the
/// executor — cannot parse the probe's PowerShell form either.
#[cfg(windows)]
pub(super) fn shell_probe(line: &str) -> Command {
    let mut command = crate::command("powershell");
    command.args(["-NoProfile", "-Command"]).arg(line);
    command
}

#[cfg(not(windows))]
pub(super) fn shell_probe(line: &str) -> Command {
    shell(line)
}

/// sprint!326 T5: a cancelled STARTED job's payload must die with the run.
/// On Windows this executor was itself started by the one-shot scheduled
/// task `agent-mail-<id>` (issue 069); asking the scheduler to END the
/// task kills the tree it owns even where a `taskkill /T` misses a
/// detached grandchild — the double-run class (01a215d5-d2d6). No-op off
/// Windows.
pub(super) fn end_windows_task(id: &str) {
    // agent-mail is std-only by contract; the smol-preferring lint targets
    // async gpui code (the execute_job posture). This Windows-only body
    // carries the same marker so the crate clippy-clears on the 4090.
    #[cfg(windows)]
    #[allow(clippy::disallowed_methods)]
    crate::command("schtasks")
        .args(["/End", "/TN", &format!("agent-mail-{id}")])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .ok();
    #[cfg(not(windows))]
    {
        let _ = id;
    }
}

/// Windows absolute paths: the task-spawned environment's PATH is not
/// assumed (the executor runs from a Task Scheduler instance whose
/// environment is not the shell's).
#[cfg(windows)]
const SCHTASKS_EXE: &str = r"C:\Windows\System32\schtasks.exe";
#[cfg(windows)]
const CMD_EXE: &str = r"C:\Windows\System32\cmd.exe";

/// Retires the one-shot task registration `agent-mail-{id}` (Windows; no-op
/// elsewhere).
///
/// Measured (2026-12-09, the 4090's 197-task sweep): the Task Scheduler
/// refuses a task deleting its OWN registration while this process is that
/// task's running instance — the executor's end-of-run delete returns
/// ACCESS DENIED, while an external caller deleting the same running task
/// succeeds. The failure was also invisible: the task definition discards
/// the executor's stderr, so every job silently left its registration
/// until the trigger's EndBoundary reaped it (up to 73 h).
///
/// A direct delete is attempted first — it succeeds from the scheduler's
/// `executor-died`/`cancelled` sweeps, where the instance is already
/// gone. When it is denied, a detached helper is left behind: it sleeps
/// past this process's exit, so the task is no longer running when its
/// delete fires (an external caller by then). Both outcomes land in the
/// job's log, which survives the run.
#[allow(clippy::disallowed_methods)]
pub(super) fn delete_windows_task(id: &str, log_path: &Path) {
    #[cfg(not(windows))]
    {
        let _ = (id, log_path);
    }
    #[cfg(windows)]
    {
        let task = format!("agent-mail-{id}");
        let logged = |line: String| {
            if let Ok(mut log) = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(log_path)
            {
                use std::io::Write as _;
                let _ = writeln!(log, "{line}");
            }
        };
        let denied = match crate::command(SCHTASKS_EXE)
            .args(["/delete", "/tn", &task, "/f"])
            .stderr(Stdio::piped())
            .stdout(Stdio::null())
            .output()
        {
            Ok(output) if output.status.success() => {
                logged(format!("[jobs] task {task} registration deleted"));
                None
            }
            Ok(output) => Some(String::from_utf8_lossy(&output.stderr).trim().to_string()),
            Err(error) => Some(error.to_string()),
        };
        if let Some(reason) = denied {
            // The instance is likely still alive (executor side): defer the
            // delete past this process's exit. `cmd /c` receives the whole
            // line as one quoted argument — its own quote handling strips
            // the outer pair before running it.
            let helper =
                format!("timeout /t 5 /nobreak >nul & {SCHTASKS_EXE} /delete /tn {task} /f");
            match crate::command(CMD_EXE)
                .args(["/c", &helper])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                Ok(_) => logged(format!(
                    "[jobs] task {task} delete deferred to a detached helper ({reason}); the \
                     EndBoundary backstop reaps it otherwise"
                )),
                Err(error) => logged(format!(
                    "[jobs] task {task} delete failed ({reason}) and the deferred helper \
                     refused to spawn ({error}); the EndBoundary backstop reaps it"
                )),
            }
        }
    }
}

// agent-mail is a runtime-free std binary; the smol-preferring lint targets async gpui code.
#[allow(clippy::disallowed_methods)]
pub(super) fn kill_tree(pid: u32) {
    kill_tree_after(pid, Duration::from_secs(5));
}

/// [`kill_tree`] with `grace` between SIGTERM and SIGKILL.
// agent-mail is a runtime-free std binary; the smol-preferring lint targets async gpui code.
#[allow(clippy::disallowed_methods)]
pub(super) fn kill_tree_after(pid: u32, grace: Duration) {
    #[cfg(not(unix))]
    let _ = grace;
    #[cfg(unix)]
    {
        // The job runs in its own process group (pgid = its pid).
        if let Ok(group) = libc::pid_t::try_from(pid) {
            // SAFETY: signalling a process group we created.
            unsafe {
                libc::kill(-group, libc::SIGTERM);
            }
            std::thread::sleep(grace);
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

#[cfg(test)]
mod tests {
    use super::*;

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

    // ── sprint!326 T9: the shell-operator sentinel ──

    #[test]
    fn the_operator_sentinel_refuses_every_bare_operator_word() {
        for operator in ["&&", "||", ";", "|", "&"] {
            let argv: Vec<String> = vec![
                "cargo".into(),
                "build".into(),
                operator.into(),
                "bash".into(),
                "guard.sh".into(),
            ];
            let refusal = shell_operator_refusal(&argv)
                .unwrap_or_else(|| panic!("{operator} as its own word must refuse"));
            assert!(refusal.contains("bare shell operator"), "{refusal}");
            assert!(refusal.contains("Single-quote"), "{refusal}");
        }
    }

    #[test]
    fn the_operator_sentinel_catches_the_bare_cd_fragment() {
        // The v2 incident: the rig ran a bare cd (exit-0 no-op) while the
        // real command ran locally — the tail is only the cd.
        let argv: Vec<String> = vec!["cd".into(), "i723-run-wt".into()];
        let refusal = shell_operator_refusal(&argv).expect("a bare cd fragment must refuse");
        assert!(refusal.contains("LEFT FRAGMENT"), "{refusal}");
        // Single element, same shape when it was quoted in isolation.
        let argv: Vec<String> = vec!["cd i723-run-wt".into()];
        assert!(
            shell_operator_refusal(&argv).is_none(),
            "a quoted whole command is the recipe itself — never refused"
        );
    }

    #[test]
    fn the_operator_sentinel_passes_the_documented_recipe_and_plain_args() {
        // The recipe: the whole command as ONE quoted argument — the
        // executor shells single-element commands ON THE RIG.
        let argv: Vec<String> =
            vec!["cargo build --workspace && bash scripts/guard_parallel.sh".into()];
        assert_eq!(shell_operator_refusal(&argv), None);
        // Operators INSIDE an argument are data (commit messages, patterns).
        let argv: Vec<String> = vec![
            "git".into(),
            "commit".into(),
            "-m".into(),
            "fix: a || b".into(),
        ];
        assert_eq!(shell_operator_refusal(&argv), None);
        // Plain multi-word commands.
        let argv: Vec<String> = vec!["cargo".into(), "build".into(), "--workspace".into()];
        assert_eq!(shell_operator_refusal(&argv), None);
        // A cd leading a REAL command that survived whole is legitimate:
        // it has more than the cd and its argument.
        let argv: Vec<String> = vec!["cd".into(), "app".into(), "&&".into(), "make".into()];
        let _ = shell_operator_refusal(&argv).expect("the operator word refuses first");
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
}
