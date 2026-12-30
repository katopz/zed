use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Configuration for the auto-prompt hook.
///
/// Loaded from `~/.config/zed/auto_prompt.json` or environment variables.
/// The LLM used is whatever Zed has configured as the default model.
///
/// Enable/disable is controlled by the UI toggle in the agent panel toolbar,
/// not by this config file.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AutoPromptConfig {
    /// Optional system prompt to use when calling the LLM.
    /// Defaults to a built-in prompt that instructs the model to return JSON.
    #[serde(default)]
    pub system_prompt: Option<String>,

    /// Consecutive turns without progress (no edit, commit or push) before
    /// the chain hard-stops. Counted per session; productive turns reset it.
    #[serde(default = "default_max_iterations")]
    pub max_iterations: u32,

    /// Token count threshold (approximate) at which the summarize→new-thread
    /// flow takes over (plan 023). Below it the chain always answers in the
    /// same thread (req 4); above it Phase 1 asks for a summary on the same
    /// thread and Phase 2 forks a continuation thread. On the native decide
    /// path (native agent, Codex) the gate is lowered per thread to half the
    /// model's reported window (all agents fork at 50% capacity), and to 256k
    /// for Codex (OpenAI's 258k window): see `native_overflow_gate`.
    #[serde(default = "default_max_context_tokens")]
    pub max_context_tokens: usize,

    /// Claude (ACP) threads above this many context tokens join the native
    /// Phase 1/2 summarize→fork flow instead of relying on Claude Code's
    /// internal compaction alone (plan 023 A3, req 1). Below it, Claude
    /// always continues in the same thread.
    ///
    /// `0` (the default) = "follow `max_context_tokens`" — the same gate as
    /// the native agent, so both flows fork at the same threshold. Any
    /// positive value overrides with a Claude-specific threshold (set a
    /// huge value to effectively disable the gate).
    #[serde(default = "default_claude_context_overflow_tokens")]
    pub claude_context_overflow_tokens: usize,

    /// Base delay in milliseconds for exponential backoff on errors.
    /// Actual delay = backoff_base_ms * 2^retry_count (capped at 60s).
    #[serde(default = "default_backoff_base_ms")]
    pub backoff_base_ms: u64,

    /// Maximum number of pre-stop verification attempts before forcing a stop.
    /// When the LLM says stop, we verify (plans done, diagnostics clean, git committed).
    /// If verification fails, we retry up to this many times before forcing stop.
    #[serde(default = "default_max_verification_attempts")]
    pub max_verification_attempts: u32,

    /// Maximum number of automatic retry attempts for LLM orchestration call failures.
    /// When the auto-prompt's own LLM call fails (network/timeout/parse), it will
    /// retry with exponential backoff up to this many times before showing "Retry" button.
    #[serde(default = "default_max_llm_retries")]
    pub max_llm_retries: u32,

    /// Token count threshold below which auto-prompt continues in the same thread
    /// instead of creating a new thread with summary. Only applies to native Zed agent.
    /// When the actual input token count exceeds this value, a new thread is created.
    ///
    /// `0` (the default) = "auto": since plan 023 the auto value resolves to
    /// `max_context_tokens` (200k default) — below the overflow gate the chain
    /// always continues same-thread, and the Phase 1/2 machinery owns forking
    /// above it. Any positive value overrides this with a fixed threshold.
    #[serde(default = "default_same_thread_token_threshold")]
    pub same_thread_token_threshold: usize,

    /// Extra margin (seconds) added to a parsed session-limit reset time
    /// before auto-prompt dispatches the continuation. Claude reports e.g.
    /// "resets 1:20am (Asia/Bangkok)"; we schedule at reset + this margin
    /// (default 60s) to avoid racing the enforcement window.
    #[serde(default = "default_session_limit_margin_secs")]
    pub session_limit_margin_secs: u64,

    /// Watchdog: seconds the worker thread may stay in `Generating` without
    /// stopping before a reasoning LLM is asked whether to keep waiting or
    /// halt. The watchdog is the only mechanism that recovers from a worker
    /// LLM stream hang — `on_thread_stopped` never fires in that case, so all
    /// other auto-prompt timeouts are unreachable.
    ///
    /// On each expiry a headless LLM sees the last tool call (input + output),
    /// the last assistant message, the cumulative elapsed time, and which
    /// timeout number this is. `continue` reschedules for another window;
    /// `halt` cancels the worker and injects a timeout notice into the same
    /// thread so the worker can recover (retry / change approach / stop).
    #[serde(default = "default_watchdog_timeout_secs")]
    pub watchdog_timeout_secs: u64,

    /// Whether the stuck-thread watchdog is active. Disable to revert to the
    /// pre-watchdog behaviour (a hung worker stream stalls forever).
    #[serde(default = "default_watchdog_enabled")]
    pub watchdog_enabled: bool,

    /// Whether decision-form elicitations (`ask_user` / ACP session
    /// elicitation) are auto-answered on threads whose auto-prompt is
    /// enabled: an LLM reasoning pass picks the option (with a one-line
    /// rationale in the free-text field) and a countdown backstop selects
    /// the first option when reasoning fails or is slow. Without this, a
    /// worker blocked on a decision form stalls the whole chain until a
    /// human answers.
    #[serde(default = "default_elicitation_auto_answer_enabled")]
    pub elicitation_auto_answer_enabled: bool,

    /// Legacy countdown override before the first-option backstop fires on
    /// an unanswered decision form. `None` means unset here; the user
    /// setting `agent.auto_prompt.elicitation_countdown_secs` wins over it,
    /// and [`DEFAULT_ELICITATION_COUNTDOWN_SECS`] applies when both are
    /// unset. Read through [`Self::elicitation_countdown_secs`].
    #[serde(default, deserialize_with = "deserialize_positive_secs")]
    pub elicitation_countdown_secs: Option<u64>,

    /// Whether tool-permission confirmations (`session/request_permission`)
    /// are auto-decided on threads whose auto-prompt is enabled: an LLM
    /// reasoning pass picks among the offered options and a countdown backstop
    /// rejects once when reasoning fails or is slow. Without this, a worker
    /// blocked on a confirmation stalls the whole chain until a human
    /// answers. Never grants "always" and never rejects-forever on its own;
    /// action choices (not allow/reject) stay manual.
    #[serde(default = "default_permission_auto_answer_enabled")]
    pub permission_auto_answer_enabled: bool,

    /// Countdown override before the permission auto-decision fires. `None`
    /// means unset here; the user setting
    /// `agent.auto_prompt.permission_countdown_secs` wins over it, and
    /// [`DEFAULT_PERMISSION_COUNTDOWN_SECS`] applies when both are unset.
    /// Read through [`Self::permission_countdown_secs`].
    #[serde(default, deserialize_with = "deserialize_positive_secs")]
    pub permission_countdown_secs: Option<u64>,

    /// Slash command / skill dispatched once when an automatic chain stops
    /// with no remaining tasks (plan 023 E, req 6) — e.g. a housekeeping
    /// skill that syncs docs. Availability-checked against the thread's
    /// agent commands/skills before sending; an unresolvable command logs
    /// and stops normally, never failing the chain. `None` (or an empty
    /// string in config/env) disables the hook.
    #[serde(default = "default_housekeeping_command")]
    pub housekeeping_command: Option<String>,

    /// Kill switch for the whole automatic chain: when true, every automatic
    /// continuation — orchestrator decide (native + Claude), summary fast
    /// path, overflow Phase 1/2, and the stop-time housekeeping hook — is
    /// dropped with only a log line. Manual clicks still dispatch (explicit
    /// human intent overrides the pause). Re-read live: the config cache
    /// invalidates on file mtime, so flipping `"paused": true` in
    /// `auto_prompt.json` takes effect on the next chain event without a
    /// restart. Env equivalent: ZED_AUTO_PROMPT_PAUSED ("0"/"false" = off).
    #[serde(default = "default_paused")]
    pub paused: bool,

    /// Cap on concurrently-generating threads before a background new-thread
    /// fork (auto-decided continuation) is queued for retry instead of
    /// dispatched (issue 006 P2). Manual and auto-focus dispatches bypass the
    /// cap entirely. `0` = unlimited. Queued forks escalate past the cap after
    /// 20 minutes of starvation (agent_ui `STREAM_CAP_MAX_DEFERRALS`) so a
    /// saturated agent farm can never starve a chain forever (issue 018).
    #[serde(default = "default_max_concurrent_streams")]
    pub max_concurrent_streams: usize,

    /// Cap on continuation-ARMED threads on this box (issue 124): generating,
    /// a pending auto-prompt continuation, an armed wake, an awaited rig job
    /// or a queued fork. Unlike `max_concurrent_streams` (a repaint-pressure
    /// cap that escalates past itself), this is a usage-budget gate and never
    /// escalates: at the cap an overflow fork's successor is created with
    /// auto prompt OFF, an automatic stop parks instead of deciding, and the
    /// boss skips its re-fires. `0` = unlimited. Env equivalent:
    /// ZED_AUTO_PROMPT_MAX_ACTIVE_CONTINUATION_THREADS.
    #[serde(default = "default_max_active_continuation_threads")]
    pub max_active_continuation_threads: u32,

    /// Per-provider lane caps (issue 144): each provider lane gets its own
    /// continuation-cap value instead of three lanes sharing one number.
    /// `None` (no row in `auto_prompt.json`) = follow the legacy
    /// `max_active_continuation_threads` key; `0` = unlimited for that lane.
    /// Env equivalents (winning over the file, like the shared cap):
    /// ZED_AUTO_PROMPT_MAX_ACTIVE_CONTINUATION_THREADS_GLM / _CODEX / _CLAUDE.
    #[serde(default)]
    pub max_active_continuation_threads_glm: Option<u32>,
    #[serde(default)]
    pub max_active_continuation_threads_codex: Option<u32>,
    #[serde(default)]
    pub max_active_continuation_threads_claude: Option<u32>,

    /// Route gate for untargeted work (issue 144) as the owner spells it: a
    /// provider is preferred for new work while at least this fraction of
    /// its usage window is LEFT. Default 0.75 (75 % left = 25 % used), down
    /// from the hardcoded 60 %-used gate (issue 143). Read through
    /// [`Self::route_usage_threshold_used`], which does the conversion.
    /// Env equivalent: ZED_AUTO_PROMPT_ROUTE_USAGE_THRESHOLD_LEFT.
    #[serde(default = "default_route_usage_threshold_left")]
    pub route_usage_threshold_left: f32,
}

