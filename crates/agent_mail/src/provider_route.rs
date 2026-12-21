//! Issue 143: which provider an untargeted (`*@rig`) mail should wake.
//!
//! Boss and watchdog re-fires used to land on Zed-native GLM threads only —
//! they were the only ones in the liveness registry — so GLM burned while the
//! Codex and Claude subscription windows sat idle. Untargeted mail now
//! prefers Codex, then Claude, while that provider's usage is under
//! the route gate ([`RouteInputs::threshold_used`], issue 144) and its census lane has room, and falls back to
//! GLM. A provider over the threshold stays deliverable, after GLM.
//!
//! Zed owns the usage readings (its Codex rollout reader and Claude usage
//! poller); it publishes them here so `agent-mail` processes — the boss, the
//! CLI, hook waiters — route on the same numbers.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

use crate::census::{Census, Provider};

/// The route gate as the owner spells it: prefer a provider while at least
/// this fraction of its window is LEFT (issue 144, default 0.75). Stored
/// here only for the docs; the code compares the used fraction
/// ([`DEFAULT_ROUTE_USAGE_THRESHOLD_USED`]) because the usage snapshots
/// carry used.
pub const DEFAULT_ROUTE_USAGE_THRESHOLD_LEFT: f32 = 0.75;
/// `1.0 - DEFAULT_ROUTE_USAGE_THRESHOLD_LEFT`: a provider at or above this
/// fraction of any of its windows is not preferred for new work. The
/// pre-144 hardcoded gate was 0.60 used (40 % left); the operator moves it
/// via `auto_prompt.json`'s `route_usage_threshold_left` (or its env), which
/// Zed publishes into the usage snapshot ([`ProviderUsage::
/// route_threshold_used`]) so `agent-mail` CLI readers route on the same
/// number without reading the config.
pub const DEFAULT_ROUTE_USAGE_THRESHOLD_USED: f32 = 1.0 - DEFAULT_ROUTE_USAGE_THRESHOLD_LEFT;
/// Zed republishes far more often; an older file is a dead Zed's.
pub const USAGE_SNAPSHOT_MAX_AGE_SECS: i64 = 60 * 60;
const USAGE_FILE: &str = "provider_usage.json";

/// The highest used fraction (`0.0..=1.0`) over each provider's rate-limit
/// windows; `None` when there is no reading (not logged in, no turn yet).
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ProviderUsage {
    #[serde(default)]
    pub codex: Option<f32>,
    #[serde(default)]
    pub claude: Option<f32>,
    /// The operator's route gate as a USED fraction (issue 144) — `1.0 -
    /// auto_prompt.json`'s `route_usage_threshold_left`. `None` on an older
    /// snapshot: readers fall back to
    /// [`DEFAULT_ROUTE_USAGE_THRESHOLD_USED`].
    #[serde(default)]
    pub route_threshold_used: Option<f32>,
    /// Unix seconds.
    pub at: i64,
}

impl ProviderUsage {
    pub fn used(&self, provider: Provider) -> Option<f32> {
        match provider {
            Provider::Codex => self.codex,
            Provider::Claude => self.claude,
            Provider::Glm => None,
        }
    }
}

pub fn usage_path(home: &Path) -> PathBuf {
    home.join(USAGE_FILE)
}

/// Atomic write: a reader never sees a torn snapshot.
pub fn write_usage(home: &Path, usage: &ProviderUsage) -> Result<()> {
    fs::create_dir_all(home)?;
    let path = usage_path(home);
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, serde_json::to_vec_pretty(usage)?)?;
    fs::rename(&tmp, &path)?;
    Ok(())
}

pub fn read_fresh_usage(home: &Path, now: i64) -> Option<ProviderUsage> {
    let bytes = fs::read(usage_path(home)).ok()?;
    let usage: ProviderUsage = serde_json::from_slice(&bytes).ok()?;
    (now - usage.at <= USAGE_SNAPSHOT_MAX_AGE_SECS).then_some(usage)
}

/// The inputs one routing decision reads. `threshold_used` is the gate as a
/// USED fraction (issue 144): the operator's `route_usage_threshold_left`
/// converted (`used < 1.0 - left`).
#[derive(Clone, Debug)]
pub struct RouteInputs {
    pub threshold_used: f32,
    pub usage: Option<ProviderUsage>,
    pub census: Option<Census>,
}

impl Default for RouteInputs {
    fn default() -> Self {
        Self {
            threshold_used: DEFAULT_ROUTE_USAGE_THRESHOLD_USED,
            usage: None,
            census: None,
        }
    }
}

