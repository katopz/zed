//! Codex (ChatGPT plan) usage for its rate-limit windows.
//!
//! Zed drives Codex through the external `codex-acp` agent server, which
//! forwards token usage but drops the `rate_limits` snapshot Codex receives
//! with every turn. Codex itself persists that snapshot in its session
//! rollout files (`token_count` events), so the windows are read from disk:
//! no network request, no access to Codex's credentials, and no shared
//! endpoint rate limit to trip. The trade-off is freshness — the numbers are
//! as of the last Codex turn on this machine, which the tooltip says.
//!
//! Plans differ in which windows they carry (a 5-hour primary plus weekly
//! secondary, or a weekly primary alone), so windows are identified by their
//! length, never by the primary/secondary slot.

use crate::claude_usage::UsageWindow;
use anyhow::{Context as _, Result};
use chrono::{DateTime, Utc};
use gpui::{App, AppContext as _, Context, Entity, Global, Task};
use serde::Deserialize;
use std::{
    io::{Read as _, Seek as _, SeekFrom},
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

/// Reading a few file tails is cheap, and a turn's snapshot should show up
/// promptly after it lands.
const POLL_INTERVAL: Duration = Duration::from_secs(30);
/// Rollouts live under `sessions/YYYY/MM/DD/`, but a resumed session keeps
/// appending to the file in its original day directory, so the newest
/// snapshot is found by modification time across recent days rather than by
/// path order. A week covers the longest window Codex reports.
const CANDIDATE_DAY_DIRECTORIES: usize = 7;
/// A freshly started session has no `token_count` event yet, so the newest
/// file alone is often empty of snapshots.
const CANDIDATE_FILES: usize = 4;
/// `token_count` events recur every turn; the tail of a rollout always holds
/// the latest one without reading multi-megabyte histories.
const TAIL_BYTES: u64 = 512 * 1024;
/// Codex keys its own account-wide limit `codex`; other ids are per-feature
/// limits that would mislabel the rings.
const CODEX_LIMIT_ID: &str = "codex";

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CodexWindow {
    pub minutes: u32,
    pub usage: UsageWindow,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CodexUsage {
    /// Shortest window first.
    pub windows: Vec<CodexWindow>,
    pub plan_type: Option<String>,
    /// When Codex recorded the snapshot, i.e. the end of its last turn.
    pub observed_at: Option<DateTime<Utc>>,
}

pub struct CodexUsageStore {
    usage: Option<CodexUsage>,
    _poll: Task<()>,
}

struct GlobalCodexUsageStore(Entity<CodexUsageStore>);

impl Global for GlobalCodexUsageStore {}

impl CodexUsageStore {
    /// Polling starts on the first call, so installs that never open a Codex
    /// thread never read Codex's session directory.
    pub fn global(cx: &mut App) -> Entity<Self> {
        if let Some(store) = cx.try_global::<GlobalCodexUsageStore>() {
            return store.0.clone();
        }

        let store = cx.new(|cx| Self {
            usage: None,
            // A test opening a Codex thread must not read the real home
            // directory.
            _poll: if cfg!(test) {
                Task::ready(())
            } else {
                Self::poll(cx)
            },
        });
        cx.set_global(GlobalCodexUsageStore(store.clone()));
        store
    }

    pub fn try_global(cx: &App) -> Option<Entity<Self>> {
        cx.try_global::<GlobalCodexUsageStore>()
            .map(|store| store.0.clone())
    }

    pub fn usage(&self) -> Option<&CodexUsage> {
        self.usage.as_ref()
    }

    fn poll(cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            let sessions_directory = codex_home().join("sessions");
            let mut reported_failure = false;
            loop {
                let result = cx
                    .background_spawn({
                        let sessions_directory = sessions_directory.clone();
                        async move { read_latest_usage(&sessions_directory) }
                    })
                    .await;

                match result {
                    Ok(Some(usage)) => {
                        reported_failure = false;
                        let applied = this.update(cx, |this, cx| {
                            if this.usage.as_ref() != Some(&usage) {
                                this.usage = Some(usage);
                                cx.notify();
                            }
                        });
                        if applied.is_err() {
                            return;
                        }
                    }
                    // No turn has recorded a snapshot yet (or Codex runs with
                    // an API key, which carries no plan windows).
                    Ok(None) => {}
                    Err(error) => {
                        if reported_failure {
                            log::debug!("could not read Codex usage: {error:#}");
                        } else {
                            log::warn!("could not read Codex usage: {error:#}");
                            reported_failure = true;
                        }
                    }
                }

                cx.background_executor().timer(POLL_INTERVAL).await;
            }
        })
    }
}

