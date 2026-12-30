//! Fork-owned agent settings content (plan 038), kept out of `agent.rs` so
//! upstream syncs don't conflict on it. Flattened into `AgentSettingsContent`.

use crate::LanguageModelSelection;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use settings_macros::{MergeFrom as MergeFromDerive, with_fallible_options};
use std::num::NonZeroU32;

use crate::merge_from::MergeFrom;

#[with_fallible_options]
#[derive(Clone, PartialEq, Serialize, Deserialize, JsonSchema, MergeFromDerive, Debug, Default)]
pub struct ForkAgentSettingsContent {
    /// Whether the `request_verdict` tool is registered for native agent
    /// threads (verdict ping-pong, `.proposals/001_claude_sub_agent_verdict.md`).
    /// Purely user-invoked (button / right-click menu), so on by default; the
    /// GOAT benchmark (`.issues/016`) decides whether it stays.
    ///
    /// Default: true
    pub verdict_ping_pong: Option<bool>,

    /// The model for the reviewer subagent spawned by the `request_verdict`
    /// tool. Defaults to the parent agent's model when not specified.
    pub verdict_model: Option<LanguageModelSelection>,

    /// Maximum rounds per `request_verdict` negotiation before the tool
    /// refuses further calls.
    ///
    /// Default: 3
    pub verdict_max_rounds: Option<usize>,

    /// Which backend provides the reviewer thread for the `request_verdict`
    /// tool. `native` spawns a subagent pinned to `verdict_model` (requires an
    /// Anthropic API key for a Claude reviewer); `claude_code` spawns an
    /// off-screen Claude Code session on its existing connection (subscription
    /// auth, no API key).
    ///
    /// Default: native
    pub verdict_reviewer: Option<VerdictReviewerSetting>,

    /// A second reviewer model offered next to the primary verdict entry
    /// ("Verdict with <provider>", e.g. GLM). When set, `request_verdict`
    /// accepts `reviewer: "secondary"` and runs the review as a native
    /// subagent pinned to this model, so multi-key providers rotate keys as
    /// usual. Unset hides the secondary entry.
    ///
    /// Default: null
    pub verdict_secondary_model: Option<LanguageModelSelection>,

    /// Runs the `claude_code` reviewer as a cheaper executor model that
    /// consults a stronger advisor model through Claude Code's advisor tool
    /// (`.issues/067`), for example
    /// `{ "executor_model": "sonnet", "advisor_model": "fable" }`. If the
    /// advisor session cannot be created the reviewer falls back to the plain
    /// `claude_code` session. Unset keeps the plain session.
    ///
    /// Default: null
    pub verdict_advisor: Option<VerdictAdvisorSetting>,

    /// Whether to symlink `~/.claude/CLAUDE.md` to your user-global `AGENTS.md`,
    /// so Claude Code reads the same personal instructions Zed's agent does.
    ///
    /// Only applies when Claude Code is installed (`~/.claude` exists) and an
    /// `AGENTS.md` exists. An existing `CLAUDE.md` is never replaced.
    ///
    /// Default: true
    pub claude_md_symlink: Option<bool>,

    /// Whether to symlink `CLAUDE.md` to `AGENTS.md` in the root of each project
    /// you open, so Claude Code reads the same project instructions Zed's agent
    /// does.
    ///
    /// Off by default because it adds an untracked file to the repository. An
    /// existing `CLAUDE.md` is never replaced.
    ///
    /// Default: false
    pub project_claude_md_symlink: Option<bool>,

    /// Whether auto_prompt should steal keyboard focus when it creates a
    /// new background continuation thread.
    ///
    /// When false (the default) the new thread is still created and becomes
    /// the panel's base view, but keyboard focus stays wherever the user
    /// left it — typing in another thread, an editor, or a terminal is not
    /// interrupted. Set to true to have the new thread's composer focused
    /// automatically.
    ///
    /// Default: false
    pub auto_focus_new_thread: Option<bool>,