impl RouteInputs {
    pub fn load(home: &Path, now: i64) -> Self {
        let usage = read_fresh_usage(home, now);
        Self {
            // The operator's published gate wins over the compiled default,
            // so the boss and the `*@rig` router route on Zed's number.
            threshold_used: usage
                .and_then(|usage| usage.route_threshold_used)
                .unwrap_or(DEFAULT_ROUTE_USAGE_THRESHOLD_USED),
            usage,
            census: crate::census::read_fresh_snapshot(home, now),
        }
    }

    /// Codex/Claude: known usage under the threshold and a lane with room.
    /// GLM is the fallback and always eligible.
    pub fn is_preferred(&self, provider: Provider) -> bool {
        if provider == Provider::Glm {
            return true;
        }
        let under_threshold = self
            .usage
            .and_then(|usage| usage.used(provider))
            .is_some_and(|used| used < self.threshold_used);
        let lane_open = self
            .census
            .as_ref()
            .is_none_or(|census| !census.lane_at_cap(provider));
        under_threshold && lane_open
    }

    /// Sort key, lower first: preferred providers in [`Provider::ALL`] order,
    /// then the non-preferred ones as a last resort.
    pub fn rank(&self, provider: Provider) -> u8 {
        let position = Provider::ALL
            .iter()
            .position(|candidate| *candidate == provider)
            .unwrap_or(Provider::ALL.len()) as u8;
        match self.is_preferred(provider) {
            true => position,
            false => Provider::ALL.len() as u8 + position,
        }
    }
}

