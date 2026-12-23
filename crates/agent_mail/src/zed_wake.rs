//! Per-rig Zed wake (plan 053 follow-up): when mail sits unclaimed on this
//! rig and no Zed poller is live, launch Zed so its mail bridge can spawn or
//! resume the addressed thread. One tick per invocation, driven by a
//! scheduler: `agent-mail rig zed-wake --install` writes a launchd plist
//! (macOS) that ticks every minute; on other platforms run
//! `agent-mail rig zed-wake --once` from your own scheduler (e.g. Task
//! Scheduler on Windows).

use crate::relaunch::{self, QueueLauncher, RelaunchContext, RelaunchReport};
use crate::{ALL_NAME, ANY_NAME, MailMode, Mailroom, windows_task};
use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

fn watch_dir(mailroom: &Mailroom) -> PathBuf {
    mailroom.home().join("watch")
}

/// launchd appends every per-minute tick to `zed-wake.log` and never rotates
/// it (issue 126: 30 MB on amo). Past this size the tick rolls it to `.1`.
const LOG_ROLL_BYTES: u64 = 4 * 1024 * 1024;

/// Rolls `watch/zed-wake.log` to `zed-wake.log.1` once it passes
/// [`LOG_ROLL_BYTES`], keeping one previous generation. launchd reopens
/// the path on the next spawn, so the rename needs no signal.
pub fn roll_log(mailroom: &Mailroom) -> Result<()> {
    let log = watch_dir(mailroom).join("zed-wake.log");
    let Ok(metadata) = fs::metadata(&log) else {
        return Ok(());
    };
    if metadata.len() > LOG_ROLL_BYTES {
        fs::rename(&log, log.with_extension("log.1"))
            .with_context(|| format!("rolling {}", log.display()))?;
    }
    Ok(())
}

pub const LAUNCHD_LABEL: &str = "dev.agent-mail.zed-wake";
/// Overrides the launch command (space-separated argv), e.g.
/// `AGENT_MAIL_WAKE_COMMAND="open -ga Zed"` on a rig running a different app.
pub const WAKE_COMMAND_ENV: &str = "AGENT_MAIL_WAKE_COMMAND";
/// Mail younger than this is left alone: a live Zed poller claims it within a
/// second, and a just-sent message should not yank an editor up mid-delivery.
const GRACE: Duration = Duration::from_secs(2 * 60);
/// At most one wake this often (state survives ticks via a JSON file): the
/// launch is a whole editor, not a per-thread action.
const COOLDOWN: Duration = Duration::from_secs(10 * 60);

#[derive(Debug, Default, Serialize, Deserialize)]
struct WakeState {
    last_launch: Option<String>,
}

#[derive(Debug)]
pub struct WakeReport {
    /// Inboxes that qualified for a wake, whether or not one was launched.
    pub candidates: Vec<String>,
    pub woke: bool,
    /// The dead-session relaunch pass (issue 096 A(ii)); `None` when it
    /// could not run (logged) or was not wired in.
    pub relaunch: Option<RelaunchReport>,
}

/// One watcher pass. Wakes only when this rig has no fresh live entry: a
/// running Zed either claims the mail itself (spawn/resume on) or has the
/// setting off, and launching it again changes nothing.
pub fn tick(mailroom: &Mailroom, now: chrono::DateTime<chrono::Utc>) -> Result<WakeReport> {
    let launcher = QueueLauncher { mailroom };
    let context = RelaunchContext::from_env(mailroom, &launcher)
        .map_err(|error| eprintln!("zed-wake: relaunch pass unavailable: {error:#}"))
        .ok();
    tick_impl(mailroom, now, None, context.as_ref())
}

/// Test-only entry: injects the launch outcome (issue 085) without any
/// global state, so parallel tests cannot steal each other's stub.
#[cfg(test)]
fn tick_with_launch_stub(
    mailroom: &Mailroom,
    now: chrono::DateTime<chrono::Utc>,
    launch_stub: Option<bool>,
) -> Result<WakeReport> {
    tick_impl(mailroom, now, launch_stub, None)
}