    /// When set, tool permission prompts are automatically answered with the
    /// least-privileged "allow" option after this many seconds, so unattended
    /// agent runs don't stall waiting for confirmation. The prompt shows a
    /// countdown while it is pending. Answering manually cancels the countdown.
    /// Applies to the native agent and to external agents (ACP). Prompts that
    /// are decisions rather than allow/deny grants (e.g. the sandbox-fallback
    /// retry choice) are never auto-answered.
    ///
    /// Default: null (prompts wait indefinitely)
    pub auto_allow_permissions_after_seconds: Option<u64>,

    /// Maximum time to wait for a streamed completion event from the language
    /// model before treating the stream as dead and retrying the request.
    /// Guards against providers that accept the HTTP connection but then
    /// never deliver SSE events, which would otherwise wedge the thread in
    /// `Generating` until the auto-prompt watchdog intervenes. The timeout
    /// only fires when no tool results are pending; while tools run, a silent
    /// stream is legitimate. Set to 0 to disable.
    ///
    /// Default: 240
    pub stream_idle_timeout_secs: Option<u64>,

    /// Whether external agents (ACP) are offered the subagents capability, so
    /// subagents they launch, including Claude Code's background agents,
    /// appear in the thread as cards with a live running / done status.
    ///
    /// Negotiated when an agent connection starts, so a change applies to
    /// agents started afterwards.
    ///
    /// Default: true
    pub external_subagents: Option<bool>,
    /// Minutes between orchestrator watchdog ticks on the `agent-mail`
    /// orchestrator rig (plan 048). Applied to that rig whenever it changes;
    /// unset leaves the rig's own setting (default 10) alone.
    ///
    /// Default: null
    pub agent_mail_watch_interval_minutes: Option<u64>,

    /// Whether mail that arrives for an inbox no live thread claims spawns a
    /// new native thread to answer it (plan 053). The spawned thread is
    /// titled `[M] <inbox name>` and keeps answering as that inbox, so
    /// replies thread back to it. `fyi` mail, broadcasts, machine-generated
    /// `zed-*` addresses, and the shared `_any` inbox never spawn. At most 8
    /// mail-spawned threads are live at once. A remote work trigger: enable
    /// per rig (worker rigs yes, an owner's laptop no).
    ///
    /// A `zed-*` address is not gated by this setting: mail holding a waking
    /// message for one resumes that saved thread even when spawning is off,
    /// so a stopped thread is woken by its mail instead of staying parked
    /// until the user clicks it (issue 075).
    ///
    /// Default: false
    pub agent_mail_spawn_threads: Option<bool>,

    /// How many mail-driven threads (mail-spawned `[M]` threads plus mail-
    /// resumed threads pinned without a panel view) may be live at once
    /// (issue 065 lane 2). The poller claims waking mail for that many
    /// threads per tick; the rest stay parked in their inboxes and resume as
    /// pinned threads free up. Values below 1 are treated as 1 — a box that
    /// parks more threads than the default 8 raises this.
    ///
    /// Default: 8
    pub mail_spawn_thread_cap: Option<usize>,

    /// Auto-Prompt settings shared by every agent (Codex, Claude and the
    /// native agent).
    pub auto_prompt: Option<AutoPromptSettingsContent>,
}

/// Auto-Prompt settings under `agent.auto_prompt`.
#[with_fallible_options]
#[derive(Clone, PartialEq, Serialize, Deserialize, JsonSchema, MergeFromDerive, Debug, Default)]
pub struct AutoPromptSettingsContent {
    /// Seconds an unanswered choice card waits on a thread with Auto-Prompt
    /// enabled before its first option is submitted. A countdown already on
    /// screen keeps its original deadline. When unset here, a value in
    /// `~/.config/zed/auto_prompt.json` or `ZED_AUTO_PROMPT_ELICITATION_COUNTDOWN_SECS`
    /// still applies.
    ///
    /// Default: 10
    pub elicitation_countdown_secs: Option<NonZeroU32>,

