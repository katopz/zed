//! Rig jobs whose terminal mail an inbox on this rig is still waiting for
//! (issue 121). `rig run --notify name@this-rig` records the job here; the
//! terminal notice landing in that inbox (`Mailroom::deliver`) settles it, and
//! a record past its deadline is dropped on read. Consumers (auto_prompt) read
//! it to tell "the turn ended to wait for a job" from "the turn ended idle".

use crate::jobs::JobSpec;
use anyhow::Result;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use std::{fs, path::Path};

const DIR: &str = "awaited-jobs";

/// Without a timeout or estimate, a job's end mail is presumed lost after this.
const DEFAULT_WAIT: Duration = Duration::hours(24);

/// Never treat a job as still running for longer than this.
const MAX_WAIT: Duration = Duration::hours(72);

/// Lifecycle notices that arrive while the job is still running.
const PROGRESS_WORDS: [&str; 3] = ["STARTED", "AUTO-CANCELLED", "POISONED"];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AwaitedJob {
    pub id: String,
    pub rig: String,
    pub title: String,
    pub submitted_at: DateTime<Utc>,
    pub deadline: DateTime<Utc>,
}

impl AwaitedJob {
    pub fn from_spec(spec: &JobSpec, rig: &str, now: DateTime<Utc>) -> Self {
        let wait = spec
            .timeout_secs
            .or(spec.est_secs.map(|est| est.saturating_mul(4)))
            .and_then(|secs| i64::try_from(secs).ok())
            .map_or(DEFAULT_WAIT, |secs| {
                Duration::seconds(secs) + Duration::hours(1)
            })
            .min(MAX_WAIT);
        Self {
            id: spec.id.clone(),
            rig: rig.to_string(),
            title: spec.title.clone(),
            submitted_at: now,
            deadline: now + wait,
        }
    }

    /// The id form job notices carry (`jobs::short`): the last 8 characters.
    fn short_id(&self) -> &str {
        self.id
            .get(self.id.len().saturating_sub(8)..)
            .unwrap_or(&self.id)
    }
}

fn inbox_dir(home: &Path, inbox: &str) -> std::path::PathBuf {
    home.join(DIR).join(inbox)
}

pub fn record(home: &Path, inbox: &str, job: &AwaitedJob) -> Result<()> {
    crate::validate_name(inbox)?;
    crate::validate_name(&job.id)?;
    let dir = inbox_dir(home, inbox);
    fs::create_dir_all(&dir)?;
    fs::write(
        dir.join(format!("{}.json", job.id)),
        serde_json::to_vec(job)?,
    )?;
    Ok(())
}

/// The job id a terminal notice (`job <short> <OUTCOME> on <rig>…`) reports,
/// or `None` for progress notices and any other mail.
pub fn terminal_notice_short_id(body: &str) -> Option<&str> {
    let mut words = body.strip_prefix("job ")?.split_whitespace();
    let short_id = words.next()?;
    let outcome = words.next()?;
    let terminal = outcome
        .chars()
        .all(|character| character.is_ascii_uppercase() || character == '-')
        && !PROGRESS_WORDS.contains(&outcome)
        && words.next() == Some("on");
    terminal.then_some(short_id)
}

/// Settles the awaited job a terminal notice delivered to `inbox` reports.
pub fn settle(home: &Path, inbox: &str, body: &str) {
    let Some(short_id) = terminal_notice_short_id(body) else {
        return;
    };
    for job in read(home, inbox) {
        if job.short_id() == short_id {
            fs::remove_file(inbox_dir(home, inbox).join(format!("{}.json", job.id))).ok();
        }
    }
}

fn read(home: &Path, inbox: &str) -> Vec<AwaitedJob> {
    if crate::validate_name(inbox).is_err() {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(inbox_dir(home, inbox)) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| fs::read(entry.path()).ok())
        .filter_map(|bytes| serde_json::from_slice::<AwaitedJob>(&bytes).ok())
        .collect()
}