/// Default for [`AutoPromptConfig::route_usage_threshold_left`] (issue 144).
pub use agent_mail::provider_route::DEFAULT_ROUTE_USAGE_THRESHOLD_LEFT;

fn default_route_usage_threshold_left() -> f32 {
    DEFAULT_ROUTE_USAGE_THRESHOLD_LEFT
}

fn default_max_iterations() -> u32 {
    20
}

pub fn default_max_context_tokens() -> usize {
    // Plan 023 A1 gate, retuned 2026-08-23: below it same-thread (req 4),
    // above it the summarize→fork dance (req 3). The 256k value let worker
    // threads balloon to 343–413k actual input tokens before the gate could
    // fire (it only runs at turn end), and GLM requests at those sizes are
    // exactly the ones that stall (see .docs/009). 200k forks earlier and
    // keeps decide calls small; override with ZED_AUTO_PROMPT_MAX_CONTEXT_TOKENS.
    200_000
}

fn default_claude_context_overflow_tokens() -> usize {
    // 0 = "follow `max_context_tokens`" (same gate as the native agent).
    // The old fixed 320k default forked Claude threads 120k tokens later
    // than native ones and let requests stall near the model ceiling.
    0
}

fn default_backoff_base_ms() -> u64 {
    2_000
}

fn default_max_verification_attempts() -> u32 {
    2
}

