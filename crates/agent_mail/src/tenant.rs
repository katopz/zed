//! Per-tenant accounting and fairness for the rig queue (issue 088). A tenant
//! is WHO a job runs for (`rig run --tenant partner-a`); an unset tenant is the
//! owner's first-party traffic. Tenancy is accounting, not a security boundary:
//! auth stays with the rigs' SSH keys.
//!
//! The unarmed shape is the law: with no tenant set anywhere, the queue order,
//! every admit decision, and every referee record are byte-identical to a build
//! without this module. Each piece therefore collapses to a constant when no
//! job carries a tenant — the sort rank ties, the quota map never matches, the
//! serde fields are skipped.

use crate::validate_name;
use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// A tenant name. Reuses the registry charset so a tenant is always a plain
/// token: it becomes a JSON map key, a mail line, and a status column, never a
/// path. Empty and junk refuse HERE, at submit, so nothing malformed queues.
pub fn validate(tenant: &str) -> Result<&str> {
    validate_name(tenant).map_err(|error| anyhow!("--tenant {error}"))
}

/// One tenant's limits on one rig. Each arm is optional: `None` leaves that
/// arm unlimited, so an operator can cap concurrency without capping reach.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TenantQuota {
    /// Max concurrent RUNNING `Shared` jobs for this tenant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_running: Option<usize>,
    /// Max `Shared` jobs of this tenant that may sit in the admissible queue
    /// window; the rest wait for their turn even when resources are free.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_queued: Option<usize>,
}

/// Per-rig quota rows, keyed by tenant name (`rigs.json` → `rigs.<rig>`
/// `.tenant_quotas`). A tenant without a row is unlimited.
pub type TenantQuotas = BTreeMap<String, TenantQuota>;

/// Whether a `Shared` job of `tenant` may start, given how many of that
/// tenant's Shared jobs already run (`running`) and how many of its Shared
/// jobs already sit ahead in the queue window (`queued_ahead`). A job with no
/// tenant is never limited.
pub fn within_quota(
    quotas: &TenantQuotas,
    tenant: Option<&str>,
    running: usize,
    queued_ahead: usize,
) -> bool {
    let Some(quota) = tenant.and_then(|tenant| quotas.get(tenant)) else {
        return true;
    };
    let running_ok = quota.max_running.is_none_or(|cap| running < cap);
    let queued_ok = quota.max_queued.is_none_or(|cap| queued_ahead < cap);
    running_ok && queued_ok
}

/// Where each tenant ranks in the queue's fairness order: 0 for the tenant
/// whose oldest queued job has waited longest, then by that oldest submission
/// time, ties pinned by tenant name. Pure over the queue.
pub type FairnessRanks = BTreeMap<String, usize>;

/// The per-tenant waiting-age rank behind [`super::jobs::sort_queue`]. Only
/// non-urgent jobs with a tenant take part: urgent jobs are human-ranked and
/// stay FIFO, and a tenant-less job ranks 0 so the unarmed order never moves.
pub fn fairness_ranks(queue: &[super::jobs::JobSpec]) -> FairnessRanks {
    let mut oldest: BTreeMap<&str, &str> = BTreeMap::new();
    for job in queue {
        if job.urgent {
            continue;
        }
        let Some(tenant) = job.tenant.as_deref() else {
            continue;
        };
        match oldest.get(tenant) {
            Some(seen) if *seen <= job.submitted_at.as_str() => {}
            _ => {
                oldest.insert(tenant, job.submitted_at.as_str());
            }
        }
    }
    let mut ordered: Vec<(&str, &str)> = oldest.into_iter().collect();
    ordered.sort_by(|(left_tenant, left_at), (right_tenant, right_at)| {
        left_at
            .cmp(right_at)
            .then_with(|| left_tenant.cmp(right_tenant))
    });
    ordered
        .into_iter()
        .enumerate()
        .map(|(rank, (tenant, _))| (tenant.to_string(), rank))
        .collect()
}