fn codex_home() -> PathBuf {
    match std::env::var_os("CODEX_HOME") {
        Some(home) if !home.is_empty() => PathBuf::from(home),
        _ => util::paths::home_dir().join(".codex"),
    }
}

fn read_latest_usage(sessions_directory: &Path) -> Result<Option<CodexUsage>> {
    if !sessions_directory.is_dir() {
        return Ok(None);
    }

    let mut newest: Option<CodexUsage> = None;
    for path in recent_rollouts(sessions_directory)? {
        let Some(usage) = read_rollout_tail(&path)
            .with_context(|| format!("reading Codex rollout {}", path.display()))?
            .as_deref()
            .and_then(latest_usage_in)
        else {
            continue;
        };
        if newest
            .as_ref()
            .is_none_or(|current| usage.observed_at > current.observed_at)
        {
            newest = Some(usage);
        }
    }
    Ok(newest)
}

/// The most recently modified rollout files across the newest day directories.
fn recent_rollouts(sessions_directory: &Path) -> Result<Vec<PathBuf>> {
    let mut day_directories = Vec::new();
    'years: for year in numbered_children_descending(sessions_directory)? {
        for month in numbered_children_descending(&year)? {
            for day in numbered_children_descending(&month)? {
                day_directories.push(day);
                if day_directories.len() == CANDIDATE_DAY_DIRECTORIES {
                    break 'years;
                }
            }
        }
    }

    let mut rollouts: Vec<(SystemTime, PathBuf)> = Vec::new();
    for directory in day_directories {
        for entry in std::fs::read_dir(&directory)
            .with_context(|| format!("listing {}", directory.display()))?
        {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if !name.starts_with("rollout-") || !name.ends_with(".jsonl") {
                continue;
            }
            let modified = entry.metadata()?.modified()?;
            rollouts.push((modified, entry.path()));
        }
    }

    rollouts.sort_by_key(|(modified, _)| std::cmp::Reverse(*modified));
    rollouts.truncate(CANDIDATE_FILES);
    Ok(rollouts.into_iter().map(|(_, path)| path).collect())
}

/// Children named by a number (`2026`, `12`, `05`), highest first.
fn numbered_children_descending(directory: &Path) -> Result<Vec<PathBuf>> {
    let mut children: Vec<(u32, PathBuf)> = std::fs::read_dir(directory)
        .with_context(|| format!("listing {}", directory.display()))?
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let number = entry.file_name().to_str()?.parse::<u32>().ok()?;
            entry.path().is_dir().then(|| (number, entry.path()))
        })
        .collect();
    children.sort_by_key(|(number, _)| std::cmp::Reverse(*number));
    Ok(children.into_iter().map(|(_, path)| path).collect())
}

fn read_rollout_tail(path: &Path) -> Result<Option<String>> {
    let mut file = std::fs::File::open(path)?;
    let length = file.metadata()?.len();
    let start = length.saturating_sub(TAIL_BYTES);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;

    // A tail that starts mid-file starts mid-line; drop the partial line so
    // it is not mistaken for a malformed event.
    let bytes = if start > 0 {
        match bytes.iter().position(|&byte| byte == b'\n') {
            Some(newline) => &bytes[newline + 1..],
            None => return Ok(None),
        }
    } else {
        &bytes[..]
    };
    Ok(Some(String::from_utf8_lossy(bytes).into_owned()))
}

/// The last account-wide snapshot in a rollout. Codex writes `null` when a
/// turn carried no limit headers, so earlier non-null snapshots still count.
fn latest_usage_in(contents: &str) -> Option<CodexUsage> {
    contents
        .lines()
        .rev()
        .filter(|line| line.contains("\"rate_limits\":{"))
        .find_map(|line| {
            let line: RolloutLine = serde_json::from_str(line).ok()?;
            let snapshot = line.payload?.rate_limits?;
            if snapshot
                .limit_id
                .as_deref()
                .is_some_and(|id| id != CODEX_LIMIT_ID)
            {
                return None;
            }
            let usage = snapshot.into_usage(line.timestamp);
            (!usage.windows.is_empty()).then_some(usage)
        })
}

#[derive(Deserialize)]
struct RolloutLine {
    timestamp: Option<DateTime<Utc>>,
    payload: Option<RolloutPayload>,
}