fn default_max_llm_retries() -> u32 {
    3
}

fn default_same_thread_token_threshold() -> usize {
    // 0 means "auto": resolves to `max_context_tokens` (see dispatch_action).
    0
}

fn default_session_limit_margin_secs() -> u64 {
    crate::session_limit::DEFAULT_SESSION_LIMIT_MARGIN_SECS
}

fn default_watchdog_timeout_secs() -> u64 {
    1800
}

fn default_watchdog_enabled() -> bool {
    true
}

fn default_housekeeping_command() -> Option<String> {
    Some("housekeeping".to_string())
}

/// Default for [`AutoPromptConfig::max_concurrent_streams`]: the cap on
/// concurrently-generating threads before auto_prompt queues new background
/// continuations (issue 006 P2).
pub const DEFAULT_MAX_CONCURRENT_STREAMS: usize = 2;

fn default_paused() -> bool {
    false
}

fn default_max_concurrent_streams() -> usize {
    DEFAULT_MAX_CONCURRENT_STREAMS
}

fn default_max_active_continuation_threads() -> u32 {
    agent_mail::census::DEFAULT_MAX_ACTIVE_CONTINUATION_THREADS
}

fn default_elicitation_auto_answer_enabled() -> bool {
    true
}

fn default_permission_auto_answer_enabled() -> bool {
    true
}

/// Shared choice-card countdown for every agent when no setting overrides it.
pub const DEFAULT_ELICITATION_COUNTDOWN_SECS: u64 = 10;

