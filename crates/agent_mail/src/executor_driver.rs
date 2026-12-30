//! The macOS executor driver (issue 158): executors and kickers started as
//! plain children of a scheduler that itself came from an ended ssh login
//! inherit that login's lost local-network context — macOS ties LAN access
//! to the responsible process, and an orphaned `sshd-session` child has
//! none (`nehelper: Could not find bundle ID or display name for app:
//! com.apple.sshd-session`), so the job cannot reach the boxes it was
//! booked against (riir-infer 1263 T4b lost three cells to it). The fix is
//! the macOS mirror of the Windows arm's schtasks one-shot (issues
//! 069/072): a per-user LaunchAgent whose program is `agent-mail rig kick`
//! runs in launchd's GUI-domain context — full LAN access, verified by
//! probe — and every executor it spawns inherits that context. The
//! scheduler (whatever its own context) only ever asks launchd to kick the
//! driver; the driver drains the queue through the normal admission path.
//!
//! `ProcessType` is `Interactive`: the driver admits timing-grade benchmark
//! cells, and launchd's default (`Standard`) applies light CPU/IO throttling
//! that has no place in a measured posture (katgpt-rs-61's review of the
//! first cut; the first installed cells still carry a launchd-vs-direct
//! comparison obligation — see issue 158's record).
//!
//! Install is implicit and idempotent: the first macOS spawn writes the
//! plist (only when its content differs) and bootstraps it into the gui
//! domain if not yet loaded. Linux keeps the direct spawn — the
//! responsible-process loss is a macOS privacy behavior.

use anyhow::{Context as _, Result};
use std::fs;
use std::path::{Path, PathBuf};

/// The macOS spawn handoff (issue 158): the claim was rolled back and the
/// launchd executor driver is the admitted starter — `spawn_executor` turns
/// this into a kickstart + success, any other caller sees a typed error.
#[derive(Debug)]
pub struct ExecutorViaDriver {
    pub id: Option<String>,
}

impl std::fmt::Display for ExecutorViaDriver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "spawned via the launchd executor driver (issue 158)")
    }
}

impl std::error::Error for ExecutorViaDriver {}

/// The launchd label; the plist lives at
/// `~/Library/LaunchAgents/<LABEL>.plist`, loaded into [`session_domain`].
pub const LAUNCHD_LABEL: &str = "dev.agent-mail.executor";

/// The plist body for the executor driver: on demand only (`RunAtLoad`
/// false, `KeepAlive` false) — instances are started per drain via
/// `launchctl kickstart -k`, which also replaces a wedged previous one
/// (the same end-then-run shape the Windows arm uses for its fixed-name
/// task). `AbandonProcessGroup` mirrors the zed-wake driver so the kicker's
/// own children are not killed by launchd when the driver instance exits.
/// `Background` beside the default `Aqua`: an Aqua-only agent cannot load on a
/// rig with nobody logged in at the screen.
pub fn plist_body(binary: &Path, home: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{LAUNCHD_LABEL}</string>
  <key>ProgramArguments</key>
  <array><string>{}</string><string>rig</string><string>kick</string></array>
  <key>RunAtLoad</key><false/>
  <key>KeepAlive</key><false/>
  <key>AbandonProcessGroup</key><true/>
  <key>ProcessType</key><string>Interactive</string>
  <key>LimitLoadToSessionType</key>
  <array><string>Aqua</string><string>Background</string></array>
  <key>EnvironmentVariables</key>
  <dict>
    <key>HOME</key><string>{home}</string>
    <key>PATH</key><string>{home}/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin</string>
  </dict>
  <key>StandardOutPath</key><string>{home}/.agent-mail/jobs/logs/executor-driver.log</string>
  <key>StandardErrorPath</key><string>{home}/.agent-mail/jobs/logs/executor-driver.log</string>
</dict>
</plist>
"#,
        binary.display()
    )
}

/// The plist's path for `home`.
pub fn plist_path(home: &str) -> PathBuf {
    Path::new(home)
        .join("Library/LaunchAgents")
        .join(format!("{LAUNCHD_LABEL}.plist"))
}

