//! Issue 143: which provider an untargeted (`*@rig`) mail should wake.
//!
//! Boss and watchdog re-fires used to land on Zed-native GLM threads only —
//! they were the only ones in the liveness registry — so GLM burned while the
//! Codex and Claude subscription windows sat idle. Untargeted mail now
//! prefers Codex, then Claude, while that provider's usage is under
//! [`USAGE_ROUTE_THRESHOLD`] and its census lane has room, and falls back to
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

/// A provider at or above this fraction of any of its windows is not
/// preferred for new work.
pub const USAGE_ROUTE_THRESHOLD: f32 = 0.60;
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

/// The inputs one routing decision reads.
#[derive(Clone, Debug, Default)]
pub struct RouteInputs {
    pub usage: Option<ProviderUsage>,
    pub census: Option<Census>,
}

impl RouteInputs {
    pub fn load(home: &Path, now: i64) -> Self {
        Self {
            usage: read_fresh_usage(home, now),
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
            .is_some_and(|used| used < USAGE_ROUTE_THRESHOLD);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::census::{ArmSignals, ArmedThread, PriceClass};

    fn usage(codex: Option<f32>, claude: Option<f32>) -> Option<ProviderUsage> {
        Some(ProviderUsage {
            codex,
            claude,
            at: 0,
        })
    }

    fn order(inputs: &RouteInputs) -> Vec<Provider> {
        let mut providers = Provider::ALL.to_vec();
        providers.sort_by_key(|provider| inputs.rank(*provider));
        providers
    }

    #[test]
    fn codex_then_claude_then_glm_while_under_sixty_percent() {
        let inputs = RouteInputs {
            usage: usage(Some(0.10), Some(0.20)),
            census: None,
        };
        assert_eq!(
            order(&inputs),
            [Provider::Codex, Provider::Claude, Provider::Glm]
        );
    }

    #[test]
    fn a_provider_at_sixty_percent_drops_behind_glm() {
        let codex_spent = RouteInputs {
            usage: usage(Some(0.60), Some(0.59)),
            census: None,
        };
        assert_eq!(
            order(&codex_spent),
            [Provider::Claude, Provider::Glm, Provider::Codex]
        );
        let both_spent = RouteInputs {
            usage: usage(Some(0.95), Some(0.61)),
            census: None,
        };
        assert_eq!(
            order(&both_spent),
            [Provider::Glm, Provider::Codex, Provider::Claude]
        );
    }

    #[test]
    fn unknown_usage_is_never_preferred() {
        for inputs in [
            RouteInputs::default(),
            RouteInputs {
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
}