/// Permission confirmations decide more consequential actions than decision
/// forms, so the auto-decision gets a longer window to reason (and for a
/// human to notice and answer first) than the 10s elicitation countdown.
pub const DEFAULT_PERMISSION_COUNTDOWN_SECS: u64 = 30;

/// The per-lane cap and route-threshold env mirrors (issue 144): applied
/// after either load path (file or pure env) so an operator's env beats the
/// file, like the shared cap env. Values outside `0..=u32::MAX` /
/// non-finite thresholds are ignored, never fatal.
fn apply_env_overrides(config: &mut AutoPromptConfig) {
    for (env, lane) in [
        (
            "ZED_AUTO_PROMPT_MAX_ACTIVE_CONTINUATION_THREADS_GLM",
            Lane::Glm,
        ),
        (
            "ZED_AUTO_PROMPT_MAX_ACTIVE_CONTINUATION_THREADS_CODEX",
            Lane::Codex,
        ),
        (
            "ZED_AUTO_PROMPT_MAX_ACTIVE_CONTINUATION_THREADS_CLAUDE",
            Lane::Claude,
        ),
    ] {
        if let Some(cap) = std::env::var(env).ok().and_then(|v| v.parse().ok()) {
            let slot = match lane {
                Lane::Glm => &mut config.max_active_continuation_threads_glm,
                Lane::Codex => &mut config.max_active_continuation_threads_codex,
                Lane::Claude => &mut config.max_active_continuation_threads_claude,
            };
            *slot = Some(cap);
        }
    }
    if let Some(left) = std::env::var("ZED_AUTO_PROMPT_ROUTE_USAGE_THRESHOLD_LEFT")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|left| (0.0..=1.0).contains(left))
    {
        config.route_usage_threshold_left = left;
    }
}

/// The provider lanes a cap row can name (issue 144).
#[derive(Clone, Copy)]
enum Lane {
    Glm,
    Codex,
    Claude,
}

/// A zero or malformed countdown is treated as unset rather than failing the
/// whole config file, so the next layer (user setting or default) applies.
fn deserialize_positive_secs<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<u64>, D::Error> {
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(value
        .and_then(|value| value.as_u64())
        .filter(|secs| *secs > 0))
}

impl Default for AutoPromptConfig {
    fn default() -> Self {
        Self {
            system_prompt: None,
            max_iterations: default_max_iterations(),
            max_context_tokens: default_max_context_tokens(),
            backoff_base_ms: default_backoff_base_ms(),
            max_verification_attempts: default_max_verification_attempts(),
            max_llm_retries: default_max_llm_retries(),
            same_thread_token_threshold: default_same_thread_token_threshold(),
            session_limit_margin_secs: default_session_limit_margin_secs(),
            watchdog_timeout_secs: default_watchdog_timeout_secs(),
            watchdog_enabled: default_watchdog_enabled(),
            claude_context_overflow_tokens: default_claude_context_overflow_tokens(),
            housekeeping_command: default_housekeeping_command(),
            elicitation_auto_answer_enabled: default_elicitation_auto_answer_enabled(),
            elicitation_countdown_secs: None,
            permission_auto_answer_enabled: default_permission_auto_answer_enabled(),
            permission_countdown_secs: None,
            paused: default_paused(),
            max_concurrent_streams: default_max_concurrent_streams(),
            max_active_continuation_threads: default_max_active_continuation_threads(),
            max_active_continuation_threads_glm: None,
            max_active_continuation_threads_codex: None,
            max_active_continuation_threads_claude: None,
            route_usage_threshold_left: default_route_usage_threshold_left(),
        }
    }
}

impl AutoPromptConfig {
    /// The lane's configured continuation cap (issue 144): its own row when
    /// the file carries one, else the legacy shared key. `0` = unlimited.
    pub fn cap_for(&self, provider: agent_mail::census::Provider) -> u32 {
        let lane_cap = match provider {
            agent_mail::census::Provider::Glm => self.max_active_continuation_threads_glm,
            agent_mail::census::Provider::Codex => self.max_active_continuation_threads_codex,
            agent_mail::census::Provider::Claude => self.max_active_continuation_threads_claude,
        };
        lane_cap.unwrap_or(self.max_active_continuation_threads)
    }

    /// The route gate as a USED fraction: `1.0 - route_usage_threshold_left`
    /// (the usage snapshots and the comparisons carry used, the setting
    /// spells left — issue 144). Clamped to [0.0, 1.0] so a malformed file
    /// value degrades to the endpoints, never a negative window.
    pub fn route_usage_threshold_used(&self) -> f32 {
        1.0 - self.route_usage_threshold_left.clamp(0.0, 1.0)
    }