/// The rank of `job` under `ranks` (see [`fairness_ranks`]).
pub fn rank_of(ranks: &FairnessRanks, job: &super::jobs::JobSpec) -> usize {
    match (&job.tenant, job.urgent) {
        (Some(tenant), false) => ranks.get(tenant).copied().unwrap_or(0),
        _ => 0,
    }
}

/// One tenant's standing census on a rig — the observable half of the fairness
/// claim (`rig status` prints one line per tenant).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TenantCensus {
    pub tenant: String,
    pub running: usize,
    pub queued: usize,
    /// Finished jobs still retained on this rig (`done/`, 7 days).
    pub done: usize,
    /// How long the oldest queued job has waited, in seconds.
    pub oldest_waited_secs: Option<i64>,
}

impl TenantCensus {
    /// The `rig status` line: `tenant <name> · waiting N (oldest Xh) · running
    /// N · finished N`.
    pub fn render(&self) -> String {
        let oldest = match self.oldest_waited_secs {
            Some(secs) => format!(
                " (oldest {})",
                super::jobs::format_secs(secs.unsigned_abs())
            ),
            None => String::new(),
        };
        format!(
            "tenant {} · waiting {}{oldest} · running {} · finished {}",
            self.tenant, self.queued, self.running, self.done
        )
    }
}

/// Counts waited-vs-ran per tenant over a rig's three job directories.
/// `done_tenants` is the tenant of each finished job still in `done/` (the
/// caller projects it out of the records). Tenants are ordered by name; the
/// tenant-less first-party traffic is not counted (it has no quota and no
/// fairness rank to account for). Pure.
pub fn census<'a>(
    running: &[super::jobs::JobSpec],
    queued: &[super::jobs::JobSpec],
    done_tenants: impl IntoIterator<Item = &'a str>,
    now: chrono::DateTime<chrono::Utc>,
) -> Vec<TenantCensus> {
    let mut by_tenant: BTreeMap<&str, TenantCensus> = BTreeMap::new();
    for job in queued {
        let Some(tenant) = job.tenant.as_deref() else {
            continue;
        };
        let row = tenant_row(&mut by_tenant, tenant);
        row.queued += 1;
        let waited = chrono::DateTime::parse_from_rfc3339(&job.submitted_at)
            .map(|at| now.signed_duration_since(at).num_seconds())
            .unwrap_or(0);
        row.oldest_waited_secs = Some(match row.oldest_waited_secs {
            Some(seen) => seen.max(waited),
            None => waited,
        });
    }
    for job in running {
        let Some(tenant) = job.tenant.as_deref() else {
            continue;
        };
        tenant_row(&mut by_tenant, tenant).running += 1;
    }
    for tenant in done_tenants {
        tenant_row(&mut by_tenant, tenant).done += 1;
    }
    by_tenant.into_values().collect()
}

/// The census row for `tenant`, created on first sight. A free function (not a
/// closure) so the map borrow and the key carry separate lifetimes: the key
/// lives as long as the input slices, the borrow only until the next row.
fn tenant_row<'map, 'key>(
    by_tenant: &'map mut BTreeMap<&'key str, TenantCensus>,
    tenant: &'key str,
) -> &'map mut TenantCensus {
    by_tenant.entry(tenant).or_insert_with(|| TenantCensus {
        tenant: tenant.to_string(),
        ..TenantCensus::default()
    })
}

/// `", tenant <name>"` for a set tenant, empty otherwise — the lifecycle
/// mail and move-report segment, byte-identical to before when unset.
pub fn note(tenant: Option<&str>) -> String {
    tenant.map_or_else(String::new, |tenant| format!(", tenant {tenant}"))
}