fn tick_impl(
    mailroom: &Mailroom,
    now: chrono::DateTime<chrono::Utc>,
    launch_stub: Option<bool>,
    relaunch_context: Option<&RelaunchContext<'_>>,
) -> Result<WakeReport> {
    // Issue 150: a waiter that claimed for a CLI which then died leaves the
    // row in delivering/, where no pending scan below would see it.
    mailroom.recover_orphaned_deliveries();
    // Before the live-Zed early return: external Claude sessions write no
    // live entry, so a running Zed must never block their relaunch.
    let relaunch = relaunch_context.and_then(|context| {
        relaunch::pass(mailroom, context, now)
            .map_err(|error| eprintln!("zed-wake: relaunch pass failed: {error:#}"))
            .ok()
    });
    // Issue 143: idle Claude Code waiters write live entries too; only a
    // Zed-written entry (native or Zed-hosted Codex) proves Zed is running.
    if mailroom
        .live_agents()
        .iter()
        .any(|agent| agent.provider != crate::census::Provider::Claude)
    {
        return Ok(WakeReport {
            candidates: Vec::new(),
            woke: false,
            relaunch,
        });
    }
    let candidates: Vec<String> = mailroom
        .pending_names()
        .into_iter()
        .filter(|name| name != ANY_NAME && name != ALL_NAME)
        .filter(|name| {
            mailroom
                .peek(std::slice::from_ref(name))
                .iter()
                .any(|envelope| envelope.mode != MailMode::Fyi && is_past_grace(envelope, now))
        })
        .collect();
    if candidates.is_empty() {
        return Ok(WakeReport {
            candidates,
            woke: false,
            relaunch,
        });
    }
    let state_path = state_path(mailroom);
    let state: WakeState = fs::read(&state_path)
        .ok()
        .and_then(|text| serde_json::from_slice(&text).ok())
        .unwrap_or_default();
    if let Some(last) = state
        .last_launch
        .as_deref()
        .and_then(|last| chrono::DateTime::parse_from_rfc3339(last).ok())
        .map(|last| last.with_timezone(&chrono::Utc))
        && now - last < chrono::Duration::from_std(COOLDOWN).unwrap()
    {
        return Ok(WakeReport {
            candidates,
            woke: false,
            relaunch,
        });
    }
    let launched = match launch(&candidates, launch_stub) {
        Ok(()) => true,
        // The promotion already happened (tick's inbox scan promotes due
        // mail as a side effect): a missing launch command — the Windows
        // default — must not fail the whole tick, or the driver task errors
        // every minute and the promoted mail is reported as lost (issue 072).
        Err(error) => {
            eprintln!("zed-wake: due mail promoted, but not launching: {error:#}");
            false
        }
    };
    if launched {
        fs::create_dir_all(state_path.parent().context("zed-wake state dir")?)?;
        fs::write(
            &state_path,
            serde_json::to_string(&WakeState {
                last_launch: Some(now.to_rfc3339()),
            })?,
        )?;
    }
    Ok(WakeReport {
        candidates,
        woke: launched,
        relaunch,
    })
}

fn state_path(mailroom: &Mailroom) -> PathBuf {
    watch_dir(mailroom).join("zed-wake.json")
}

fn grace() -> chrono::Duration {
    chrono::Duration::from_std(GRACE).unwrap()
}

/// Unparseable stamps count as old mail: the mailroom delivers rather than
/// drops on unparsable times too.
fn is_past_grace(envelope: &crate::Envelope, now: chrono::DateTime<chrono::Utc>) -> bool {
    chrono::DateTime::parse_from_rfc3339(&envelope.sent_at)
        .map(|sent| now - sent.with_timezone(&chrono::Utc) >= grace())
        .unwrap_or(true)
}