    /// Effective Claude overflow gate: `claude_context_overflow_tokens`
    /// when explicitly set (positive), otherwise `max_context_tokens` —
    /// identical to the native-agent gate by default.
    pub fn effective_claude_context_overflow_tokens(&self) -> usize {
        match self.claude_context_overflow_tokens {
            0 => self.max_context_tokens,
            explicit => explicit,
        }
    }

    /// Returns the path to the config file: `~/.config/zed/auto_prompt.json`
    pub fn config_path() -> Result<PathBuf> {
        let config_dir = paths::config_dir();
        Ok(config_dir.join("auto_prompt.json"))
    }

    /// Load config from file, falling back to environment variables.
    pub fn load() -> Result<Self> {
        log::info!("[auto_prompt::config] Loading config...");
        let path = Self::config_path()?;
        log::info!("[auto_prompt::config] Config path: {:?}", path);

        if path.exists() {
            log::info!("[auto_prompt::config] Config file exists, loading from file");
            let content = std::fs::read_to_string(&path)?;
            let mut config: Self = serde_json::from_str(&content)?;
            // The cap is the one key an operator turns down in a hurry (the
            // overnight burn); the env wins over the file so that needs no edit.
            if let Some(cap) = std::env::var("ZED_AUTO_PROMPT_MAX_ACTIVE_CONTINUATION_THREADS")
                .ok()
                .and_then(|v| v.parse().ok())
            {
                config.max_active_continuation_threads = cap;
            }
            apply_env_overrides(&mut config);
            log::info!(
                "[auto_prompt::config] Loaded from file: max_iterations={}",
                config.max_iterations
            );
            return Ok(config);
        }

        log::info!(
            "[auto_prompt::config] Config file not found, loading from environment variables"
        );
        let config = Self::from_env();
        log::info!(
            "[auto_prompt::config] Loaded from env: max_iterations={}",
            config.max_iterations
        );
        Ok(config)
    }

