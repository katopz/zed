//! Permission auto-decision: keeps auto-prompt chains moving when a worker
//! blocks on a tool-call confirmation (`session/request_permission`).
//!
//! A thread awaiting a confirmation never stops, so `on_thread_stopped` and
//! every other auto-prompt recovery path is unreachable — the job is stuck
//! until a human approves. When auto-prompt is enabled for the thread:
//!
//! 1. Primary: an LLM reasoning call picks the best offered option. When it
//!    returns before the countdown, the picked option is dispatched (its name
//!    must match an offered option verbatim).
//! 2. Backstop: if reasoning fails or is slower than the countdown, the
//!    conservative fallback dispatches — reject once, never reject always.
//!
//! The decision is fenced: options that grant "always" permission or reject
//! forever are never auto-picked (prompt rule + validation), and requests
//! that offer no reject-kind option or carry `AuthorizationKind::ActionChoice`
//! (choose-next-action prompts that are not allow/reject) stay manual.
//! Responses are idempotent: if the user answers first, the request is gone
//! and the dispatch recheck drops the decision.

use acp_thread::{
    AcpThread, AuthorizationKind, PermissionOptions, PermissionRequestId, PermissionRequest,
    SelectedPermissionOutcome,
};
use agent_client_protocol::schema::v2 as acp;
use anyhow::Context as _;
use futures::{StreamExt, future, pin_mut};
use language_model::{
    LanguageModel, LanguageModelCompletionEvent, LanguageModelRequest, LanguageModelRequestMessage,
    Role,
};
use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::ConversationView;

/// Byte budget for the request summary (title + subject) fed to the decider.
const SUMMARY_BUDGET_BYTES: usize = 600;
/// Byte budget for the serialized tool-call input fed to the decider.
const INPUT_BUDGET_BYTES: usize = 2000;
/// Hard timeout on the reasoning call itself, so the countdown backstop is
/// the only unbounded wait.
const DECISION_CALL_TIMEOUT_SECS: u64 = 45;

/// One offered option, flattened from the legacy `PermissionOptions` shapes
/// or the generic request's option list.
#[derive(Clone, Debug, PartialEq, Eq)]
struct DecisionOption {
    option_id: acp::PermissionOptionId,
    name: String,
    kind: acp::PermissionOptionKind,
}

impl DecisionOption {
    /// Auto-picks must never persist a rule: no "allow always", no
    /// "reject always".
    fn grants_or_denies_forever(&self) -> bool {
        matches!(
            self.kind,
            acp::PermissionOptionKind::AllowAlways | acp::PermissionOptionKind::RejectAlways
        )
    }
}

/// What is being asked, in the decider's terms.
#[derive(Clone, Debug)]
struct DecisionContext {
    /// Human-readable summary of the request (tool call or command).
    summary: String,
    options: Vec<DecisionOption>,
    /// Generic requests dispatch through `select_permission_option`; legacy
    /// tool-call requests through `authorize_permission_request`.
    is_generic: bool,
}

impl DecisionContext {
    /// The conservative fallback: reject this once. Never rejects forever —
    /// when the request offers no reject-once option the request stays with
    /// the human.
    fn fallback_option(&self) -> Option<&DecisionOption> {
        self.options
            .iter()
            .find(|option| option.kind == acp::PermissionOptionKind::RejectOnce)
    }

    /// The option matching a reasoned answer's option name verbatim, minus
    /// forever-granting options.
    fn resolve_choice(&self, answer: Option<&str>) -> Option<&DecisionOption> {
        let name = answer?.trim();
        self.options
            .iter()
            .find(|option| option.name.trim() == name && !option.grants_or_denies_forever())
    }
}

fn describe_kind(kind: &acp::PermissionOptionKind) -> String {
    match kind {
        acp::PermissionOptionKind::AllowOnce => "allow once".to_string(),
        acp::PermissionOptionKind::AllowAlways => "allow always".to_string(),
        acp::PermissionOptionKind::RejectOnce => "reject once".to_string(),
        acp::PermissionOptionKind::RejectAlways => "reject always".to_string(),
        acp::PermissionOptionKind::Other(other) => format!("other ({other})"),
        _ => "unknown".to_string(),
    }
}