impl RouteInputs {
    /// The provider an automatic overflow successor of a `source` thread
    /// runs on: the best-ranked provider that is `available` on this box
    /// (the source always is), so a GLM chain moves to Codex or Claude while
    /// they are under the threshold, and a spent Codex chain falls through.
    pub fn successor(&self, source: Provider, available: impl Fn(Provider) -> bool) -> Provider {
        Provider::ALL
            .into_iter()
            .filter(|provider| *provider == source || available(*provider))
            .min_by_key(|provider| self.rank(*provider))
            .unwrap_or(source)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::census::{ArmSignals, ArmedThread, PriceClass};

    fn usage(codex: Option<f32>, claude: Option<f32>) -> Option<ProviderUsage> {
        Some(ProviderUsage {
            codex,
            claude,
            route_threshold_used: None,
            at: 0,
        })
    }

    fn order(inputs: &RouteInputs) -> Vec<Provider> {
        let mut providers = Provider::ALL.to_vec();
        providers.sort_by_key(|provider| inputs.rank(*provider));
        providers
    }

    #[test]
    fn codex_then_claude_then_glm_while_under_75_left() {
        // Issue 144: the default gate moved from 60 % used to 75 % LEFT
        // (0.25 used). 10 %/20 % used are both under it.
        let inputs = RouteInputs {
            threshold_used: DEFAULT_ROUTE_USAGE_THRESHOLD_USED,
            usage: usage(Some(0.10), Some(0.20)),
            census: None,
        };
        assert_eq!(
            order(&inputs),
            [Provider::Codex, Provider::Claude, Provider::Glm]
        );
    }

    #[test]
    fn a_provider_at_75_left_drops_behind_glm() {
        // At exactly 0.25 used (75 % left) the gate is no longer `under`.
        let codex_spent = RouteInputs {
            threshold_used: DEFAULT_ROUTE_USAGE_THRESHOLD_USED,
            usage: usage(Some(0.25), Some(0.24)),
            census: None,
        };
        assert_eq!(
            order(&codex_spent),
            [Provider::Claude, Provider::Glm, Provider::Codex]
        );
        let both_spent = RouteInputs {
            threshold_used: DEFAULT_ROUTE_USAGE_THRESHOLD_USED,
            usage: usage(Some(0.95), Some(0.30)),
            census: None,
        };
        assert_eq!(
            order(&both_spent),
            [Provider::Glm, Provider::Codex, Provider::Claude]
        );
    }

    #[test]
    fn the_operator_threshold_moves_the_gate() {
        // Issue 144: `route_usage_threshold_left` is configurable — the old
        // 0.60-used behavior is a value of the same knob (left = 0.40).
        let relaxed = RouteInputs {
            threshold_used: 0.60,
            usage: usage(Some(0.52), Some(0.59)),
            census: None,
        };
        assert_eq!(
            order(&relaxed),
            [Provider::Codex, Provider::Claude, Provider::Glm]
        );
    }

    #[test]
    fn route_inputs_load_honors_the_published_threshold() {
        let dir = tempfile::tempdir().unwrap();
        let written = ProviderUsage {
            codex: Some(0.52),
            claude: Some(0.59),
            route_threshold_used: Some(0.60),
            at: 0,
        };
        write_usage(dir.path(), &written).unwrap();
        let inputs = RouteInputs::load(dir.path(), 0);
        assert_eq!(inputs.threshold_used, 0.60);
        assert!(inputs.is_preferred(Provider::Codex));
        assert!(inputs.is_preferred(Provider::Claude));

        // No published threshold -> the compiled default (0.25 used).
        let bare = ProviderUsage {
            codex: Some(0.52),
            claude: Some(0.59),
            route_threshold_used: None,
            at: 0,
        };
        write_usage(dir.path(), &bare).unwrap();
        let inputs = RouteInputs::load(dir.path(), 0);
        assert_eq!(inputs.threshold_used, DEFAULT_ROUTE_USAGE_THRESHOLD_USED);
        assert!(!inputs.is_preferred(Provider::Codex));
        assert!(!inputs.is_preferred(Provider::Claude));
    }

    #[test]
    fn unknown_usage_is_never_preferred() {
        for inputs in [
            RouteInputs::default(),
            RouteInputs {
                threshold_used: DEFAULT_ROUTE_USAGE_THRESHOLD_USED,
                usage: usage(None, None),
                census: None,
            },
        ] {
            assert_eq!(order(&inputs)[0], Provider::Glm);
        }
    }

    #[test]
    fn a_full_lane_is_not_preferred() {
        let codex_lane_full = Census::new(
            (0..3)
                .map(|index| ArmedThread {
                    session: format!("codex-{index}"),
                    title: String::new(),
                    signals: ArmSignals {
                        generating: true,
                        ..Default::default()
                    },
                    class: PriceClass::Codex,
                    window: 0,
                })
                .collect(),
            3,
            0,
        );
        let inputs = RouteInputs {
            threshold_used: DEFAULT_ROUTE_USAGE_THRESHOLD_USED,
            usage: usage(Some(0.1), Some(0.1)),
            census: Some(codex_lane_full),
        };
        assert_eq!(
            order(&inputs),
            [Provider::Claude, Provider::Glm, Provider::Codex]
        );
    }

    #[test]
    fn usage_snapshot_roundtrips_and_expires() {
        let dir = tempfile::tempdir().unwrap();
        let written = ProviderUsage {
            codex: Some(0.25),
            claude: None,
            route_threshold_used: Some(0.4),
            at: 1_000,
        };
        write_usage(dir.path(), &written).unwrap();
        assert_eq!(
            read_fresh_usage(dir.path(), 1_000 + USAGE_SNAPSHOT_MAX_AGE_SECS),
            Some(written)
        );
        assert_eq!(
            read_fresh_usage(dir.path(), 1_001 + USAGE_SNAPSHOT_MAX_AGE_SECS),
            None
        );
    }

    #[test]
    fn an_overflow_successor_follows_codex_then_claude_then_glm() {
        let everywhere = |_: Provider| true;
        let both_under = RouteInputs {
            threshold_used: DEFAULT_ROUTE_USAGE_THRESHOLD_USED,
            usage: usage(Some(0.20), Some(0.24)),
            census: None,
        };
        assert_eq!(
            both_under.successor(Provider::Glm, everywhere),
            Provider::Codex
        );
        let codex_spent = RouteInputs {
            threshold_used: DEFAULT_ROUTE_USAGE_THRESHOLD_USED,
            usage: usage(Some(0.25), Some(0.24)),
            census: None,
        };
        assert_eq!(
            codex_spent.successor(Provider::Glm, everywhere),
            Provider::Claude
        );
        assert_eq!(
            codex_spent.successor(Provider::Codex, everywhere),
            Provider::Claude
        );
        let both_spent = RouteInputs {
            threshold_used: DEFAULT_ROUTE_USAGE_THRESHOLD_USED,
            usage: usage(Some(0.9), Some(0.9)),
            census: None,
        };
        assert_eq!(
            both_spent.successor(Provider::Codex, everywhere),
            Provider::Glm
        );
        // No reading = not eligible: the chain stays where it is.
        let unknown = RouteInputs::default();
        assert_eq!(unknown.successor(Provider::Glm, everywhere), Provider::Glm);
        // A provider not installed on this box is never picked.
        let no_codex = |provider: Provider| provider != Provider::Codex;
        assert_eq!(
            both_under.successor(Provider::Glm, no_codex),
            Provider::Claude
        );
    }
}
