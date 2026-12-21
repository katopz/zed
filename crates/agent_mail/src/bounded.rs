//! Child processes with a deadline that dies with its whole tree (issue 111).
//!
//! `Command::output()` waits forever, and abandoning a waiter (a channel
//! `recv_timeout`) leaves the child running: on the 4090 a 5-minute watch
//! tick piled up ~100 orphaned `git fetch`/`git show` processes over a week,
//! each holding pack handles that blocked `git gc`. Here the child runs in
//! its own process group (unix) so its helpers (`git-remote-https`,
//! `gc --auto`) die with it, and a missed deadline kills the tree.

use anyhow::{Context as _, Result};
use std::io::Read as _;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

/// One git step of a sync/branch-check job (fetch, rebase, merge): far past
/// any healthy run, short enough that a wedged step fails its job instead of
/// holding it until the job timeout.
pub(crate) const GIT_STEP_DEADLINE: Duration = Duration::from_secs(10 * 60);
/// How often a bounded child is polled for exit.
const POLL: Duration = Duration::from_millis(25);

/// Runs `command` to completion with piped stdout/stderr, or kills its
/// process tree once `deadline` passes and returns a `TimedOut` error.
/// stdin is closed: a bounded child must never wait on a terminal.
pub(crate) fn output(command: &mut Command, deadline: Duration) -> std::io::Result<Output> {
    run(command, None, deadline)
}

/// [`output`], with `input` written to the child's stdin (then closed) — for
/// batch protocols like `git cat-file --batch` that replace one spawn per item.
pub(crate) fn output_with_input(
    command: &mut Command,
    input: Vec<u8>,
    deadline: Duration,
) -> std::io::Result<Output> {
    run(command, Some(input), deadline)
}

// agent-mail is a runtime-free std binary; the smol-preferring lint targets async gpui code.
#[allow(clippy::disallowed_methods)]
fn run(
    command: &mut Command,
    input: Option<Vec<u8>>,
    deadline: Duration,
) -> std::io::Result<Output> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        command.process_group(0);
    }
    let stdin = match input {
        Some(_) => Stdio::piped(),
        None => Stdio::null(),
    };
    let mut child = command
        .stdin(stdin)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    // Fed on a thread: a child that fills its stdout before reading all of
    // stdin would deadlock a synchronous write.
    let feed = input.and_then(|input| {
        let mut pipe = child.stdin.take()?;
        Some(std::thread::spawn(move || {
            use std::io::Write as _;
            pipe.write_all(&input).ok();
        }))
    });
    // Drained on threads so a chatty child never blocks on a full pipe.
    let drain = |pipe: Option<Box<dyn std::io::Read + Send>>| {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Some(mut pipe) = pipe {
                pipe.read_to_end(&mut bytes).ok();
            }
            bytes
        })
    };
    let stdout = drain(child.stdout.take().map(|pipe| Box::new(pipe) as _));
    let stderr = drain(child.stderr.take().map(|pipe| Box::new(pipe) as _));
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if started.elapsed() >= deadline {
            kill_tree(child.id());
            child.kill().ok();
            child.wait().ok();
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("killed after {}s", deadline.as_secs()),
            ));
        }
        std::thread::sleep(POLL);
    };
    if let Some(feed) = feed {
        feed.join().ok();
    }
    Ok(Output {
        status,
        stdout: stdout.join().unwrap_or_default(),
        stderr: stderr.join().unwrap_or_default(),
    })
}

/// `git <args>` in `repo`, bounded by `deadline`: trimmed stdout on success,
/// an error naming the command (and the timeout, when it fired) otherwise.
pub(crate) fn git(repo: &Path, args: &[&str], deadline: Duration) -> Result<String> {
    git_with_env(repo, args, &[], deadline)
}

/// [`git`] with extra environment variables for the child (issue 148: a
/// bounded `GIT_SSH_COMMAND` for network steps).
pub(crate) fn git_with_env(
    repo: &Path,
    args: &[&str],
    envs: &[(&str, &str)],
    deadline: Duration,
) -> Result<String> {
    let output = output(
        crate::command("git")
            .args(args)
            .envs(envs.iter().copied())
            .current_dir(repo)
            // Nobody can answer a credential prompt from a scheduled task or
            // session 0 (issue 111): fail at once instead of at the deadline.
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GCM_INTERACTIVE", "never"),
        deadline,
    )
    .with_context(|| format!("git {args:?} in {}", repo.display()))?;
    anyhow::ensure!(
        output.status.success(),
        "git {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Kills the process group led by `pid` (unix) or the process tree rooted at
/// it (Windows), without a grace period.
// agent-mail is a runtime-free std binary; the smol-preferring lint targets async gpui code.
#[allow(clippy::disallowed_methods)]
fn kill_tree(pid: u32) {
    #[cfg(unix)]
    if let Ok(group) = libc::pid_t::try_from(pid) {
        // SAFETY: signalling the process group this module created at spawn.
        unsafe {
            libc::kill(-group, libc::SIGKILL);
        }
    }
    #[cfg(windows)]
    crate::command("taskkill")
        .args(["/T", "/F", "/PID", &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .ok();
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn a_child_past_its_deadline_dies_with_its_grandchildren() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("grandchild.pid");
        let started = Instant::now();
        let error = output(
            Command::new("sh")
                .arg("-c")
                .arg(format!("sleep 30 & echo $! > {}; wait", marker.display())),
            Duration::from_millis(300),
        )
        .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(5));
        let grandchild: u32 = std::fs::read_to_string(&marker)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        // The group kill is asynchronous to us; give the kernel a moment.
        let gone = (0..40).any(|_| {
            std::thread::sleep(Duration::from_millis(25));
            !crate::process_alive(grandchild)
        });
        assert!(gone, "grandchild {grandchild} outlived the deadline");
    }

    #[test]
    fn a_child_within_its_deadline_returns_its_output() {
        let output = output(
            Command::new("sh")
                .arg("-c")
                .arg("echo out; echo err >&2; exit 3"),
            Duration::from_secs(10),
        )
        .unwrap();
        assert_eq!(output.status.code(), Some(3));
        assert_eq!(output.stdout, b"out\n");
        assert_eq!(output.stderr, b"err\n");
    }
}