/// Writes the plist when missing or stale (content compared, not mtime — a
/// binary move must win over an old file even at the same second) and
/// bootstraps it into `domain` when not yet loaded there. Returns the path.
pub fn ensure_installed(binary: &Path, home: &str, domain: &str) -> Result<PathBuf> {
    let path = plist_path(home);
    fs::create_dir_all(path.parent().context("plist dir")?)?;
    let body = plist_body(binary, home);
    if fs::read_to_string(&path)
        .map(|stale| stale != body)
        .unwrap_or(true)
    {
        fs::write(&path, &body)?;
    }
    if !launchctl(&["print", &format!("{domain}/{LAUNCHD_LABEL}")])? {
        // A concurrent submitter may load it first; the kickstart is the judge.
        launchctl(&["bootstrap", domain, &path.display().to_string()])?;
    }
    Ok(path)
}

/// Whether this process IS the driver: launchd exports the label to the
/// service it starts, and macOS resets the variable to `0` in that service's
/// children (measured 2026-12-28), so an executor still hands off. The driver
/// already has the launchd context and spawns executors itself. Handing the spawn
/// back would `kickstart -k` the driver from inside the driver: it kills
/// itself before any job starts, on every pass (amo's queue started nothing
/// from 20:50 on 2026-12-28 until this check landed).
pub fn in_driver_context(service_name: Option<&str>) -> bool {
    service_name == Some(LAUNCHD_LABEL)
}

/// What to do when a driver instance is already running.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IfRunning {
    /// Leave it: its next pass admits the job. Replacing it here would restart
    /// its 20 s wait, so frequent scheduler passes could starve the queue.
    Keep,
    /// Kill and restart it: the caller found the kicker dead or hung.
    Replace,
}

fn kickstart_args(service: &str, if_running: IfRunning) -> Vec<&str> {
    match if_running {
        IfRunning::Keep => vec!["kickstart", service],
        IfRunning::Replace => vec!["kickstart", "-k", service],
    }
}

/// Starts one driver instance in `domain`.
pub fn kickstart(domain: &str, if_running: IfRunning) -> Result<()> {
    let service = format!("{domain}/{LAUNCHD_LABEL}");
    anyhow::ensure!(
        launchctl(&kickstart_args(&service, if_running))?,
        "launchctl kickstart {service} exited non-zero"
    );
    Ok(())
}