    /// Build config from environment variables.
    fn from_env() -> Self {
        let system_prompt = std::env::var("ZED_AUTO_PROMPT_SYSTEM_PROMPT").ok();

        let max_iterations = std::env::var("ZED_AUTO_PROMPT_MAX_ITERATIONS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or_else(default_max_iterations);

        let max_context_tokens = std::env::var("ZED_AUTO_PROMPT_MAX_CONTEXT_TOKENS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or_else(default_max_context_tokens);

        let claude_context_overflow_tokens =
            std::env::var("ZED_AUTO_PROMPT_CLAUDE_CONTEXT_OVERFLOW_TOKENS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or_else(default_claude_context_overflow_tokens);

        let backoff_base_ms = std::env::var("ZED_AUTO_PROMPT_BACKOFF_BASE_MS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or_else(default_backoff_base_ms);

        let max_verification_attempts = std::env::var("ZED_AUTO_PROMPT_MAX_VERIFICATION_ATTEMPTS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or_else(default_max_verification_attempts);

        let max_llm_retries = std::env::var("ZED_AUTO_PROMPT_MAX_LLM_RETRIES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or_else(default_max_llm_retries);

        let same_thread_token_threshold =
            std::env::var("ZED_AUTO_PROMPT_SAME_THREAD_TOKEN_THRESHOLD")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or_else(default_same_thread_token_threshold);

        let session_limit_margin_secs = std::env::var("ZED_AUTO_PROMPT_SESSION_LIMIT_MARGIN_SECS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or_else(default_session_limit_margin_secs);

        let watchdog_timeout_secs = std::env::var("ZED_AUTO_PROMPT_WATCHDOG_TIMEOUT_SECS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or_else(default_watchdog_timeout_secs);

        let watchdog_enabled = std::env::var("ZED_AUTO_PROMPT_WATCHDOG_ENABLED")
            .ok()
            .map(|v| !matches!(v.as_str(), "0" | "false"))
            .unwrap_or_else(default_watchdog_enabled);

        // Set + non-empty → that command; set + empty → explicitly disabled;
        // unset → default ("housekeeping").
        let housekeeping_command = match std::env::var("ZED_AUTO_PROMPT_HOUSEKEEPING_COMMAND") {
            Ok(v) if !v.trim().is_empty() => Some(v.trim().to_string()),
            Ok(_) => None,
            Err(_) => default_housekeeping_command(),
        };

        let elicitation_auto_answer_enabled =
            std::env::var("ZED_AUTO_PROMPT_ELICITATION_AUTO_ANSWER_ENABLED")
                .ok()
                .map(|v| !matches!(v.as_str(), "0" | "false"))
                .unwrap_or_else(default_elicitation_auto_answer_enabled);

        let elicitation_countdown_secs =
            std::env::var("ZED_AUTO_PROMPT_ELICITATION_COUNTDOWN_SECS")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .filter(|secs| *secs > 0);

        let permission_auto_answer_enabled =
            std::env::var("ZED_AUTO_PROMPT_PERMISSION_AUTO_ANSWER_ENABLED")
                .ok()
                .map(|v| !matches!(v.as_str(), "0" | "false"))
                .unwrap_or_else(default_permission_auto_answer_enabled);

        let permission_countdown_secs = std::env::var("ZED_AUTO_PROMPT_PERMISSION_COUNTDOWN_SECS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|secs| *secs > 0);

        let paused = std::env::var("ZED_AUTO_PROMPT_PAUSED")
            .ok()
            .map(|v| !matches!(v.as_str(), "0" | "false"))
            .unwrap_or_else(default_paused);

        let max_concurrent_streams = std::env::var("ZED_AUTO_PROMPT_MAX_CONCURRENT_STREAMS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or_else(default_max_concurrent_streams);

        let max_active_continuation_threads =
            std::env::var("ZED_AUTO_PROMPT_MAX_ACTIVE_CONTINUATION_THREADS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or_else(default_max_active_continuation_threads);

        let mut config = Self {
            system_prompt,
            max_iterations,
            max_context_tokens,
            backoff_base_ms,
            max_verification_attempts,
            max_llm_retries,
            same_thread_token_threshold,
            session_limit_margin_secs,
            watchdog_timeout_secs,
            watchdog_enabled,
            claude_context_overflow_tokens,
            housekeeping_command,
            elicitation_auto_answer_enabled,
            elicitation_countdown_secs,
            permission_auto_answer_enabled,
            permission_countdown_secs,
            paused,
            max_concurrent_streams,
            max_active_continuation_threads,
            max_active_continuation_threads_glm: None,
            max_active_continuation_threads_codex: None,
            max_active_continuation_threads_claude: None,
            route_usage_threshold_left: default_route_usage_threshold_left(),
        };
        apply_env_overrides(&mut config);
        config
    }

    /// The legacy countdown (`auto_prompt.json` or env) or the shared default.
    pub fn elicitation_countdown_secs(&self) -> u64 {
        self.elicitation_countdown_secs
            .unwrap_or(DEFAULT_ELICITATION_COUNTDOWN_SECS)
    }

    /// The permission countdown (`auto_prompt.json` or env) or the shared
    /// default.
    pub fn permission_countdown_secs(&self) -> u64 {
        self.permission_countdown_secs
            .unwrap_or(DEFAULT_PERMISSION_COUNTDOWN_SECS)
    }

    /// Calculate backoff delay for a given retry count.
    /// Capped at 60 seconds.
    pub fn backoff_delay_ms(&self, retry_count: u32) -> u64 {
        let capped_retry = retry_count.min(5);
        let delay = self.backoff_base_ms * 2u64.pow(capped_retry);
        delay.min(60_000)
    }

    /// Write current config to the config file.
    pub fn save(&self) -> Result<()> {
        let path = Self::config_path()?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(self)?;
        std::fs::write(&path, json)?;

        // Invalidate cache so next load picks up the new config
        crate::invalidate_config_cache();

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn max_context_tokens_defaults_to_200k() {
        // Plan 023 A1 (req 3/4): the gate — below it same-thread, above it
        // the summarize→fork flow. 200k per .docs/009 (256k let threads
        // balloon to 343–413k before forking).
        assert_eq!(default_max_context_tokens(), 200_000);
        assert_eq!(AutoPromptConfig::default().max_context_tokens, 200_000);
    }

    #[test]
    fn claude_context_overflow_tokens_default_follows_native_gate() {
        // 0 = "follow `max_context_tokens`": Claude and native agents fork at
        // the same threshold by default (parity fix, .docs/010).
        assert_eq!(default_claude_context_overflow_tokens(), 0);
        assert_eq!(
            AutoPromptConfig::default().claude_context_overflow_tokens,
            0
        );
        assert_eq!(
            AutoPromptConfig::default().effective_claude_context_overflow_tokens(),
            default_max_context_tokens()
        );
    }

    #[test]
    fn claude_context_overflow_explicit_override_wins() {
        let config: AutoPromptConfig =
            serde_json::from_str(r#"{"claude_context_overflow_tokens": 320000}"#).unwrap();
        assert_eq!(config.effective_claude_context_overflow_tokens(), 320_000);

        let zeroed: AutoPromptConfig =
            serde_json::from_str(r#"{"claude_context_overflow_tokens": 0}"#).unwrap();
        assert_eq!(
            zeroed.effective_claude_context_overflow_tokens(),
            zeroed.max_context_tokens
        );
    }

    #[test]
    fn elicitation_auto_answer_defaults() {
        assert!(default_elicitation_auto_answer_enabled());
        assert_eq!(DEFAULT_ELICITATION_COUNTDOWN_SECS, 10);
        assert!(AutoPromptConfig::default().elicitation_auto_answer_enabled);
        assert_eq!(AutoPromptConfig::default().elicitation_countdown_secs, None);
        assert_eq!(AutoPromptConfig::default().elicitation_countdown_secs(), 10);
    }

    #[test]
    fn elicitation_countdown_legacy_file_value_is_kept() {
        let config: AutoPromptConfig =
            serde_json::from_str(r#"{"elicitation_countdown_secs": 60}"#).unwrap();
        assert_eq!(config.elicitation_countdown_secs, Some(60));
        assert_eq!(config.elicitation_countdown_secs(), 60);

        let missing: AutoPromptConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(missing.elicitation_countdown_secs(), 10);
    }

    #[test]
    fn elicitation_countdown_invalid_values_fall_back_to_default() {
        for raw in [
            r#"{"elicitation_countdown_secs": 0}"#,
            r#"{"elicitation_countdown_secs": -5}"#,
            r#"{"elicitation_countdown_secs": "ten"}"#,
            r#"{"elicitation_countdown_secs": null}"#,
        ] {
            let config: AutoPromptConfig = serde_json::from_str(raw).unwrap();
            assert_eq!(config.elicitation_countdown_secs, None, "{raw}");
            assert_eq!(config.elicitation_countdown_secs(), 10, "{raw}");
        }
    }

    #[test]
    fn permission_auto_answer_defaults() {
        assert!(default_permission_auto_answer_enabled());
        assert_eq!(DEFAULT_PERMISSION_COUNTDOWN_SECS, 30);
        assert!(AutoPromptConfig::default().permission_auto_answer_enabled);
        assert_eq!(AutoPromptConfig::default().permission_countdown_secs, None);
        assert_eq!(AutoPromptConfig::default().permission_countdown_secs(), 30);
    }

    #[test]
    fn permission_countdown_file_value_is_kept_and_invalid_falls_back() {
        let config: AutoPromptConfig =
            serde_json::from_str(r#"{"permission_countdown_secs": 120}"#).unwrap();
        assert_eq!(config.permission_countdown_secs, Some(120));
        assert_eq!(config.permission_countdown_secs(), 120);

        for raw in [
            r#"{}"#,
            r#"{"permission_countdown_secs": 0}"#,
            r#"{"permission_countdown_secs": "thirty"}"#,
        ] {
            let config: AutoPromptConfig = serde_json::from_str(raw).unwrap();
            assert_eq!(config.permission_countdown_secs(), 30, "{raw}");
        }
    }

    #[test]
    fn housekeeping_command_defaults_to_housekeeping() {
        // Plan 023 E (req 6): default command name, overridable/disablable.
        assert_eq!(
            default_housekeeping_command(),
            Some("housekeeping".to_string())
        );
        assert_eq!(
            AutoPromptConfig::default().housekeeping_command,
            Some("housekeeping".to_string())
        );
    }

    #[test]
    fn serde_missing_fields_fall_back_to_defaults() {
        let config: AutoPromptConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(config.max_context_tokens, 200_000);
        assert_eq!(config.claude_context_overflow_tokens, 0);
        assert_eq!(config.effective_claude_context_overflow_tokens(), 200_000);
        assert_eq!(
            config.housekeeping_command,
            Some("housekeeping".to_string())
        );
    }

    #[test]
    fn serde_null_housekeeping_command_disables() {
        let config: AutoPromptConfig =
            serde_json::from_str(r#"{"housekeeping_command": null}"#).unwrap();
        assert_eq!(config.housekeeping_command, None);
    }

    #[test]
    fn paused_defaults_false_and_explicit_true_roundtrips() {
        let config: AutoPromptConfig = serde_json::from_str("{}").unwrap();
        assert!(!config.paused);
        assert!(!AutoPromptConfig::default().paused);
        let config: AutoPromptConfig = serde_json::from_str(r#"{"paused": true}"#).unwrap();
        assert!(config.paused);
    }

    #[test]
    fn max_concurrent_streams_defaults_and_overrides() {
        // Issue 018: the dispatch cap must be raiseable for multi-agent
        // workloads; missing field falls back to the issue-006 default, and
        // 0 means unlimited.
        assert_eq!(default_max_concurrent_streams(), 2);
        assert_eq!(
            AutoPromptConfig::default().max_concurrent_streams,
            DEFAULT_MAX_CONCURRENT_STREAMS
        );
        let config: AutoPromptConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(config.max_concurrent_streams, 2);
        let config: AutoPromptConfig =
            serde_json::from_str(r#"{"max_concurrent_streams": 6}"#).unwrap();
        assert_eq!(config.max_concurrent_streams, 6);
        let config: AutoPromptConfig =
            serde_json::from_str(r#"{"max_concurrent_streams": 0}"#).unwrap();
        assert_eq!(config.max_concurrent_streams, 0);
    }

    #[test]
    fn per_lane_caps_default_to_the_shared_key_and_fall_back_per_lane() {
        // Issue 144: defaults 2/2/2 (shared default 2), a lane row overrides
        // that lane only, `0` = unlimited per lane.
        let config = AutoPromptConfig::default();
        for provider in [
            agent_mail::census::Provider::Glm,
            agent_mail::census::Provider::Codex,
            agent_mail::census::Provider::Claude,
        ] {
            assert_eq!(config.cap_for(provider), 2, "{provider:?}");
        }

        let config: AutoPromptConfig =
            serde_json::from_str(r#"{"max_active_continuation_threads_glm": 4}"#).unwrap();
        assert_eq!(config.cap_for(agent_mail::census::Provider::Glm), 4);
        assert_eq!(config.cap_for(agent_mail::census::Provider::Codex), 2);
        assert_eq!(config.cap_for(agent_mail::census::Provider::Claude), 2);

        // Legacy shared key still steers every lane without its own row.
        let config: AutoPromptConfig =
            serde_json::from_str(r#"{"max_active_continuation_threads": 5}"#).unwrap();
        for provider in [
            agent_mail::census::Provider::Glm,
            agent_mail::census::Provider::Codex,
            agent_mail::census::Provider::Claude,
        ] {
            assert_eq!(config.cap_for(provider), 5, "{provider:?}");
        }

        let config: AutoPromptConfig =
            serde_json::from_str(r#"{"max_active_continuation_threads_codex": 0}"#).unwrap();
        assert_eq!(config.cap_for(agent_mail::census::Provider::Codex), 0);
    }

    #[test]
    fn route_usage_threshold_left_defaults_to_75_and_converts_to_used() {
        // Issue 144: 0.75 left = 0.25 used (down from the hardcoded
        // 0.60-used gate of issue 143); clamped, never negative.
        assert_eq!(default_route_usage_threshold_left(), 0.75);
        let config = AutoPromptConfig::default();
        assert_eq!(config.route_usage_threshold_used(), 0.25);
        let config: AutoPromptConfig =
            serde_json::from_str(r#"{"route_usage_threshold_left": 0.4}"#).unwrap();
        assert_eq!(config.route_usage_threshold_used(), 0.6);
        let config: AutoPromptConfig =
            serde_json::from_str(r#"{"route_usage_threshold_left": 5.0}"#).unwrap();
        assert_eq!(config.route_usage_threshold_used(), 0.0);
        let config: AutoPromptConfig =
            serde_json::from_str(r#"{"route_usage_threshold_left": -1.0}"#).unwrap();
        assert_eq!(config.route_usage_threshold_used(), 1.0);
    }

    #[test]
    fn max_active_continuation_threads_defaults_to_two_and_overrides() {
        // Issue 124: the owner's "3 should be a const that can adjust
        // later"; issue 144 moved the default to 2 (2/2/2 across lanes).
        assert_eq!(
            AutoPromptConfig::default().max_active_continuation_threads,
            2
        );
        let config: AutoPromptConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(config.max_active_continuation_threads, 2);
        let config: AutoPromptConfig =
            serde_json::from_str(r#"{"max_active_continuation_threads": 5}"#).unwrap();
        assert_eq!(config.max_active_continuation_threads, 5);
    }
}