/// The `" · tenant <name>"` segment of a `rig status` job line for a set
/// tenant, empty otherwise (mail and status use different separators, so each
/// has its own byte-identical-when-unset helper).
pub fn column(tenant: Option<&str>) -> String {
    tenant.map_or_else(String::new, |tenant| format!(" · tenant {tenant}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tenant_is_a_registry_name_and_refuses_empty_or_junk() {
        assert_eq!(validate("partner-a").unwrap(), "partner-a");
        assert_eq!(validate("acme.build_1").unwrap(), "acme.build_1");
        for junk in ["", " ", "partner a", "partner/a", "-lead", ".dot", "a;b"] {
            let error = validate(junk).expect_err(junk);
            assert!(error.to_string().contains("--tenant"), "{junk:?}: {error}");
        }
    }

    #[test]
    fn a_quota_matches_only_its_own_tenant_and_only_the_arms_it_sets() {
        let mut quotas = TenantQuotas::new();
        quotas.insert(
            "partner-a".into(),
            TenantQuota {
                max_running: Some(1),
                max_queued: None,
            },
        );
        quotas.insert(
            "partner-b".into(),
            TenantQuota {
                max_running: None,
                max_queued: Some(2),
            },
        );
        // No tenant: never limited, whatever the rows say.
        assert!(within_quota(&quotas, None, 99, 99));
        // Unknown tenant: no row, unlimited.
        assert!(within_quota(&quotas, Some("partner-c"), 99, 99));
        // partner-a: capped on running only.
        assert!(within_quota(&quotas, Some("partner-a"), 0, 99));
        assert!(!within_quota(&quotas, Some("partner-a"), 1, 0));
        // partner-b: capped on queued only.
        assert!(within_quota(&quotas, Some("partner-b"), 99, 1));
        assert!(!within_quota(&quotas, Some("partner-b"), 0, 2));
    }

    fn job(id: &str, tenant: Option<&str>, submitted_at: &str) -> super::super::jobs::JobSpec {
        super::super::jobs::JobSpec {
            id: id.into(),
            lane: super::super::jobs::Lane::Shared,
            title: "t".into(),
            argv: vec!["true".into()],
            env: Default::default(),
            submitted_at: submitted_at.into(),
            tenant: tenant.map(str::to_string),
            payload_declared: Vec::new(),
            cwd: None,
            needs: Default::default(),
            base_est_secs: None,
            isolated: None,
            key: None,
            notify: None,
            notify_mode: crate::MailMode::Queued,
            timeout_secs: None,
            worktree: None,
            mirror: None,
            verify: None,
            result_path: None,
            est_secs: None,
            urgent: false,
            movable: false,
            moved_from: None,
            load_invariant: false,
            gpu_serial: false,
            no_cap: false,
        }
    }

    #[test]
    fn fairness_ranks_order_tenants_by_their_oldest_queued_job() {
        let mut urgent_job = job("u", Some("partner-c"), "t0");
        urgent_job.urgent = true;
        let queue = [
            job("a2", Some("partner-a"), "t3"),
            job("b1", Some("partner-b"), "t2"),
            job("a1", Some("partner-a"), "t1"),
            job("plain", None, "t0"),
            urgent_job,
        ];
        let ranks = fairness_ranks(&queue);
        // a1 (t1) is partner-a's oldest; b1 (t2) is partner-b's; the urgent
        // job's tenant takes no rank; the tenant-less job takes none either.
        assert_eq!(
            ranks,
            BTreeMap::from([("partner-a".to_string(), 0), ("partner-b".to_string(), 1)])
        );
    }

    #[test]
    fn equal_oldest_times_pin_the_rank_on_the_tenant_name() {
        let queue = [
            job("z1", Some("zeta"), "t1"),
            job("a1", Some("alpha"), "t1"),
        ];
        assert_eq!(
            fairness_ranks(&queue),
            BTreeMap::from([("alpha".to_string(), 0), ("zeta".to_string(), 1)])
        );
        // Same state, another input order: the same ranks (pure, tie-pinned).
        let shuffled = [
            job("a1", Some("alpha"), "t1"),
            job("z1", Some("zeta"), "t1"),
        ];
        assert_eq!(fairness_ranks(&shuffled), fairness_ranks(&queue));
    }

    #[test]
    fn a_tenantless_or_urgent_job_always_ranks_zero() {
        let ranks = BTreeMap::from([("partner-a".to_string(), 3)]);
        let mut urgent = job("u", Some("partner-a"), "t1");
        urgent.urgent = true;
        assert_eq!(rank_of(&ranks, &urgent), 0);
        assert_eq!(rank_of(&ranks, &job("p", None, "t1")), 0);
        assert_eq!(rank_of(&ranks, &job("a", Some("partner-a"), "t1")), 3);
    }

    #[test]
    fn the_census_counts_waited_versus_ran_per_tenant() {
        let now = chrono::Utc::now();
        let submitted = |secs_ago: i64| {
            (now - chrono::Duration::seconds(secs_ago))
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        };
        let running = [job("r1", Some("partner-a"), &submitted(600))];
        let queued = [
            job("q1", Some("partner-a"), &submitted(7_200)),
            job("q2", Some("partner-a"), &submitted(600)),
            job("q3", Some("partner-b"), &submitted(3_600)),
            job("q4", None, &submitted(99_999)),
        ];
        let done = ["partner-a", "partner-b", "partner-a"];
        let rows = census(&running, &queued, done.iter().copied(), now);
        assert_eq!(rows.len(), 2, "first-party traffic is not a tenant row");
        let partner_a = &rows[0];
        assert_eq!(partner_a.tenant, "partner-a");
        assert_eq!(
            (partner_a.running, partner_a.queued, partner_a.done),
            (1, 2, 2)
        );
        assert_eq!(partner_a.oldest_waited_secs, Some(7_200));
        let partner_b = &rows[1];
        assert_eq!(
            (partner_b.running, partner_b.queued, partner_b.done),
            (0, 1, 1)
        );
        assert_eq!(partner_b.oldest_waited_secs, Some(3_600));
        assert_eq!(
            partner_b.render(),
            "tenant partner-b · waiting 1 (oldest 1h) · running 0 · finished 1"
        );
        // Nothing queued: no oldest-wait parenthetical at all.
        assert_eq!(
            census(&running, &[], done.iter().copied(), now)[1].render(),
            "tenant partner-b · waiting 0 · running 0 · finished 1"
        );
        // A tenant that only ever finished still gets its standing row.
        let only_done = census(&[], &[], ["partner-z"], now);
        assert_eq!(
            only_done[0].render(),
            "tenant partner-z · waiting 0 · running 0 · finished 1"
        );
    }

    #[test]
    fn quota_rows_decode_when_absent_and_round_trip_when_present() {
        let old: crate::Rigs = serde_json::from_str(
            r#"{"self":"amo","rigs":{"bmo":{"ssh":["katopz@bmo"],"role":"runner"}}}"#,
        )
        .unwrap();
        assert!(old.rigs["bmo"].tenant_quotas.is_empty());
        // `init` rewrites rigs.json: an unconfigured rig must not gain a key.
        let rewritten = serde_json::to_string_pretty(&old).unwrap();
        assert!(!rewritten.contains("tenant_quotas"), "{rewritten}");
        let configured: crate::Rigs = serde_json::from_str(
            r#"{"self":"amo","rigs":{"bmo":{"ssh":[],"tenant_quotas":{
                "partner-a":{"max_running":2,"max_queued":4},
                "partner-b":{"max_queued":1}}}}}"#,
        )
        .unwrap();
        assert_eq!(
            configured.rigs["bmo"].tenant_quotas["partner-a"],
            TenantQuota {
                max_running: Some(2),
                max_queued: Some(4)
            }
        );
        assert_eq!(
            configured.rigs["bmo"].tenant_quotas["partner-b"],
            TenantQuota {
                max_running: None,
                max_queued: Some(1)
            }
        );
    }

    #[test]
    fn the_tenant_note_is_empty_when_unset() {
        assert_eq!(note(None), "");
        assert_eq!(note(Some("partner-a")), ", tenant partner-a");
        assert_eq!(column(None), "");
        assert_eq!(column(Some("partner-a")), " · tenant partner-a");
    }
}