fn decision_option(option: &acp::PermissionOption) -> DecisionOption {
    DecisionOption {
        option_id: option.option_id.clone(),
        name: option.name.clone(),
        kind: option.kind.clone(),
    }
}

/// Legacy requests carry `PermissionOptions`, which folds flat lists and
/// dropdown choices into one option set.
fn flatten_legacy_options(options: &PermissionOptions) -> Vec<DecisionOption> {
    match options {
        PermissionOptions::Flat(options) => options.iter().map(decision_option).collect(),
        PermissionOptions::Dropdown(choices)
        | PermissionOptions::DropdownWithPatterns { choices, .. } => choices
            .iter()
            .flat_map(|choice| [decision_option(&choice.allow), decision_option(&choice.deny)])
            .collect(),
    }
}

fn truncate_on_char_boundary(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        text
    } else {
        &text[..text.floor_char_boundary(max_bytes)]
    }
}

/// Build the decider context for a pending request, or `None` when the
/// request must stay manual: no offered options, no reject-kind fallback,
/// or an action choice (not allow/reject).
fn decision_context(thread: &AcpThread, request: &PermissionRequest) -> Option<DecisionContext> {
    if let Some(tool_call_id) = request.legacy_tool_call_id() {
        if request.legacy_kind() != Some(AuthorizationKind::PermissionGrant) {
            return None;
        }
        let options = request
            .legacy_options()
            .map(flatten_legacy_options)
            .unwrap_or_default();
        let context = DecisionContext {
            summary: tool_call_summary(thread, tool_call_id.clone()),
            options,
            is_generic: false,
        };
        return finished_context(context);
    }

    let request = request.generic_request()?;
    let mut summary = request.title.clone();
    if let Some(description) = &request.description {
        summary.push_str("\n");
        summary.push_str(description);
    }
    if let Some(acp::RequestPermissionSubject::Command(command)) = request.subject.as_ref() {
        summary.push_str(&format!(
            "\nCommand: {}\nWorking directory: {}",
            command.command,
            command.cwd.0.display()
        ));
    }
    if let Some(acp::RequestPermissionSubject::ToolCall(subject)) = request.subject.as_ref() {
        summary.push('\n');
        summary.push_str(&tool_call_summary(
            thread,
            subject.tool_call.tool_call_id.clone(),
        ));
    }
    let context = DecisionContext {
        summary: truncate_on_char_boundary(&summary, SUMMARY_BUDGET_BYTES).to_string(),
        options: request.options.iter().map(decision_option).collect(),
        is_generic: true,
    };
    finished_context(context)
}

/// Common manual-eligibility gate: the decision must always be able to land
/// on a conservative reject, so requests without a reject-kind option stay
/// with the human.
fn finished_context(context: DecisionContext) -> Option<DecisionContext> {
    if context.options.is_empty() || context.fallback_option().is_none() {
        return None;
    }
    Some(context)
}

fn tool_call_summary(thread: &AcpThread, tool_call_id: acp::ToolCallId) -> String {
    let Some((_, tool_call)) = thread.tool_call(&tool_call_id) else {
        return String::new();
    };
    let mut summary = tool_call
        .name
        .clone()
        .or_else(|| tool_call.tool_name.clone())
        .map(|name| name.to_string())
        .unwrap_or_else(|| "Unnamed tool call".to_string());
    if let Some(raw_input) = tool_call
        .raw_input
        .as_ref()
        .and_then(|input| serde_json::to_string_pretty(input).ok())
    {
        summary.push_str("\nInput: ");
        summary.push_str(truncate_on_char_boundary(&raw_input, INPUT_BUDGET_BYTES));
    }
    truncate_on_char_boundary(&summary, SUMMARY_BUDGET_BYTES + INPUT_BUDGET_BYTES).to_string()
}