/// Runs `launchctl` quietly; whether it succeeded.
// agent-mail is a runtime-free std binary; the smol-preferring lint targets async gpui code.
#[allow(clippy::disallowed_methods)]
pub(crate) fn launchctl(args: &[&str]) -> Result<bool> {
    Ok(crate::command("launchctl")
        .args(args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .with_context(|| format!("launchctl {} failed to run", args.join(" ")))?
        .success())
}

/// The launchd domain this user's agents load into. `gui/<uid>` exists only
/// while somebody is logged in at the screen; a headless rig (bmo) has
/// `user/<uid>` alone, and every job start failed there until 2026-12-30.
pub(crate) fn session_domain() -> Result<String> {
    #[cfg(unix)]
    // SAFETY: getuid has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    #[cfg(not(unix))]
    let uid = 0;
    let gui = format!("gui/{uid}");
    let has_gui = launchctl(&["print", &gui])?;
    Ok(domain_for(uid, has_gui))
}

fn domain_for(uid: u32, has_gui: bool) -> String {
    let kind = if has_gui { "gui" } else { "user" };
    format!("{kind}/{uid}")
}

/// T1 (issue 158): the launch context an executor was born into, from the
/// process table — the parent chain up to four hops, named by its top
/// ancestor. `launchd` = the good GUI-domain context; an `sshd`-rooted
/// chain is the risk class the record exists to expose. `None` when the
/// table cannot answer (the ps parse fails) — a record field, never a
/// gate.
pub fn launcher_chain(rows: &[crate::rig::ProcessRow], own_pid: u32) -> Option<String> {
    let mut cursor = own_pid;
    let mut names = Vec::new();
    for _ in 0..4 {
        let row = rows.iter().find(|row| row.pid == cursor)?;
        names.push(row.name.clone());
        // The top ancestor has no parent — the chain is complete, not broken.
        let Some(parent) = row
            .parent
            .filter(|parent| *parent != cursor && *parent != 0)
        else {
            break;
        };
        cursor = parent;
    }
    let top = names.last()?.clone();
    let risk = names.iter().any(|name| name.contains("sshd"));
    Some(if risk {
        format!("{top} (sshd-rooted)")
    } else {
        top
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plist_names_the_binary_and_runs_kick() {
        let body = plist_body(Path::new("/Users/k/.cargo/bin/agent-mail"), "/Users/k");
        assert!(body.contains("<string>/Users/k/.cargo/bin/agent-mail</string>"));
        assert!(body.contains("<string>rig</string>"));
        assert!(body.contains("<string>kick</string>"));
        assert!(body.contains(LAUNCHD_LABEL));
        // on demand only: launchctl kickstart is the starter
        assert!(body.contains("<false/>"));
        assert!(body.contains("AbandonProcessGroup"));
    }

    #[test]
    fn plist_changes_when_the_binary_moves() {
        let a = plist_body(Path::new("/old/agent-mail"), "/Users/k");
        let b = plist_body(Path::new("/new/agent-mail"), "/Users/k");
        assert_ne!(a, b, "a binary move must win over a stale plist");
    }

    #[test]
    fn plist_is_interactive_and_ondemand() {
        let body = plist_body(Path::new("/Users/k/.cargo/bin/agent-mail"), "/Users/k");
        // katgpt-rs-61's review point 1: launchd's default ProcessType
        // (Standard) applies light CPU/IO throttling — a benchmark fleet's
        // driver must ask for Interactive explicitly.
        assert!(body.contains("<key>ProcessType</key><string>Interactive</string>"));
        // katgpt-rs-61's review point 2: kickstart -k replaces a running
        // driver; the plist must abandon the process group so an already-
        // admitted executor (own pgid, set by the payload spawn) survives it.
        assert!(body.contains("AbandonProcessGroup"));
    }

    #[test]
    fn only_the_driver_itself_spawns_directly() {
        assert!(in_driver_context(Some(LAUNCHD_LABEL)));
        // A plain shell, another agent-mail service and an executor hand off.
        assert!(!in_driver_context(None));
        assert!(!in_driver_context(Some("dev.agent-mail.watch")));
        assert!(!in_driver_context(Some("0")));
    }

    #[test]
    fn a_job_handoff_never_kills_a_running_driver() {
        assert_eq!(
            kickstart_args("gui/501/x", IfRunning::Keep),
            ["kickstart", "gui/501/x"]
        );
        assert_eq!(
            kickstart_args("gui/501/x", IfRunning::Replace),
            ["kickstart", "-k", "gui/501/x"]
        );
    }

    #[test]
    fn a_rig_with_nobody_at_the_screen_uses_the_user_domain() {
        assert_eq!(domain_for(501, true), "gui/501");
        assert_eq!(domain_for(501, false), "user/501");
        let body = plist_body(Path::new("/Users/k/.cargo/bin/agent-mail"), "/Users/k");
        assert!(body.contains("<array><string>Aqua</string><string>Background</string></array>"));
    }

    #[test]
    fn plist_path_lives_in_launch_agents() {
        let path = plist_path("/Users/k");
        assert_eq!(
            path,
            Path::new("/Users/k/Library/LaunchAgents/dev.agent-mail.executor.plist")
        );
    }

    #[test]
    fn launcher_chain_names_launchd_for_a_gui_birth() {
        let rows = vec![
            row(1, None, "launchd"),
            row(42, Some(1), "fleet-web"),
            row(99, Some(42), "agent-mail"),
        ];
        assert_eq!(
            launcher_chain(&rows, 99).as_deref(),
            Some("launchd"),
            "a GUI-domain birth reads launchd — the good context"
        );
    }

    #[test]
    fn launcher_chain_names_the_sshd_risk_class() {
        let rows = vec![
            row(1, None, "launchd"),
            row(7, Some(1), "sshd-session"),
            row(9, Some(7), "sh"),
            row(99, Some(9), "agent-mail"),
        ];
        assert_eq!(
            launcher_chain(&rows, 99).as_deref(),
            Some("launchd (sshd-rooted)"),
            "an sshd-rooted chain carries the risk marker even when launchd tops it"
        );
    }

    #[test]
    fn launcher_chain_is_none_when_the_table_cannot_answer() {
        let rows = vec![row(1, None, "launchd")];
        assert_eq!(launcher_chain(&rows, 99), None);
    }

    fn row(pid: u32, parent: Option<u32>, name: &str) -> crate::rig::ProcessRow {
        crate::rig::ProcessRow {
            pid,
            parent,
            group: None,
            name: name.into(),
            cpu_pct: 0.0,
            rss_bytes: 0,
            cputime_min: 0.0,
            command: name.into(),
        }
    }
}