    /// Seconds a tool-permission confirmation waits on a thread with
    /// Auto-Prompt enabled before the default model decides it (conservative
    /// fallback: reject once). When unset here, a value in
    /// `~/.config/zed/auto_prompt.json` or `ZED_AUTO_PROMPT_PERMISSION_COUNTDOWN_SECS`
    /// still applies.
    ///
    /// Default: 30
    pub permission_countdown_secs: Option<NonZeroU32>,
}

/// Fork agent settings as they load through [`AgentSettingsContent`]'s
/// `#[serde(flatten)]` field. A transparent wrapper around
/// [`ForkAgentSettingsContent`] that accepts BOTH spellings: the documented
/// flat keys directly under `agent` (`agent.mail_spawn_thread_cap`) and the
/// legacy nested object (`agent.fork.mail_spawn_thread_cap`). The nested
/// spelling existed in operator settings before any key was honored through
/// it (measured live 2026-12-02 — it read silently inert); the flat key wins
/// when both spellings carry the same key.
#[derive(Clone, PartialEq, Serialize, JsonSchema, Debug, Default)]
#[serde(transparent)]
pub struct ForkAgentSettingsContentCompat(pub ForkAgentSettingsContent);

impl<'de> Deserialize<'de> for ForkAgentSettingsContentCompat {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize, Default)]
        struct WithNested {
            /// The legacy nested object.
            #[serde(default)]
            fork: Option<ForkAgentSettingsContent>,
            /// The documented flat keys.
            #[serde(flatten)]
            direct: ForkAgentSettingsContent,
        }
        let WithNested { fork, direct } = WithNested::deserialize(deserializer)?;
        let mut out = direct;
        if let Some(nested) = fork {
            out.fill_unset_from(&nested);
        }
        Ok(Self(out))
    }
}

impl MergeFrom for ForkAgentSettingsContentCompat {
    fn merge_from(&mut self, other: &Self) {
        self.0.merge_from(&other.0);
    }
}