/// agent-mail is a runtime-free std binary; the smol-preferring lint targets
/// async gpui code.
#[allow(clippy::disallowed_methods)]
fn launch(candidates: &[String], launch_stub: Option<bool>) -> Result<()> {
    // Issue 085: the test seam rides the call chain as a value (never a
    // process-global): when armed, `launch` neither resolves the environment
    // nor spawns anything - it reports the armed outcome instead, so a
    // fixture can exercise the wake and the failed-launch postures without
    // ever starting a real editor (the 084 run spawned the box's configured
    // `AGENT_MAIL_WAKE_COMMAND` from inside `cargo test`).
    if let Some(launches) = launch_stub {
        return match launches {
            true => Ok(()),
            false => bail!("launch stub: injected failure (issue 085)"),
        };
    }
    let argv = launch_argv()?;
    println!(
        "zed-wake: launching {:?} for {}",
        argv,
        candidates.join(", ")
    );
    crate::command(&argv[0])
        .args(&argv[1..])
        .spawn()
        .context("launching Zed")?;
    Ok(())
}

fn launch_argv() -> Result<Vec<String>> {
    if let Ok(command) = std::env::var(WAKE_COMMAND_ENV) {
        let argv: Vec<String> = command.split_whitespace().map(str::to_string).collect();
        if argv.is_empty() {
            bail!("{WAKE_COMMAND_ENV} is set but empty");
        }
        return Ok(argv);
    }
    #[cfg(target_os = "macos")]
    return Ok(vec!["open".into(), "-ga".into(), "Zed Dev".into()]);
    #[cfg(not(target_os = "macos"))]
    bail!(
        "no default Zed wake command on this platform; set {WAKE_COMMAND_ENV} to a space-separated argv"
    )
}

/// Registers the Task Scheduler driver on Windows (issue 072): one
/// `rig zed-wake --once` tick per minute, forever. Also the self-heal target
/// — every scheduled delivery re-runs this overwrite.
pub fn install_windows_driver() -> Result<()> {
    if let Err(error) = crate::jobs::require_standalone() {
        anyhow::bail!(
            "{error}; the wake driver must run the standalone agent-mail, \
             not the embedding host"
        );
    }
    windows_task::ensure_zed_wake_driver()
}