#[derive(Deserialize)]
struct RolloutPayload {
    rate_limits: Option<RateLimitSnapshot>,
}

#[derive(Deserialize)]
struct RateLimitSnapshot {
    limit_id: Option<String>,
    primary: Option<WindowSnapshot>,
    secondary: Option<WindowSnapshot>,
    plan_type: Option<String>,
}

#[derive(Deserialize)]
struct WindowSnapshot {
    used_percent: f64,
    window_minutes: Option<u32>,
    /// Unix seconds.
    resets_at: Option<i64>,
}

impl RateLimitSnapshot {
    fn into_usage(self, observed_at: Option<DateTime<Utc>>) -> CodexUsage {
        let mut windows: Vec<CodexWindow> = [self.primary, self.secondary]
            .into_iter()
            .flatten()
            .filter_map(WindowSnapshot::into_window)
            .collect();
        windows.sort_by_key(|window| window.minutes);
        CodexUsage {
            windows,
            plan_type: self.plan_type,
            observed_at,
        }
    }
}

impl WindowSnapshot {
    fn into_window(self) -> Option<CodexWindow> {
        // Without a length the ring could not be labeled truthfully.
        let minutes = self.window_minutes.filter(|&minutes| minutes > 0)?;
        Some(CodexWindow {
            minutes,
            usage: UsageWindow {
                // Codex reports whole percents and lets them exceed 100.
                used: (self.used_percent / 100.0).clamp(0.0, 1.0) as f32,
                resets_at: self
                    .resets_at
                    .and_then(|seconds| DateTime::from_timestamp(seconds, 0)),
            },
        })
    }
}

/// Compact ring label: `5h`, `7d`, `90m`.
pub fn short_window_label(minutes: u32) -> String {
    const MINUTES_PER_DAY: u32 = 24 * 60;
    if minutes.is_multiple_of(MINUTES_PER_DAY) {
        format!("{}d", minutes / MINUTES_PER_DAY)
    } else if minutes.is_multiple_of(60) {
        format!("{}h", minutes / 60)
    } else {
        format!("{minutes}m")
    }
}

/// Tooltip label: `5-hour`, `Weekly`, `Daily`, `3-day`.
pub fn long_window_label(minutes: u32) -> String {
    const MINUTES_PER_DAY: u32 = 24 * 60;
    match minutes {
        minutes if minutes == 7 * MINUTES_PER_DAY => "Weekly".to_string(),
        MINUTES_PER_DAY => "Daily".to_string(),
        minutes if minutes.is_multiple_of(MINUTES_PER_DAY) => {
            format!("{}-day", minutes / MINUTES_PER_DAY)
        }
        minutes if minutes.is_multiple_of(60) => format!("{}-hour", minutes / 60),
        minutes => format!("{minutes}-minute"),
    }
}

pub fn is_weekly(minutes: u32) -> bool {
    minutes == 7 * 24 * 60
}

#[cfg(test)]
mod tests {
    use super::*;

    const WEEKLY_ONLY: &str = r#"{"timestamp":"2026-12-15T03:52:58.202Z","ordinal":7,"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":10}},"rate_limits":{"limit_id":"codex","limit_name":null,"primary":{"used_percent":12.0,"window_minutes":10080,"resets_at":1797856069},"secondary":null,"credits":{"has_credits":false,"unlimited":false,"balance":null},"plan_type":"self_serve_business_prolite","rate_limit_reached_type":null}}}"#;

    #[test]
    fn test_reads_the_last_non_null_snapshot() {
        let contents = [
            r#"{"timestamp":"2026-12-15T03:00:00Z","type":"event_msg","payload":{"type":"token_count","rate_limits":{"limit_id":"codex","primary":{"used_percent":5.0,"window_minutes":10080,"resets_at":1797856069}}}}"#,
            WEEKLY_ONLY,
            r#"{"timestamp":"2026-12-15T04:00:00Z","type":"event_msg","payload":{"type":"token_count","rate_limits":null}}"#,
            r#"{"timestamp":"2026-12-15T04:00:01Z","type":"response_item","payload":{"type":"message"}}"#,
        ]
        .join("\n");

        let usage = latest_usage_in(&contents).unwrap();
        assert_eq!(
            usage.plan_type.as_deref(),
            Some("self_serve_business_prolite")
        );
        assert_eq!(
            usage.observed_at,
            Some("2026-12-15T03:52:58.202Z".parse().unwrap())
        );
        assert_eq!(usage.windows.len(), 1);
        assert_eq!(usage.windows[0].minutes, 10080);
        assert_eq!(usage.windows[0].usage.used, 0.12);
        assert_eq!(
            usage.windows[0].usage.resets_at,
            DateTime::from_timestamp(1797856069, 0)
        );
    }