const PERMISSION_DECIDER_SYSTEM_PROMPT: &str = r#"You decide tool-permission requests on behalf of an autonomous coding agent's operator. The worker agent is blocked waiting for a human to approve or reject a tool call; your decision keeps the chain moving.

Rules:
1. ALLOW only clearly safe, reversible work that fits the described work: reading, searching, listing files, routine edits inside the project, running tests or builds.
2. NEVER pick an option that grants permission forever (allow always) or rejects forever (reject always). Prefer the once-only variant of whichever side you choose.
3. REJECT when the action is destructive or irreversible (deleting data, force-push, deploy/publish, spending money, external side effects), when it does not match the described work, or when you cannot tell what it actually does.
4. The option name in your answer MUST be one of the offered options, verbatim.

Respond with a SINGLE JSON object, no prose, no markdown fences:
{"option": "<exact option name>", "reason": "<one line why>"}
or {"option": null}"#;

#[derive(Debug, serde::Deserialize)]
struct ReasonedDecision {
    option: Option<String>,
    #[serde(default)]
    reason: Option<String>,
}

fn parse_reasoned_decision(text: &str) -> Option<ReasonedDecision> {
    let start = text.find('{')?;
    let end = text.rfind('}')?;
    let parsed: ReasonedDecision = serde_json::from_str(&text[start..=end]).ok()?;
    if parsed
        .option
        .as_ref()
        .is_some_and(|option| option.trim().is_empty())
    {
        return None;
    }
    Some(parsed)
}