/// Writes a launchd plist that ticks [`tick`] every minute (macOS).
pub fn install_launchd(mailroom: &Mailroom) -> Result<PathBuf> {
    if let Err(error) = crate::jobs::require_standalone() {
        anyhow::bail!(
            "{error}; the launchd plist must run the standalone agent-mail, not the embedding host"
        );
    }
    let binary = std::env::current_exe()?;
    let home = std::env::var("HOME").context("HOME unset")?;
    fs::create_dir_all(watch_dir(mailroom))?;
    let log = watch_dir(mailroom).join("zed-wake.log");
    let plist = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{LAUNCHD_LABEL}</string>
  <key>ProgramArguments</key>
  <array><string>{}</string><string>rig</string><string>zed-wake</string><string>--once</string></array>
  <key>StartInterval</key><integer>60</integer>
  <key>ThrottleInterval</key><integer>10</integer>
  <key>AbandonProcessGroup</key><true/>
  <key>EnvironmentVariables</key>
  <dict>
    <key>HOME</key><string>{home}</string>
    <key>PATH</key><string>{home}/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin</string>
  </dict>
  <key>StandardOutPath</key><string>{}</string>
  <key>StandardErrorPath</key><string>{}</string>
</dict>
</plist>
"#,
        binary.display(),
        log.display(),
        log.display()
    );
    let path = PathBuf::from(&home)
        .join("Library/LaunchAgents")
        .join(format!("{LAUNCHD_LABEL}.plist"));
    fs::create_dir_all(path.parent().context("plist dir")?)?;
    fs::write(&path, plist)?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Address;
    use std::path::Path;

    fn room(dir: &Path) -> Mailroom {
        let room = Mailroom::new(dir.to_path_buf());
        room.init("m3").unwrap();
        room
    }

    fn send_mail(room: &Mailroom, name: &str, body: &str) {
        let to = Address::parse(&format!("{name}@m3")).unwrap();
        let envelope = room
            .compose(&to, "peer@m3", body.to_string(), None)
            .unwrap();
        room.send(&envelope).unwrap();
    }

    #[test]
    fn roll_log_keeps_small_logs_and_rolls_big_ones() {
        let dir = tempfile::tempdir().unwrap();
        let room = room(dir.path());
        roll_log(&room).unwrap();
        fs::create_dir_all(watch_dir(&room)).unwrap();
        let log = watch_dir(&room).join("zed-wake.log");
        fs::write(&log, b"small").unwrap();
        roll_log(&room).unwrap();
        assert!(log.exists(), "a small log stays put");
        fs::write(&log, vec![b'x'; LOG_ROLL_BYTES as usize + 1]).unwrap();
        roll_log(&room).unwrap();
        assert!(!log.exists());
        assert!(watch_dir(&room).join("zed-wake.log.1").exists());
    }

    #[test]
    fn wakes_for_orphan_mail_past_grace() {
        let dir = tempfile::tempdir().unwrap();
        let room = room(dir.path());
        send_mail(&room, "task-foo", "run me on a rig with Zed closed");
        let now = chrono::Utc::now();

        // Fresh mail: a running Zed might still claim it, so hold off.
        assert!(!tick_with_launch_stub(&room, now, None).unwrap().woke);
        // Past grace with no live Zed: wake. The stub (issue 085) stands in
        // for the resolved launch command, so this holds on every platform
        // and the fixture never spawns a real editor - a box with
        // AGENT_MAIL_WAKE_COMMAND configured used to get its editor launched
        // from inside `cargo test`, and the env-driven `woke` read red here.
        let wake_tick = tick_with_launch_stub(&room, now + grace(), Some(true)).unwrap();
        assert!(wake_tick.woke, "{wake_tick:?}");
        // The launch arms the cooldown; the next past-grace tick within
        // COOLDOWN suppresses.
        assert_eq!(
            tick_with_launch_stub(&room, now + grace() + grace(), None)
                .unwrap()
                .woke,
            false,
            "the launch did not arm the cooldown"
        );
    }

    #[test]
    fn a_failed_launch_promotes_without_waking_or_arming_the_cooldown() {
        let dir = tempfile::tempdir().unwrap();
        let room = room(dir.path());
        send_mail(&room, "task-foo", "run me on a rig with Zed closed");
        let now = chrono::Utc::now();

        // The issue 072 posture, hermetically: a platform (or box) without
        // a launch command still ticks Ok - the promotion already happened,
        // `woke` stays false, and the cooldown never arms, so the next
        // past-grace tick tries again instead of waiting out the window.
        let report = tick_with_launch_stub(&room, now + grace(), Some(false)).unwrap();
        assert!(!report.woke, "{report:?}");
        assert_eq!(report.candidates, vec!["task-foo".to_string()]);
        let again =
            tick_with_launch_stub(&room, now + grace() + grace() + grace(), Some(false)).unwrap();
        assert!(!again.woke, "the tick must stay fail-loud-quiet, not error");
        assert_eq!(again.candidates, vec!["task-foo".to_string()]);
    }

    #[test]
    fn never_wakes_when_a_live_entry_exists() {
        let dir = tempfile::tempdir().unwrap();
        let room = room(dir.path());
        send_mail(&room, "task-foo", "a Zed is running here");
        room.write_live_entry(
            "zed-abcd1234",
            "idle",
            "thread",
            crate::census::Provider::Glm,
        );
        assert!(
            !tick_with_launch_stub(&room, chrono::Utc::now() + grace(), None)
                .unwrap()
                .woke
        );
    }

    #[test]
    fn a_claude_waiter_entry_does_not_read_as_a_running_zed() {
        // Issue 143: idle Claude Code waiters advertise themselves for
        // `*@rig` routing, but they never deliver native mail.
        let dir = tempfile::tempdir().unwrap();
        let room = room(dir.path());
        send_mail(&room, "task-foo", "run me on a rig with Zed closed");
        room.write_live_entry(
            "claude-idle",
            "idle",
            "thread",
            crate::census::Provider::Claude,
        );
        let report =
            tick_with_launch_stub(&room, chrono::Utc::now() + grace(), Some(true)).unwrap();
        assert!(report.woke, "{report:?}");
    }

    struct CountingLauncher(std::cell::Cell<usize>);

    impl crate::relaunch::JobLauncher for CountingLauncher {
        fn launch(&self, _spec: &crate::jobs::JobSpec) -> Result<crate::relaunch::LaunchOutcome> {
            self.0.set(self.0.get() + 1);
            Ok(crate::relaunch::LaunchOutcome::Queued)
        }
    }

    #[test]
    fn relaunch_pass_runs_even_while_a_zed_is_live() {
        use crate::session_record::{ClaimerProbe, SessionEvent, SessionSighting, SessionStore};
        let dir = tempfile::tempdir().unwrap();
        let room = room(&dir.path().join("mail"));
        room.write_live_entry(
            "zed-abcd1234",
            "idle",
            "thread",
            crate::census::Provider::Glm,
        );
        let cwd = dir.path().display().to_string();
        // The provider-binary pre-flight (issue 1284) resolves the recorded
        // path like the executor's spawn would — the fixture writes a real
        // file.
        let claude_bin = dir.path().join("bin/claude");
        std::fs::create_dir_all(claude_bin.parent().unwrap()).unwrap();
        std::fs::write(&claude_bin, "#!/bin/sh\n").unwrap();
        let names = vec!["claude-ext".to_string()];
        SessionStore::for_mailroom(&room)
            .record(
                &SessionSighting {
                    session_id: "sid-ext",
                    names: &names,
                    cwd: &cwd,
                    entrypoint: Some("sdk-ts"),
                    pid: Some(11),
                    event: SessionEvent::Stop,
                },
                chrono::Utc::now(),
            )
            .unwrap();
        let to = Address::parse("claude-ext@m3").unwrap();
        let mut wake = room
            .compose(&to, "claude-ext@m3", "wake up".to_string(), None)
            .unwrap();
        wake.deliver_at = Some((chrono::Utc::now() - chrono::Duration::minutes(5)).to_rfc3339());
        room.send(&wake).unwrap();
        let launcher = CountingLauncher(std::cell::Cell::new(0));
        let dead = |_pid: u32| false;
        let context = RelaunchContext {
            store: SessionStore::for_mailroom(&room),
            probe: ClaimerProbe {
                claude_sessions_dir: dir.path().join("claude-sessions"),
                waiters_dir: room.home().join("waiters"),
                process_alive: &dead,
            },
            claude_bin: claude_bin.display().to_string(),
            launcher: &launcher,
            max_per_tick: 2,
        };
        let report = tick_impl(&room, chrono::Utc::now(), Some(false), Some(&context)).unwrap();
        assert!(!report.woke, "a live Zed still suppresses the Zed launch");
        assert_eq!(
            launcher.0.get(),
            1,
            "but not the external relaunch: {report:?}"
        );
        assert_eq!(
            report.relaunch.map(|relaunch| relaunch.launched.len()),
            Some(1)
        );
    }

    #[test]
    fn fyi_only_mail_never_wakes() {
        let dir = tempfile::tempdir().unwrap();
        let room = room(dir.path());
        let to = Address::parse("task-quiet@m3").unwrap();
        let mut envelope = room
            .compose(&to, "peer@m3", "heads up".to_string(), None)
            .unwrap();
        envelope.mode = MailMode::Fyi;
        room.send(&envelope).unwrap();
        assert!(
            !tick_with_launch_stub(&room, chrono::Utc::now() + grace(), None)
                .unwrap()
                .woke
        );
    }
}