    #[test]
    fn test_orders_windows_by_length_not_slot() {
        // A plan may report its weekly window as primary and 5-hour as
        // secondary, or the reverse; the rings always read shortest first.
        let line = r#"{"timestamp":"2026-12-15T03:00:00Z","payload":{"rate_limits":{"primary":{"used_percent":140.0,"window_minutes":10080},"secondary":{"used_percent":45.0,"window_minutes":300,"resets_at":1797856069}}}}"#;
        let usage = latest_usage_in(line).unwrap();
        let minutes: Vec<u32> = usage.windows.iter().map(|window| window.minutes).collect();
        assert_eq!(minutes, [300, 10080]);
        assert_eq!(usage.windows[0].usage.used, 0.45);
        assert_eq!(usage.windows[1].usage.used, 1.0);
        assert_eq!(usage.windows[1].usage.resets_at, None);
    }

    #[test]
    fn test_ignores_other_limits_and_unlabeled_windows() {
        let other_limit = r#"{"payload":{"rate_limits":{"limit_id":"codex_other","primary":{"used_percent":90.0,"window_minutes":300}}}}"#;
        assert_eq!(latest_usage_in(other_limit), None);

        let unlabeled = r#"{"payload":{"rate_limits":{"primary":{"used_percent":90.0}}}}"#;
        assert_eq!(latest_usage_in(unlabeled), None);

        assert_eq!(latest_usage_in("not json\n{\"rate_limits\":{"), None);
    }

    #[test]
    fn test_window_labels() {
        assert_eq!(short_window_label(300), "5h");
        assert_eq!(short_window_label(10080), "7d");
        assert_eq!(short_window_label(90), "90m");
        assert_eq!(long_window_label(300), "5-hour");
        assert_eq!(long_window_label(10080), "Weekly");
        assert_eq!(long_window_label(1440), "Daily");
        assert_eq!(long_window_label(4320), "3-day");
        assert_eq!(long_window_label(90), "90-minute");
        assert!(is_weekly(10080));
        assert!(!is_weekly(300));
    }

    #[test]
    fn test_finds_the_newest_snapshot_across_day_directories() {
        let sessions = tempfile::tempdir().unwrap();
        let older_day = sessions.path().join("2026/12/14");
        let newer_day = sessions.path().join("2026/12/15");
        std::fs::create_dir_all(&older_day).unwrap();
        std::fs::create_dir_all(&newer_day).unwrap();

        // A resumed session appends to its original day directory, so the
        // newest snapshot can live in an older directory.
        std::fs::write(
            older_day.join("rollout-resumed.jsonl"),
            r#"{"timestamp":"2026-12-15T05:00:00Z","payload":{"rate_limits":{"primary":{"used_percent":30.0,"window_minutes":10080}}}}"#,
        )
        .unwrap();
        std::fs::write(
            newer_day.join("rollout-older-turn.jsonl"),
            r#"{"timestamp":"2026-12-15T01:00:00Z","payload":{"rate_limits":{"primary":{"used_percent":10.0,"window_minutes":10080}}}}"#,
        )
        .unwrap();
        // A just-started session with no turn yet.
        std::fs::write(newer_day.join("rollout-fresh.jsonl"), "{}\n").unwrap();
        std::fs::write(newer_day.join("notes.txt"), WEEKLY_ONLY).unwrap();

        let usage = read_latest_usage(sessions.path()).unwrap().unwrap();
        assert_eq!(usage.windows[0].usage.used, 0.3);

        let missing = sessions.path().join("absent");
        assert_eq!(read_latest_usage(&missing).unwrap(), None);
    }

    #[test]
    fn test_tail_drops_the_partial_first_line() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("rollout-long.jsonl");
        let filler = format!("{{\"filler\":\"{}\"}}\n", "x".repeat(TAIL_BYTES as usize));
        std::fs::write(&path, format!("{filler}{WEEKLY_ONLY}\n")).unwrap();

        let tail = read_rollout_tail(&path).unwrap().unwrap();
        assert!(!tail.contains("filler"));
        assert_eq!(latest_usage_in(&tail).unwrap().windows[0].usage.used, 0.12);
    }
}