impl ForkAgentSettingsContent {
    /// The compat rule (issue 065 lane 2): the nested `fork` object only
    /// fills keys the flat spelling left unset — the documented flat key
    /// wins on conflict.
    fn fill_unset_from(&mut self, nested: &Self) {
        if self.verdict_ping_pong.is_none() {
            self.verdict_ping_pong = nested.verdict_ping_pong;
        }
        if self.verdict_model.is_none() {
            self.verdict_model = nested.verdict_model.clone();
        }
        if self.verdict_max_rounds.is_none() {
            self.verdict_max_rounds = nested.verdict_max_rounds;
        }
        if self.verdict_reviewer.is_none() {
            self.verdict_reviewer = nested.verdict_reviewer.clone();
        }
        if self.verdict_secondary_model.is_none() {
            self.verdict_secondary_model = nested.verdict_secondary_model.clone();
        }
        if self.verdict_advisor.is_none() {
            self.verdict_advisor = nested.verdict_advisor.clone();
        }
        if self.claude_md_symlink.is_none() {
            self.claude_md_symlink = nested.claude_md_symlink;
        }
        if self.project_claude_md_symlink.is_none() {
            self.project_claude_md_symlink = nested.project_claude_md_symlink;
        }
        if self.auto_focus_new_thread.is_none() {
            self.auto_focus_new_thread = nested.auto_focus_new_thread;
        }
        if self.auto_allow_permissions_after_seconds.is_none() {
            self.auto_allow_permissions_after_seconds = nested.auto_allow_permissions_after_seconds;
        }
        if self.stream_idle_timeout_secs.is_none() {
            self.stream_idle_timeout_secs = nested.stream_idle_timeout_secs;
        }
        if self.external_subagents.is_none() {
            self.external_subagents = nested.external_subagents;
        }
        if self.agent_mail_watch_interval_minutes.is_none() {
            self.agent_mail_watch_interval_minutes = nested.agent_mail_watch_interval_minutes;
        }
        if self.agent_mail_spawn_threads.is_none() {
            self.agent_mail_spawn_threads = nested.agent_mail_spawn_threads;
        }
        if self.mail_spawn_thread_cap.is_none() {
            self.mail_spawn_thread_cap = nested.mail_spawn_thread_cap;
        }
        if self.auto_prompt.is_none() {
            self.auto_prompt = nested.auto_prompt.clone();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn nested_fork_object_fills_unset_keys() {
        // The operator spelling measured inert on amo before the compat lift.
        let content: ForkAgentSettingsContentCompat =
            serde_json::from_value(json!({ "fork": { "agent_mail_spawn_threads": true } }))
                .unwrap();
        assert_eq!(content.0.agent_mail_spawn_threads, Some(true));
    }

    #[test]
    fn flat_keys_still_parse_directly() {
        let content: ForkAgentSettingsContentCompat = serde_json::from_value(json!({
            "mail_spawn_thread_cap": 24,
            "agent_mail_spawn_threads": true,
        }))
        .unwrap();
        assert_eq!(content.0.mail_spawn_thread_cap, Some(24));
        assert_eq!(content.0.agent_mail_spawn_threads, Some(true));
    }

    #[test]
    fn flat_key_wins_on_conflict_nested_fills_unset() {
        let content: ForkAgentSettingsContentCompat = serde_json::from_value(json!({
            "mail_spawn_thread_cap": 24,
            "fork": {
                "mail_spawn_thread_cap": 8,
                "agent_mail_spawn_threads": true,
            },
        }))
        .unwrap();
        assert_eq!(content.0.mail_spawn_thread_cap, Some(24));
        assert_eq!(content.0.agent_mail_spawn_threads, Some(true));
    }

    #[test]
    fn nested_object_through_the_full_settings_shape() {
        // The live failure shape (amo 2026-12-02): the nested object one
        // level further down, deserialized through the flattened
        // `AgentSettingsContent` inside the whole `SettingsContent`.
        let content: crate::SettingsContent = serde_json::from_value(json!({
            "agent": { "fork": { "mail_spawn_thread_cap": 32 } }
        }))
        .unwrap();
        let agent = content.agent.unwrap();
        assert_eq!(agent.fork.0.mail_spawn_thread_cap, Some(32));
    }

    #[test]
    fn round_trip_serializes_flat() {
        let compat = ForkAgentSettingsContentCompat(ForkAgentSettingsContent {
            mail_spawn_thread_cap: Some(24),
            ..Default::default()
        });
        let serialized = serde_json::to_value(&compat).unwrap();
        assert_eq!(serialized, json!({ "mail_spawn_thread_cap": 24 }));
    }
}

/// Model pairing for the advisor route of the `claude_code` verdict reviewer.
/// Both are Claude Code model names or aliases.
#[with_fallible_options]
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, MergeFromDerive, PartialEq)]
pub struct VerdictAdvisorSetting {
    /// The model that runs the reviewer session and writes the verdict.
    pub executor_model: String,
    /// The model the executor consults before answering.
    pub advisor_model: String,
}

/// Which backend provides the reviewer thread for the `request_verdict` tool.
#[derive(Clone, Default, Debug, Serialize, Deserialize, JsonSchema, MergeFromDerive, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum VerdictReviewerSetting {
    /// Subagent pinned to `verdict_model` (inherits parent model when unset).
    /// Opt in via `agent.verdict_reviewer = "native"`.
    Native,
    /// Off-screen Claude Code session on its existing connection — uses
    /// Claude Code's own subscription auth, no Anthropic API key required.
    /// Default. Requires Claude Code connected in the agent panel; errors
    /// honestly when absent — never falls back to the worker's own model.
    #[default]
    ClaudeCode,
}
