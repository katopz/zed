//! Fork-owned agent settings (plan 038), kept out of `agent_settings.rs` so
//! upstream syncs don't conflict on them.

use settings::{
    ForkAgentSettingsContent, LanguageModelSelection, VerdictAdvisorSetting, VerdictReviewerSetting,
};

/// Default for `AgentSettings::stream_idle_timeout_secs`.
pub const DEFAULT_STREAM_IDLE_TIMEOUT_SECS: u64 = 240;

/// Default for `AgentSettings::verdict_max_rounds` (proposal 001).
pub const DEFAULT_VERDICT_MAX_ROUNDS: usize = 3;

/// Hard ceiling on concurrent mail-driven (resumed or spawned) threads,
/// whatever `mail_spawn_thread_cap` says (issue 099). Each one runs turns
/// on the same rate-limited model pool; a restart with dozens of parked
/// wakes drained tokens and kept the provider rate-limited.
pub const MAX_MAIL_SPAWN_THREAD_CAP: usize = 3;

/// Default for `AgentSettings::fork.mail_spawn_thread_cap`.
pub const DEFAULT_MAIL_SPAWN_THREAD_CAP: usize = MAX_MAIL_SPAWN_THREAD_CAP;

#[derive(Clone, Debug)]
pub struct ForkAgentSettings {
    /// Whether the `request_verdict` tool is registered for native agent
    /// threads (verdict ping-pong, proposal 001). User-invoked only; set
    /// false to opt out while the GOAT benchmark runs.
    pub verdict_ping_pong: bool,
    /// Model for the `request_verdict` reviewer subagent. `None` inherits the
    /// parent thread's model.
    pub verdict_model: Option<LanguageModelSelection>,
    /// Hard cap on `request_verdict` rounds per negotiation.
    pub verdict_max_rounds: usize,
    /// Which backend provides the reviewer thread for `request_verdict`.
    pub verdict_reviewer: VerdictReviewerSetting,
    /// Model for the secondary verdict entry (`reviewer: "secondary"`).
    /// `None` hides that entry.
    pub verdict_secondary_model: Option<LanguageModelSelection>,
    /// Executor and advisor models for the `claude_code` reviewer's advisor
    /// route. `None` keeps the plain session.
    pub verdict_advisor: Option<VerdictAdvisorSetting>,
    pub claude_md_symlink: bool,
    pub project_claude_md_symlink: bool,
    /// Whether auto_prompt should steal keyboard focus when it creates a new
    /// background continuation thread. Default: false (don't steal focus).
    pub auto_focus_new_thread: bool,
    /// When set, tool permission prompts are automatically answered with the
    /// least-privileged "allow" option after this many seconds. Default:
    /// None (prompts wait indefinitely).
    pub auto_allow_permissions_after_seconds: Option<u64>,
    /// Maximum time to wait for a streamed completion event before treating
    /// the stream as dead and retrying. 0 disables the timeout. Default: 240
    /// seconds — long enough for time-to-first-token on very large contexts
    /// (issue 074), short enough that a wedged stream recovers without the
    /// watchdog.
    pub stream_idle_timeout_secs: u64,
    /// Whether external agents are offered the ACP subagents capability.
    pub external_subagents: bool,
    /// Watchdog interval pushed to the agent-mail orchestrator rig (plan 048).
    pub agent_mail_watch_interval_minutes: Option<u64>,
    /// Whether mail for an inbox no live thread claims spawns a new `[M]`-
    /// titled thread (plan 053). Default: false. Mail addressed to a specific
    /// `zed-*` inbox is not affected: its saved thread is resumed whenever it
    /// holds waking mail (issue 075), spawn setting or not.
    pub agent_mail_spawn_threads: bool,
    /// How many mail-driven threads (spawned plus resumed-without-a-panel)
    /// may be pinned live at once (issue 065 lane 2). Shared by the spawn and
    /// resume budget; clamped to at least 1, so a typo'd 0 parks everything
    /// instead of silently disabling mail-driven threads — to stop spawns,
    /// turn `agent_mail_spawn_threads` off instead.
    pub mail_spawn_thread_cap: usize,
}

impl ForkAgentSettings {
    pub(crate) fn from_content(content: ForkAgentSettingsContent) -> Self {
        Self {
            verdict_ping_pong: content.verdict_ping_pong.unwrap_or(true),
            verdict_model: content.verdict_model,
            verdict_max_rounds: content
                .verdict_max_rounds
                .unwrap_or(DEFAULT_VERDICT_MAX_ROUNDS),
            verdict_reviewer: content.verdict_reviewer.unwrap_or_default(),
            verdict_secondary_model: content.verdict_secondary_model,
            verdict_advisor: content.verdict_advisor,
            claude_md_symlink: content.claude_md_symlink.unwrap_or(true),
            project_claude_md_symlink: content.project_claude_md_symlink.unwrap_or(false),
            auto_focus_new_thread: content.auto_focus_new_thread.unwrap_or(false),
            auto_allow_permissions_after_seconds: content.auto_allow_permissions_after_seconds,
            stream_idle_timeout_secs: content
                .stream_idle_timeout_secs
                .unwrap_or(DEFAULT_STREAM_IDLE_TIMEOUT_SECS),
            external_subagents: content.external_subagents.unwrap_or(true),
            agent_mail_watch_interval_minutes: content.agent_mail_watch_interval_minutes,
            agent_mail_spawn_threads: content.agent_mail_spawn_threads.unwrap_or(false),
            mail_spawn_thread_cap: content
                .mail_spawn_thread_cap
                .unwrap_or(DEFAULT_MAIL_SPAWN_THREAD_CAP)
                .clamp(1, MAX_MAIL_SPAWN_THREAD_CAP),
        }
    }
}