/// Jobs still running for any of `inboxes`, soonest deadline first. Records
/// past their deadline are removed: their end mail is presumed lost.
pub fn pending(home: &Path, inboxes: &[String], now: DateTime<Utc>) -> Vec<AwaitedJob> {
    let mut pending: Vec<AwaitedJob> = Vec::new();
    for inbox in inboxes {
        for job in read(home, inbox) {
            if job.deadline <= now {
                fs::remove_file(inbox_dir(home, inbox).join(format!("{}.json", job.id))).ok();
                continue;
            }
            if !pending.iter().any(|known| known.id == job.id) {
                pending.push(job);
            }
        }
    }
    pending.sort_by_key(|job| job.deadline);
    pending
}

/// Every pending awaited job on this rig with the inbox that holds it, soonest
/// deadline first (sprint!474 reconcile). The same job awaited by two inboxes
/// reports once, under the inbox that will receive its end mail first;
/// deadline-past records are dropped like [`pending`] does.
pub fn pending_with_inboxes(home: &Path, now: DateTime<Utc>) -> Vec<(String, AwaitedJob)> {
    let mut rows: Vec<(String, AwaitedJob)> = Vec::new();
    let Ok(entries) = fs::read_dir(home.join(DIR)) else {
        return rows;
    };
    let mut inboxes: Vec<String> = entries
        .flatten()
        .filter_map(|entry| entry.file_name().to_str().map(str::to_string))
        .filter(|name| crate::validate_name(name).is_ok())
        .collect();
    inboxes.sort();
    for inbox in inboxes {
        for job in read(home, &inbox) {
            if job.deadline <= now {
                fs::remove_file(inbox_dir(home, &inbox).join(format!("{}.json", job.id))).ok();
                continue;
            }
            if !rows.iter().any(|(_, known)| known.id == job.id) {
                rows.push((inbox.clone(), job));
            }
        }
    }
    rows.sort_by_key(|(_, job)| job.deadline);
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(id: &str, now: DateTime<Utc>) -> AwaitedJob {
        AwaitedJob {
            id: id.to_string(),
            rig: "amo".to_string(),
            title: "gate s445".to_string(),
            submitted_at: now,
            deadline: now + Duration::hours(2),
        }
    }

    #[test]
    fn terminal_notices_settle_and_progress_notices_do_not() {
        let home = tempfile::tempdir().expect("tempdir");
        let now = Utc::now();
        let awaited = job("01a25f51-72b6-7093-8211-071f16c93ed4", now);
        record(home.path(), "katgpt-rs-fe", &awaited).expect("record");
        let inboxes = vec!["katgpt-rs-fe".to_string()];

        settle(
            home.path(),
            "katgpt-rs-fe",
            "job 6c93ed4 STARTED on amo (Shared lane): gate",
        );
        settle(
            home.path(),
            "katgpt-rs-fe",
            "job 16c93ed4 POISONED on amo: x started",
        );
        settle(
            home.path(),
            "katgpt-rs-fe",
            "job 16c93ed4 STARTED on amo (Shared lane): gate",
        );
        settle(
            home.path(),
            "katgpt-rs-fe",
            "please check job 16c93ed4 DONE on amo",
        );
        assert_eq!(pending(home.path(), &inboxes, now), vec![awaited]);

        settle(
            home.path(),
            "katgpt-rs-fe",
            "job 16c93ed4 DONE on amo (exit 0): gate\nlog: x",
        );
        assert!(pending(home.path(), &inboxes, now).is_empty());
    }

    #[test]
    fn a_job_past_its_deadline_is_no_longer_awaited() {
        let home = tempfile::tempdir().expect("tempdir");
        let now = Utc::now();
        record(
            home.path(),
            "lane",
            &job("01a25f51-0000-7000-8000-000000000001", now),
        )
        .expect("record");
        let inboxes = vec!["lane".to_string()];
        assert_eq!(pending(home.path(), &inboxes, now).len(), 1);
        assert!(pending(home.path(), &inboxes, now + Duration::hours(3)).is_empty());
        assert!(
            pending(home.path(), &inboxes, now).is_empty(),
            "an expired record is removed, not just hidden"
        );
    }

    #[test]
    fn pending_with_inboxes_lists_once_names_the_holder_and_drops_expired() {
        let home = tempfile::tempdir().expect("tempdir");
        let now = Utc::now();
        let shared = job("01a25f51-0000-7000-8000-000000000003", now);
        let lone = job("01a25f51-0000-7000-8000-000000000004", now);
        record(home.path(), "alpha", &shared).expect("record");
        // The same job awaited by a second inbox reports once.
        record(home.path(), "beta", &shared).expect("record");
        record(home.path(), "beta", &lone).expect("record");
        let mut expired_job = job("01a25f51-0000-7000-8000-000000000006", now);
        expired_job.deadline = now - Duration::seconds(1);
        record(home.path(), "alpha", &expired_job).expect("record");

        let rows = pending_with_inboxes(home.path(), now);
        assert_eq!(rows.len(), 2, "deduped and expired dropped: {rows:?}");
        let shared_row = rows
            .iter()
            .find(|(_, job)| job.id == shared.id)
            .expect("the shared job is listed");
        assert_eq!(
            shared_row.0, "alpha",
            "named by the first sorted inbox that holds it"
        );
        assert!(
            !home
                .path()
                .join("awaited-jobs/alpha")
                .join(format!("{}.json", expired_job.id))
                .exists(),
            "an expired record is removed on read"
        );
    }

    #[test]
    fn deadline_follows_timeout_then_estimate_and_is_capped() {
        let now = Utc::now();
        let mut spec: JobSpec = serde_json::from_value(serde_json::json!({
            "id": "01a25f51-72b6-7093-8211-071f16c93ed4",
            "title": "gate",
            "argv": ["true"],
            "lane": "shared",
            "submitted_at": now.to_rfc3339(),
        }))
        .expect("spec");
        assert_eq!(
            AwaitedJob::from_spec(&spec, "amo", now).deadline,
            now + DEFAULT_WAIT
        );
        spec.est_secs = Some(600);
        assert_eq!(
            AwaitedJob::from_spec(&spec, "amo", now).deadline,
            now + Duration::seconds(2400) + Duration::hours(1)
        );
        spec.timeout_secs = Some(7200);
        assert_eq!(
            AwaitedJob::from_spec(&spec, "amo", now).deadline,
            now + Duration::hours(3)
        );
        spec.timeout_secs = Some(30 * 24 * 3600);
        assert_eq!(
            AwaitedJob::from_spec(&spec, "amo", now).deadline,
            now + MAX_WAIT
        );
    }

    #[test]
    fn a_terminal_notice_delivered_to_the_inbox_settles_its_job() {
        let home = tempfile::tempdir().expect("tempdir");
        let room = crate::Mailroom::new(home.path().to_path_buf());
        let now = Utc::now();
        record(
            home.path(),
            "katgpt-rs-fe",
            &job("01a25f51-72b6-7093-8211-071f16c93ed4", now),
        )
        .expect("record");
        let inboxes = vec!["katgpt-rs-fe".to_string()];
        let notice = |body: &str| crate::Envelope {
            id: uuid::Uuid::now_v7().to_string(),
            from: "jobs@amo".to_string(),
            to: "katgpt-rs-fe".to_string(),
            sent_at: now.to_rfc3339(),
            reply_to: None,
            deliver_at: None,
            mode: crate::MailMode::default(),
            via_boss: false,
            provider: None,
            delivered_late_secs: None,
            body: body.to_string(),
        };

        room.deliver(&notice("job 16c93ed4 STARTED on amo (Shared lane): gate"))
            .expect("deliver");
        assert_eq!(pending(home.path(), &inboxes, now).len(), 1);
        room.deliver(&notice("job 16c93ed4 FAILED on amo (exit 1): gate\nlog: x"))
            .expect("deliver");
        assert!(pending(home.path(), &inboxes, now).is_empty());
    }
}