async fn call_decider(
    model: &LanguageModel,
    context: &DecisionContext,
    cx: &gpui::AsyncApp,
) -> anyhow::Result<ReasonedDecision> {
    let options_list = context
        .options
        .iter()
        .map(|option| format!("- \"{}\" (kind: {})", option.name, describe_kind(&option.kind)))
        .collect::<Vec<_>>()
        .join("\n");
    let user_turn = format!(
        "Permission request from the worker:\n{}\n\nOffered options:\n{options_list}",
        context.summary
    );

    let request = LanguageModelRequest {
        messages: vec![
            LanguageModelRequestMessage {
                content: vec![PERMISSION_DECIDER_SYSTEM_PROMPT.into()],
                role: Role::System,
                cache: false,
                reasoning_details: None,
            },
            LanguageModelRequestMessage {
                content: vec![user_turn.into()],
                role: Role::User,
                cache: false,
                reasoning_details: None,
            },
        ],
        ..Default::default()
    };

    let completion_future = async {
        let mut stream = auto_prompt::stream_model_completion(model, request, cx)
            .await
            .context("permission decider: failed to start completion stream")?;
        let mut text_parts: Vec<String> = Vec::new();
        while let Some(event) = stream.next().await {
            match event {
                Ok(LanguageModelCompletionEvent::Text(text)) => text_parts.push(text),
                Ok(_) => {}
                Err(err) => anyhow::bail!("permission decider stream error: {err:#}"),
            }
        }
        let text = text_parts.concat();
        anyhow::Ok(text)
    };

    let timeout_future = cx
        .background_executor()
        .timer(Duration::from_secs(DECISION_CALL_TIMEOUT_SECS));
    pin_mut!(completion_future, timeout_future);
    match future::select(completion_future, timeout_future).await {
        future::Either::Left((Ok(text), _)) => parse_reasoned_decision(&text)
            .context("permission decider: response was not a valid decision JSON"),
        future::Either::Left((Err(err), _)) => Err(err),
        future::Either::Right(_) => {
            anyhow::bail!("permission decider: timed out after {DECISION_CALL_TIMEOUT_SECS} seconds")
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ArmedDecision {
    deadline: Instant,
}

/// Deadline registry for the visible countdown, keyed by permission request
/// id. Armed in `arm_if_enabled`, cleared on
/// `AcpThreadEvent::ToolAuthorizationReceived` (the user answered, the
/// auto-decision dispatched, or the request was cancelled). A dispatch only
/// fires while its own entry is still registered, so clearing the entry
/// cancels a pending automatic decision.
static AUTO_DECIDE_DEADLINES: std::sync::RwLock<Option<HashMap<PermissionRequestId, ArmedDecision>>> =
    std::sync::RwLock::new(None);

fn register(request_id: PermissionRequestId, armed: ArmedDecision) {
    let mut guard = AUTO_DECIDE_DEADLINES
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard
        .get_or_insert_with(Default::default)
        .insert(request_id, armed);
}

pub(crate) fn clear_deadline(request_id: &PermissionRequestId) {
    let mut guard = AUTO_DECIDE_DEADLINES
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(map) = guard.as_mut() {
        map.remove(request_id);
    }
}

fn armed_for(request_id: &PermissionRequestId) -> Option<ArmedDecision> {
    let guard = AUTO_DECIDE_DEADLINES
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.as_ref().and_then(|map| map.get(request_id)).cloned()
}

/// The visible countdown text for an armed permission request. `None` when no
/// auto-decision is armed for this request.
pub(crate) fn countdown_text(request_id: &PermissionRequestId, now: Instant) -> Option<String> {
    let armed = armed_for(request_id)?;
    let remaining = armed.deadline.saturating_duration_since(now);
    if remaining.is_zero() {
        return Some("deciding…".to_string());
    }
    let seconds = remaining.as_secs_f64().ceil().max(1.0) as u64;
    Some(format!("auto-decide in {seconds}s"))
}

/// The effective countdown: an explicit user setting
/// (`agent.auto_prompt.permission_countdown_secs`) wins; otherwise a value in
/// `auto_prompt.json` / env; otherwise the shared default. Resolved at arm
/// time, so a change applies to the next confirmation and an armed one keeps
/// its deadline.
pub(crate) fn effective_permission_countdown_secs(
    config: &auto_prompt::AutoPromptConfig,
    cx: &gpui::App,
) -> u64 {
    let (file, value) = cx.global::<settings::SettingsStore>().get_value_from_file(
        settings::SettingsFile::User,
        |content| {
            content
                .agent
                .as_ref()?
                .fork
                .0
                .auto_prompt
                .as_ref()?
                .permission_countdown_secs
        },
    );
    value
        .filter(|_| file != settings::SettingsFile::Default)
        .map(|secs| u64::from(secs.get()))
        .unwrap_or_else(|| config.permission_countdown_secs())
        .max(1)
}

/// Arm the auto-decision for a pending permission request on a thread whose
/// auto-prompt is enabled. No-op when the feature is disabled in config, the
/// request must stay manual (no options / no reject fallback / action
/// choice), or there is nothing pending.
///
/// `thread_view` is the view for THIS request's session (resolved by session
/// id, NOT the conversation's active view), mirroring the elicitation
/// auto-answer wiring.
pub fn arm_if_enabled(
    thread_view: gpui::Entity<crate::conversation_view::ThreadView>,
    thread: &gpui::Entity<AcpThread>,
    request_id: PermissionRequestId,
    cx: &mut gpui::Context<ConversationView>,
) {
    let config = auto_prompt::load_config_cached().unwrap_or_default();
    if !config.permission_auto_answer_enabled {
        log::debug!("[auto_prompt::permission_auto_answer] skipping — disabled in config");
        return;
    }

    let auto_prompt_enabled = thread_view.read(cx).fork.auto_prompt_enabled;
    if !auto_prompt_enabled {
        log::debug!(
            "[auto_prompt::permission_auto_answer] skipping — auto-prompt disabled for this thread"
        );
        return;
    }

    let session_id = thread.read(cx).session_id().clone();
    let from_codex = thread.read(cx).connection().agent_id().0.as_ref() == agent_servers::CODEX_ID;
    let Some(context) = thread
        .read(cx)
        .permission_request(request_id)
        .and_then(|request| decision_context(thread.read(cx), request))
    else {
        log::info!(
            "[auto_prompt::permission_auto_answer] left manual: request {request_id:?} (session {session_id}, codex {from_codex}) is not eligible for an automatic decision"
        );
        return;
    };

    let model = language_model::LanguageModelRegistry::read_global(cx).default_model();
    let countdown = Duration::from_secs(effective_permission_countdown_secs(&config, cx));
    // Request contents stay out of the log: ids, shape and timing only.
    log::info!(
        "[auto_prompt::permission_auto_answer] armed request {request_id:?} (session {session_id}, codex {from_codex}, {} option(s), generic {}, countdown {}s, reasoning {})",
        context.options.len(),
        context.is_generic,
        countdown.as_secs(),
        if model.is_some() { "on" } else { "off" }
    );
    // Register the deadline BEFORE spawning so the countdown label renders
    // on the card's very next frame, not one countdown late.
    let armed = ArmedDecision {
        deadline: Instant::now() + countdown,
    };
    register(request_id, armed.clone());
    let thread = thread.clone();
    let thread_view = thread_view.downgrade();

    cx.spawn(async move |_view, cx| {
        let background = cx.background_executor().clone();
        let decider = {
            let cx: &gpui::AsyncApp = cx;
            let context = context.clone();
            let model = model.clone();
            async move {
                let model = model?;
                call_decider(&model, &context, cx).await.ok()
            }
        };
        let countdown_future = background.timer(countdown);

        let choice = {
            pin_mut!(decider, countdown_future);
            match future::select(decider, countdown_future).await {
                // Reasoning won within the countdown: take its pick when it
                // names an offered, non-forever option.
                future::Either::Left((Some(decision), _)) => {
                    let choice = context.resolve_choice(decision.option.as_deref());
                    if choice.is_some() {
                        log::info!(
                            "[auto_prompt::permission_auto_answer] reasoned decision for request {request_id:?} ({})",
                            decision.reason.as_deref().unwrap_or("no reason given")
                        );
                    } else {
                        log::warn!(
                            "[auto_prompt::permission_auto_answer] decider picked an unknown or forever-granting option for request {request_id:?} — falling back to reject-once"
                        );
                    }
                    choice
                }
                // Reasoning failed/absent: hold the line until the countdown,
                // then fall back to the conservative reject.
                future::Either::Left((None, countdown_future)) => {
                    countdown_future.await;
                    context.fallback_option()
                }
                // Countdown expired while reasoning was still running: don't
                // wait longer; the job is stuck meanwhile.
                future::Either::Right(_) => context.fallback_option(),
            }
        };
        let Some(choice) = choice else {
            clear_deadline(&request_id);
            log::info!(
                "[auto_prompt::permission_auto_answer] no dispatchable option for request {request_id:?} — left manual"
            );
            return;
        };

        // Eligibility is rechecked at dispatch: an answer, cancel or
        // replacement removed our request, or the user disabled Auto-Prompt.
        let still_armed = armed_for(&request_id).as_ref() == Some(&armed);
        let still_pending = thread
            .read_with(cx, |thread, _| thread.permission_request(request_id).is_some());
        let still_eligible = still_pending
            && thread_view
                .read_with(cx, |thread_view, _cx| thread_view.fork.auto_prompt_enabled)
                .unwrap_or(false);
        clear_deadline(&request_id);
        if !still_armed || !still_eligible {
            log::info!(
                "[auto_prompt::permission_auto_answer] not dispatching request {request_id:?}: armed {still_armed}, eligible {still_eligible}"
            );
            return;
        }

        let option_id = choice.option_id.clone();
        let option_kind = choice.kind.clone();
        let is_generic = context.is_generic;
        thread.update(cx, |thread, cx| {
            if is_generic {
                thread.select_permission_option(request_id, option_id, cx);
            } else {
                thread.authorize_permission_request(
                    request_id,
                    SelectedPermissionOutcome::new(option_id, option_kind),
                    cx,
                );
            }
        });
        log::info!(
            "[auto_prompt::permission_auto_answer] decision dispatched for request {request_id:?} (kind {})",
            describe_kind(&choice.kind)
        );
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn option(name: &str, kind: acp::PermissionOptionKind) -> DecisionOption {
        DecisionOption {
            option_id: acp::PermissionOptionId::new(name.to_string()),
            name: name.to_string(),
            kind,
        }
    }

    fn context(options: Vec<DecisionOption>) -> DecisionContext {
        DecisionContext {
            summary: "run rm -rf /".to_string(),
            options,
            is_generic: false,
        }
    }

    #[test]
    fn fallback_prefers_reject_once_and_nothing_else() {
        let decision = context(vec![
            option("Allow", acp::PermissionOptionKind::AllowOnce),
            option("Reject once", acp::PermissionOptionKind::RejectOnce),
        ]);
        assert_eq!(
            decision.fallback_option().map(|option| option.name.as_str()),
            Some("Reject once")
        );
    }

    #[test]
    fn fallback_never_picks_forever_kinds() {
        // Only a reject-forever option: the request must stay manual.
        let decision = context(vec![
            option("Allow", acp::PermissionOptionKind::AllowOnce),
            option("Reject always", acp::PermissionOptionKind::RejectAlways),
        ]);
        assert!(decision.fallback_option().is_none());
    }

    #[test]
    fn resolve_choice_matches_verbatim_and_skips_forever_options() {
        let decision = context(vec![
            option("Allow", acp::PermissionOptionKind::AllowOnce),
            option("Allow always", acp::PermissionOptionKind::AllowAlways),
            option("Reject once", acp::PermissionOptionKind::RejectOnce),
        ]);
        assert_eq!(
            decision
                .resolve_choice(Some("Allow"))
                .map(|option| option.name.as_str()),
            Some("Allow")
        );
        // Whitespace-tolerant but still verbatim.
        assert_eq!(
            decision
                .resolve_choice(Some("  Reject once "))
                .map(|option| option.name.as_str()),
            Some("Reject once")
        );
        // Forever options are refused even when named exactly.
        assert!(decision.resolve_choice(Some("Allow always")).is_none());
        assert!(decision.resolve_choice(Some("Missing")).is_none());
        assert!(decision.resolve_choice(None).is_none());
    }

    #[test]
    fn parse_reasoned_decision_valid() {
        let decision =
            parse_reasoned_decision(r#"{"option": "Allow", "reason": "safe read"}"#).unwrap();
        assert_eq!(decision.option.as_deref(), Some("Allow"));
        assert_eq!(decision.reason.as_deref(), Some("safe read"));
    }

    #[test]
    fn parse_reasoned_decision_null_option_is_some_with_none_choice() {
        // `{"option": null}` means "no defensible choice" — parsing succeeds,
        // the fallback (reject-once) applies.
        let decision = parse_reasoned_decision(r#"{"option": null}"#).unwrap();
        assert_eq!(decision.option, None);
    }

    #[test]
    fn parse_reasoned_decision_fenced() {
        let decision =
            parse_reasoned_decision("```json\n{\"option\": \"Reject\", \"reason\": \"r\"}\n```")
                .unwrap();
        assert_eq!(decision.option.as_deref(), Some("Reject"));
    }

    #[test]
    fn parse_reasoned_decision_garbage_is_none() {
        assert!(parse_reasoned_decision("I think Allow is right").is_none());
        assert!(parse_reasoned_decision(r#"{"option": "   "}"#).is_none());
    }

    #[test]
    fn truncate_respects_char_boundaries() {
        let emoji = "🦀".repeat(100);
        let truncated = truncate_on_char_boundary(&emoji, 5);
        assert!(emoji.starts_with(truncated));
        assert!(truncated.len() <= 5 + 3);
        assert_eq!(truncate_on_char_boundary("short", 100), "short");
    }
}
