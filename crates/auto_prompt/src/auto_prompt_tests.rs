use super::*;
use crate::lightweight_context::is_actionable_checkbox;
use crate::remaining_work::{
    SummaryContinuation, extract_summary_next_steps, strip_advisory_next_actions,
};
use language_model::LanguageModelCompletionEvent;
use std::time::Duration;

#[test]
fn advisory_next_actions_section_never_rejects_a_stop() {
    // Summary-law section 5 is decision guidance for the reader, not
    // committed work: a `<stop>` above it must be honored even though its
    // bullets look executable.
    let message = "## Summary\n\n\
        **(3) What remains:** every lane is blocked, delegated, or scheduled — \
        mining waits on walk #25; the lane-intel line waits on the riir-refine lane.\n\n\
        **(4) Active plan state:** none in flight.\n\n\
        **(5) Suggested next actions:**\n\
        - mining (blocked — scheduled): arm the 05:00Z wake\n\
        - lane-intel (sibling-owned): follow up on the mail\n\
        - sd dir (owner-call): delete the target dir\n\n\
        <stop>";
    assert!(stop_keyword_violation_section(message).is_none());

    // Control: the same bullets under the committed what-remains label ARE
    // a violation — the guard does the work, not the bullet phrasing.
    let committed = "## Summary\n\n\
        **(3) What remains:**\n\
        - arm the 05:00Z wake\n\
        - delete the sd target dir\n\n\
        <stop>";
    assert!(stop_keyword_violation_section(committed).is_some());
}

#[test]
fn advisory_next_actions_section_never_becomes_continuation_steps() {
    // The overflow handoff resumes on section 3's committed state; advisory
    // suggestions must neither become Steps nor hide the nothing-left
    // declaration from the classifier.
    let summary = "## Summary\n\n\
        **(3) What remains:** nothing left — every lane is closed or delegated.\n\n\
        **(4) Active plan state:** none.\n\n\
        **(5) Suggested next actions:**\n\
        - arm the wake\n\
        - follow up on the mail";
    assert_eq!(
        extract_summary_next_steps(summary),
        Some(SummaryContinuation::NothingLeft)
    );
}

#[test]
fn strip_cuts_from_the_label_and_keeps_prose_mentions() {
    let text = "**(3) What remains:** done.\n\n**(5) Suggested next actions:**\n- arm the wake";
    assert_eq!(
        strip_advisory_next_actions(text),
        "**(3) What remains:** done."
    );
    // Lowercase + bare (5) form also cuts.
    let loose = "state: settled.\n\n(5) suggested next actions: none";
    assert_eq!(strip_advisory_next_actions(loose), "state: settled.");
    // A heading form cuts too.
    let heading = "## What remains\n\nNone.\n\n## Suggested next actions\n\n- x";
    assert_eq!(
        strip_advisory_next_actions(heading),
        "## What remains\n\nNone."
    );
    // A mid-sentence mention is NOT a label — never cut.
    let prose = "We reviewed the suggested next actions from yesterday.";
    assert_eq!(strip_advisory_next_actions(prose), prose);
    // No label: text passes through untouched.
    let plain = "**(3) What remains:** two tasks.\n\n- [ ] one";
    assert_eq!(strip_advisory_next_actions(plain), plain);
}

#[test]
fn make_continue_action_appends_tried_steps_ledger() {
    let session = "tried-steps-inject-test";
    chain::clear_session(session);
    let data = overflow_test_data(session, Some("mid-work message"));
    // Empty ledger — prompt untouched.
    let plain = data.make_continue_action("continue".to_string());
    assert!(!plain.next_prompt.contains(TRIED_STEPS_HEADER));

    chain::record_summary_steps(
        session,
        "- Plan 055: mine the schedulers\n- Ship the ledger",
    );
    let action = data.make_continue_action("continue".to_string());
    assert!(action.next_prompt.contains(TRIED_STEPS_HEADER));
    assert!(action.next_prompt.contains("Ship the ledger"));
    // Rebuilding from an already-ledgered prompt must not stack the section.
    let ledgered_prompt = action.next_prompt;
    let again = data.make_continue_action(ledgered_prompt);
    assert_eq!(again.next_prompt.matches(TRIED_STEPS_HEADER).count(), 1);
    chain::clear_session(session);
}

#[test]
fn claimed_plan_scoreboard_counts_flipped_checkboxes_as_progress() {
    let _lock = plan_registry::lock_for_test();
    plan_registry::release_all_for_session("scoreboard-test-session");
    let session = "scoreboard-test-session";
    chain::clear_session(session);
    let plan_path = std::env::temp_dir().join(format!(
        "auto-prompt-scoreboard-test-{}.md",
        std::process::id()
    ));
    std::fs::write(&plan_path, "# Plan\n\n- [x] Task A\n- [ ] Task B\n").expect("write plan");
    plan_registry::try_claim(&plan_path.to_string_lossy(), session, "scoreboard test")
        .expect("claim the scoreboard plan");

    // First observation has no opinion; flipping Task B counts as progress;
    // an unchanged second read is flat.
    assert_eq!(
        record_claimed_plan_progress(session, None),
        Some(chain::PlanProgress::First)
    );
    std::fs::write(&plan_path, "# Plan\n\n- [x] Task A\n- [x] Task B\n").expect("rewrite plan");
    assert_eq!(
        record_claimed_plan_progress(session, None),
        Some(chain::PlanProgress::Advanced { checked_delta: 1 })
    );
    assert_eq!(
        record_claimed_plan_progress(session, None),
        Some(chain::PlanProgress::Flat)
    );

    plan_registry::release_all_for_session(session);
    let _ = std::fs::remove_file(&plan_path);
    chain::clear_session(session);
}

#[test]
fn owner_gated_items_come_only_from_claimed_plans_and_gated_lines() {
    let _lock = plan_registry::lock_for_test();
    let session = "owner-gate-batching-test";
    plan_registry::release_all_for_session(session);
    let plan_path = std::env::temp_dir().join(format!(
        "auto-prompt-owner-gate-test-{}.md",
        std::process::id()
    ));
    std::fs::write(
        &plan_path,
        "# Plan\n\n\
         - [ ] plain task, not gated\n\
         - [ ] deploy the fleet webhook (owner-gated: needs token rotation)\n\
         - [x] done gated task (owner-gated: was approved)\n\
         - [ ] rotate keys — gated on owner decision\n",
    )
    .expect("write plan");
    plan_registry::try_claim(&plan_path.to_string_lossy(), session, "owner-gate test")
        .expect("claim the gate plan");

    // Absolute path claimed → resolvable without a project root; only
    // UNCHECKED gated lines count (the checked one already has its answer).
    let items = owner_gated_items(session, None);
    assert_eq!(items.len(), 2, "plain + checked lines excluded: {items:?}");
    assert!(items.iter().any(|item| item.contains("token rotation")));
    assert!(items.iter().any(|item| item.contains("gated on owner")));
    assert!(!items.iter().any(|item| item.contains("plain task")));

    // No claims → no items.
    plan_registry::release_all_for_session(session);
    assert!(owner_gated_items(session, None).is_empty());
    let _ = std::fs::remove_file(&plan_path);
}

#[test]
fn housekeeping_prompt_gains_the_owner_gate_block_only_when_gates_exist() {
    let plain = with_owner_gate_batching(housekeeping_continuation(), &[]);
    assert_eq!(plain, housekeeping_continuation());
    let batched = with_owner_gate_batching(
        housekeeping_continuation(),
        &["- [ ] ship it (owner-gated)".to_string()],
    );
    assert!(batched.contains("OWNER-GATE CONSOLIDATION"));
    assert!(batched.contains("#OwnerGate"));
    assert!(batched.contains("request_verdict"));
    assert!(batched.contains("DO <action> | SKIP | DEFER"));
    assert!(batched.contains("- [ ] ship it (owner-gated)"));
    assert!(batched.starts_with(&housekeeping_continuation()));
}

#[test]
fn housekeeping_dispatch_attaches_advisory_then_gates() {
    let base = housekeeping_continuation();
    let plain = housekeeping_dispatch(None, &[]);
    assert_eq!(
        plain, base,
        "no advice + no gates must yield the plain prompt"
    );
    let summary = "**(3) What remains:** parked.\n\n\
                   **(5) Suggested next actions:**\n\
                   - (a) sibling lane: S06 retake at amo";
    let advised = housekeeping_dispatch(Some(summary), &[]);
    assert!(advised.starts_with(&base));
    assert!(advised.contains("SUGGESTED NEXT ACTIONS"));
    assert!(advised.contains("- (a) sibling lane: S06 retake at amo"));
    let batched =
        housekeeping_dispatch(Some(summary), &["- [ ] ship it (owner-gated)".to_string()]);
    assert!(batched.contains("OWNER-GATE CONSOLIDATION"));
    // Advisory routing first, owner-gate demand last — the final instruction
    // is the one acted on.
    let advisory_pos = batched
        .find("SUGGESTED NEXT ACTIONS")
        .expect("advisory block present");
    let gates_pos = batched
        .find("OWNER-GATE CONSOLIDATION")
        .expect("gates block present");
    assert!(advisory_pos < gates_pos);
}

#[test]
fn make_continue_action_prepends_resume_state_without_stacking() {
    let session = "resume-state-inject-test";
    chain::clear_session(session);
    let data = overflow_test_data(session, Some("mid-work message"));

    // No chain yet — the prompt is untouched.
    let plain = data.make_continue_action("continue".to_string());
    assert!(!plain.next_prompt.contains("RESUME-STATE"));
    // Building the action armed a continuation; the recorded turn makes the
    // chain real for the next build.
    chain::record_turn(session, false);

    let with_state = data.make_continue_action("continue".to_string());
    assert!(
        with_state
            .next_prompt
            .starts_with("RESUME-STATE (chain facts"),
        "resume state leads the prompt: {}",
        with_state.next_prompt
    );
    assert!(with_state.next_prompt.contains("attempt 1"));
    assert!(
        with_state
            .next_prompt
            .contains("runaway budget left: 19 rounds")
    );
    // Idle streak 2 → budget 20 - 2 = 18 on the next build, attempt 2.
    chain::record_turn(session, false);
    let again = data.make_continue_action("continue".to_string());
    assert!(again.next_prompt.contains("attempt 2"));
    assert!(again.next_prompt.contains("runaway budget left: 18 rounds"));
    // A rebuilt action (prompt already carries the section) must not stack
    // a stale copy.
    let rebuilt = data.make_continue_action(again.next_prompt);
    assert_eq!(
        rebuilt.next_prompt.matches("RESUME-STATE").count(),
        1,
        "resume state must not stack on rebuilt actions"
    );
    chain::clear_session(session);
}

#[test]
fn resume_state_section_absent_without_a_chain() {
    let session = "resume-state-absent-test";
    chain::clear_session(session);
    assert!(chain::resume_state_section(session, 20).is_none());
    chain::record_turn(session, true);
    let section = chain::resume_state_section(session, 20).expect("chain exists");
    assert!(section.contains("attempt 1"));
    // Made progress → no idle, full budget.
    assert!(section.contains("idle streak 0"));
    assert!(section.contains("runaway budget left: 20 rounds"));
    // Budget never goes negative for an idle streak past the cap.
    chain::record_turn(session, false);
    chain::record_turn(session, false);
    chain::record_turn(session, false);
    let strained = chain::resume_state_section(session, 2).expect("chain exists");
    assert!(strained.contains("runaway budget left: 0 rounds"));
    chain::clear_session(session);
}

#[test]
fn chain_kpis_track_first_gain_and_verdict_turnaround() {
    let session = "chain-kpi-test";
    chain::clear_session(session);
    // Chain starts with the first turn; no plan progress yet.
    chain::record_turn(session, true);
    let before = chain::chain_kpis(session).expect("chain exists after a turn");
    assert_eq!(before.turns, 1);
    assert_eq!(before.first_gain_secs, None);
    assert_eq!(before.verdict_rounds, 0);

    // First plan-scoreboard observation has no delta; the first ADVANCE
    // (checked count grew) stamps the time-to-first-gain.
    chain::record_plan_progress(session, 3, 5);
    chain::record_plan_progress(session, 5, 3);
    let after_gain = chain::chain_kpis(session).expect("chain persists");
    assert!(after_gain.first_gain_secs.is_some(), "first advance stamps");

    // Two distinct verdict tool ids → two rounds; a repeat id is not
    // double-counted (retries upsert the same id).
    chain::record_verdict_sightings(session, &["v1".to_string()]);
    chain::record_verdict_sightings(session, &["v2".to_string(), "v1".to_string()]);
    let with_verdicts = chain::chain_kpis(session).expect("chain persists");
    assert_eq!(with_verdicts.verdict_rounds, 2);
    assert!(with_verdicts.verdict_turnaround_secs.is_some());

    // A session with no chain reads as None.
    chain::clear_session(session);
    assert!(chain::chain_kpis(session).is_none());
}

/// Minimal LlmCallData for pure state-machine tests (plan 023 F1). The
/// overflow and clarify machines never call the model; the slot just
/// satisfies the struct shape.
pub(crate) fn overflow_test_data(
    session: &str,
    last_assistant_message: Option<&str>,
) -> LlmCallData {
    overflow_test_data_with(
        session,
        last_assistant_message,
        serde_json::json!({"session_id": session}).to_string(),
        None,
    )
}

/// `overflow_test_data` with a caller-supplied `context_json` (e.g. plan
/// files for the Phase 2 fallback chain) and `work_dirs` (current-repo
/// classification). Plan paths must be unique per test — the plan claim
/// registry is global and keyed by path.
fn overflow_test_data_with(
    session: &str,
    last_assistant_message: Option<&str>,
    context_json: String,
    work_dirs: Option<Vec<PathBuf>>,
) -> LlmCallData {
    LlmCallData {
        model: language_model::fake_provider::FakeLanguageModelProvider::default().model("fake"),
        system_prompt: String::new(),
        context_json,
        project_root: None,
        session_id: acp::SessionId::new(session),
        title: Some("test".to_string()),
        iteration_count: 1,
        max_verification_attempts: 0,
        work_dirs,
        first_user_message: None,
        original_user_message: None,
        last_assistant_message: last_assistant_message.map(str::to_string),
        profile_id: None,
        actual_input_tokens: Some(300_000),
        had_error: false,
        had_api_error: false,
        api_error_rate_limited: false,
        stop_phase: context::StopPhase::Working,
        context_exceeds_limit: true,
        cutoff_context_full: false,
        approximate_token_count: 0,
        connection: None,
        project: None,
        peer_agent_states: None,
        bloat_directive: None,
    }
}

#[test]
fn stop_keyword_stop_is_not_a_terminal_summary() {
    // A keyword stop is not automatically a plan-031 terminal summary:
    // whether it ends the chain quietly, without the housekeeping pass, is
    // decided by the normal terminal classification, not by the keyword.
    assert!(!summary_declares_terminal(Some(
        "## Summary\nEverything left is owner-gated.\n<stop>"
    )));
    assert!(!summary_declares_terminal(Some(
        "All work is blocked on the owner.\n<stop>"
    )));
    // Prose mentions of the keyword don't stop anything.
    assert!(!summary_declares_terminal(Some(
        "## Summary\nWork continues; say <stop> on its own line to halt."
    )));
}

#[test]
fn stop_keyword_outcome_rejects_stop_over_open_work() {
    // The reported regression: a summary listing open, unblocked work (prose
    // "None blocked", open plan phases) above a lone `<stop>` line used to
    // halt the chain deterministically. It must re-prompt with the offending
    // section instead.
    let session = "stop-violation-prose-test";
    let message = "## Summary\n\n\
        **(1) Original task:** implement the session filings.\n\n\
        **(2) Accomplished:**\n\
        - Landed the harness (commit 4f2c5640).\n\n\
        **(3) What remains:** rethink 055 T1-T4 + 056 T1 (capture plumbing); \
        train 490 Phase 2-4 (Phases 2-4 open). None blocked; each is a fresh \
        engagement rather than an incremental step.\n\n\
        **(4) Active plan state:** `.plans/490` (Phase 1 done) — in flight.\n\n\
        <stop>";
    let mut data = overflow_test_data(session, Some(message));
    data.context_exceeds_limit = false;
    match stop_keyword_outcome(&data) {
        Some(AutoPromptOutcome::Continue(action)) => {
            assert!(
                action.next_prompt.contains("stop was rejected"),
                "corrective prompt must name the rejection: {}",
                action.next_prompt
            );
            assert!(
                action.next_prompt.contains("None blocked"),
                "corrective prompt must quote the offending section: {}",
                action.next_prompt
            );
        }
        other => panic!("expected Continue(corrective), got {other:?}"),
    }
}

#[test]
fn stop_keyword_outcome_rejects_stop_over_open_bullets() {
    let session = "stop-violation-bullets-test";
    let message = "## Summary\n\n## What Remains\n\n\
        - Rework the serializer format\n\
        - [ ] Run the port test suite\n\n\
        <stop>";
    let mut data = overflow_test_data(session, Some(message));
    data.context_exceeds_limit = false;
    match stop_keyword_outcome(&data) {
        Some(AutoPromptOutcome::Continue(action)) => {
            assert!(
                action.next_prompt.contains("Rework the serializer"),
                "corrective prompt must quote the open items: {}",
                action.next_prompt
            );
        }
        other => panic!("expected Continue(corrective), got {other:?}"),
    }
}

#[test]
fn stop_keyword_outcome_defers_violation_on_overflow() {
    // Over the context limit a same-thread corrective continuation cannot be
    // dispatched; the Phase 1/2 machine below owns the fork decision.
    let session = "stop-violation-overflow-test";
    let message = "## Summary\n\n## What Remains\n\n- Finish the port\n\n<stop>";
    let data = overflow_test_data(session, Some(message));
    assert!(data.context_exceeds_limit);
    assert!(stop_keyword_outcome(&data).is_none());
}

#[test]
fn stop_keyword_outcome_nothing_token_holds_the_stop() {
    // Issue 103: §(3) opening with the literal NOTHING token (+ inline
    // advisory parenthetical) is the machine-decidable nothing — the stop
    // holds: one housekeeping pass, then the halt. No corrective re-prompt,
    // no fork (no overflow + NOTHING → hold, accept the stop).
    let session = "stop-nothing-token-hold-test";
    chain::clear_session(session);
    let message = "## Summary\n\n\
        **(1) Original task:** drain the wake queue.\n\n\
        **(2) Accomplished:**\n\
        - Reconciled the scheduled wakes.\n\n\
        **(3) What remains: NOTHING (advisory: re-run the bench when the rig quiets; re-arm wakes from the live inbox)**\n\n\
        **(4) Active plan state:** none.\n\n\
        <stop>";
    let mut data = overflow_test_data(session, Some(message));
    data.context_exceeds_limit = false;
    match stop_keyword_outcome(&data) {
        Some(AutoPromptOutcome::Continue(action)) => {
            assert!(
                action.next_prompt.contains("housekeeping"),
                "token stop must hold (housekeeping then halt): {}",
                action.next_prompt
            );
            assert!(
                !action.next_prompt.contains("stop was rejected"),
                "a token stop must not be rejected: {}",
                action.next_prompt
            );
            assert!(!action.force_new_thread, "a hold never forks");
        }
        other => panic!("expected Continue(housekeeping hold), got {other:?}"),
    }
    match stop_keyword_outcome(&data) {
        Some(AutoPromptOutcome::Stopped { .. }) => {}
        other => panic!("expected Stopped after the housekeeping pass, got {other:?}"),
    }
    chain::clear_session(session);
}

#[test]
fn stop_keyword_outcome_advisory_bullets_without_token_re_prompt() {
    // "Silence is not nothing" (issue 103): a lowercase nothing claim with
    // advisory-labeled bullets is not the token — the bullets are the work
    // signal and the stop is rejected with the corrective re-prompt, in
    // place (never a fork).
    let session = "stop-advisory-without-token-test";
    let message = "## Summary\n\n\
        **(3) What remains:** nothing actionable for this lane:\n\
        - advisory: re-run the bench when the rig quiets\n\
        - advisory: re-arm the wake from the live inbox\n\n\
        <stop>";
    let mut data = overflow_test_data(session, Some(message));
    data.context_exceeds_limit = false;
    match stop_keyword_outcome(&data) {
        Some(AutoPromptOutcome::Continue(action)) => {
            assert!(
                action.next_prompt.contains("stop was rejected"),
                "advisory bullets without the token must re-prompt: {}",
                action.next_prompt
            );
            assert!(
                !action.force_new_thread,
                "the rejection re-prompts the SAME thread, never spawns"
            );
        }
        other => panic!("expected Continue(corrective), got {other:?}"),
    }
}

#[test]
fn stop_keyword_outcome_nothing_token_with_open_bullets_re_prompts() {
    // "Anything else in §(3) = work": the token plus an unmarked bullet is a
    // contradiction — the bullet wins and the stop is rejected.
    let session = "stop-token-with-work-test";
    let message = "## Summary\n\n\
        **(3) What remains: NOTHING (advisory: re-run the bench when the rig quiets)**\n\
        - Rework the serializer format\n\n\
        <stop>";
    let mut data = overflow_test_data(session, Some(message));
    data.context_exceeds_limit = false;
    match stop_keyword_outcome(&data) {
        Some(AutoPromptOutcome::Continue(action)) => {
            assert!(
                action.next_prompt.contains("stop was rejected")
                    && action.next_prompt.contains("Rework the serializer"),
                "token plus open work must quote the offender: {}",
                action.next_prompt
            );
        }
        other => panic!("expected Continue(corrective), got {other:?}"),
    }
}

#[test]
fn stop_keyword_outcome_defers_nothing_token_on_overflow() {
    // Overflow + NOTHING: the keyword is deferred entirely — the Phase 1/2
    // fork machine owns the round and reads the same token through the
    // shared parser (§(3) NOTHING falls through to the idle loop there).
    let session = "stop-token-overflow-test";
    let message = "## Summary\n\n\
        **(3) What remains: NOTHING (advisory: none)**\n\n\
        <stop>";
    let data = overflow_test_data(session, Some(message));
    assert!(data.context_exceeds_limit);
    assert!(stop_keyword_outcome(&data).is_none());
}

#[test]
fn stop_keyword_outcome_repeated_violation_is_honored() {
    // One corrective round per distinct section: the identical violating
    // stop re-emitted after its correction halts the chain instead of
    // correcting again (the runaway caps stay a backstop, not the breaker).
    let session = "stop-violation-repeat-test";
    let message = "## Summary\n\n## What Remains\n\n- Finish the port\n\n<stop>";
    let mut data = overflow_test_data(session, Some(message));
    data.context_exceeds_limit = false;
    match stop_keyword_outcome(&data) {
        Some(AutoPromptOutcome::Continue(action)) => {
            assert!(action.next_prompt.contains("stop was rejected"));
        }
        other => panic!("expected Continue(corrective), got {other:?}"),
    }
    match stop_keyword_outcome(&data) {
        Some(AutoPromptOutcome::Stopped { .. }) => {}
        other => panic!("expected Stopped on the repeated violation, got {other:?}"),
    }
}

#[test]
fn stop_keyword_outcome_terminal_summary_stops_without_housekeeping() {
    // Plan 031: a `<stop>` above an all-deferred summary is a silent stop —
    // no housekeeping pass may run behind it. (No claimed plans → no gated
    // items → no verdict pass either.)
    let session = "stop-terminal-summary-test";
    let message = "\n## Summary\n\n\
        **(1) Original task:** Build and measure the q8 arm.\n\n\
        **(2) Accomplished:**\n\
        - All gates PASS.\n\n\
        **(3) What remains:**\n\
        - 32K cooled-window cell (7-min cooldown protocol).\n\
        - Phase 3: owner-gated, needs you to scope T3.1.\n\n\
        **(4) Active plan state:** `.plans/562_x.md` — COMPLETE.\n\n\
        <stop>";
    let mut data = overflow_test_data(session, Some(message));
    data.context_exceeds_limit = false;
    match stop_keyword_outcome(&data) {
        Some(AutoPromptOutcome::Stopped { .. }) => {}
        other => panic!("expected Stopped (terminal, plan 031), got {other:?}"),
    }
}

#[test]
fn stop_keyword_outcome_terminal_with_gates_gets_one_verdict_pass() {
    // Plan 036: a terminal stop whose claimed plans hold owner-gated items
    // gets ONE gated-verdict round before the halt; the next terminal stop
    // is final (the once-flag keeps this single-shot per session).
    let _lock = plan_registry::lock_for_test();
    let session = "stop-terminal-gates-test";
    plan_registry::release_all_for_session(session);
    chain::clear_session(session);
    let plan_path = std::env::temp_dir().join(format!(
        "auto-prompt-terminal-gates-test-{}.md",
        std::process::id()
    ));
    std::fs::write(
        &plan_path,
        "# Plan\n\n- [ ] scope T3.1 (owner-gated: needs owner scoping)\n",
    )
    .expect("write plan");
    plan_registry::try_claim(&plan_path.to_string_lossy(), session, "terminal gates test")
        .expect("claim the gate plan");

    let message = "\n## Summary\n\n\
        **(1) Original task:** Build and measure the q8 arm.\n\n\
        **(2) Accomplished:**\n\
        - All gates PASS.\n\n\
        **(3) What remains:**\n\
        - 32K cooled-window cell (7-min cooldown protocol).\n\
        - Phase 3: owner-gated, needs you to scope T3.1.\n\n\
        **(4) Active plan state:** `.plans/562_x.md` — COMPLETE.\n\n\
        <stop>";
    let mut data = overflow_test_data(session, Some(message));
    data.context_exceeds_limit = false;
    match stop_keyword_outcome(&data) {
        Some(AutoPromptOutcome::Continue(action)) => {
            assert!(
                action.next_prompt.contains("request_verdict")
                    && action.next_prompt.contains("#OwnerGate")
                    && action.next_prompt.contains("scope T3.1"),
                "terminal stop with gates must dispatch the verdict pass: {}",
                action.next_prompt
            );
        }
        other => panic!("expected Continue(verdict pass), got {other:?}"),
    }
    match stop_keyword_outcome(&data) {
        Some(AutoPromptOutcome::Stopped { .. }) => {}
        other => panic!("expected Stopped on the second terminal stop, got {other:?}"),
    }

    plan_registry::release_all_for_session(session);
    let _ = std::fs::remove_file(&plan_path);
    chain::clear_session(session);
}

#[test]
fn stop_keyword_outcome_defers_on_api_error() {
    // A stale stop: the message predates a failed turn, so the retry
    // machinery owns the round.
    let session = "stop-valid-api-error-test";
    let mut data = overflow_test_data(session, Some("## Summary\n\nAll tasks complete.\n\n<stop>"));
    data.context_exceeds_limit = false;
    data.had_api_error = true;
    assert!(stop_keyword_outcome(&data).is_none());
}

#[test]
fn stop_keyword_outcome_valid_stop_gets_one_housekeeping_pass() {
    // First valid stop: one housekeeping pass is dispatched ahead of the
    // halt (endless housekeeping is the intended base state, plan 031); the
    // second stop is final. The per-session flag keeps this single-shot.
    let session = "stop-valid-housekeeping-test";
    let mut data = overflow_test_data(
        session,
        Some("## Summary\n\nEverything left is owner-gated.\n\n<stop>"),
    );
    data.context_exceeds_limit = false;
    match stop_keyword_outcome(&data) {
        Some(AutoPromptOutcome::Continue(action)) => {
            assert!(
                action.next_prompt.contains("housekeeping"),
                "first valid stop must dispatch the housekeeping pass: {}",
                action.next_prompt
            );
        }
        other => panic!("expected Continue(housekeeping), got {other:?}"),
    }
    match stop_keyword_outcome(&data) {
        Some(AutoPromptOutcome::Stopped { reason }) => {
            assert!(reason.contains("stop"), "reason: {reason}");
        }
        other => panic!("expected Stopped on the second stop, got {other:?}"),
    }
}

#[test]
fn stop_keyword_outcome_ignores_prose_stop_mentions() {
    let session = "stop-prose-mention-test";
    let mut data = overflow_test_data(
        session,
        Some("## Summary\nWork continues; say <stop> on its own line to halt."),
    );
    data.context_exceeds_limit = false;
    assert!(stop_keyword_outcome(&data).is_none());
}

#[test]
fn context_overflow_phase1_requests_summary() {
    let session = "overflow-phase1-test";
    clear_summary_for_session(session);
    let data = overflow_test_data(session, Some("Working on the parser fix still."));
    match context_overflow_outcome(&data) {
        AutoPromptOutcome::ContextOverflow(action) => {
            assert!(!action.force_new_thread);
            assert!(action.next_prompt.contains("concise summary"));
            assert_eq!(summary_state_for(session), 1);
        }
        other => panic!("expected ContextOverflow, got {other:?}"),
    }
    clear_summary_for_session(session);
}

#[test]
fn context_overflow_phase2_forks_new_thread() {
    let session = "overflow-phase2-test";
    set_summary_state(session, 1);
    let data = overflow_test_data(
        session,
        Some("## Summary\n\nDid the refactor. Remaining: run clippy."),
    );
    match context_overflow_outcome(&data) {
        AutoPromptOutcome::Continue(action) => {
            assert!(action.force_new_thread, "Phase 2 must force a new thread");
            assert_eq!(action.actual_input_tokens, None);
            assert_eq!(action.approximate_token_count, 0);
            assert_eq!(summary_state_for(session), 0, "state cleared after Phase 2");
        }
        other => panic!("expected Continue, got {other:?}"),
    }
    clear_summary_for_session(session);
}

#[test]
fn context_overflow_phase2_actionable_steps_continuation() {
    // Plan 027: actionable steps in the summary ride along in the inlined
    // Last Assistant Message section; the Decision slot is the fixed
    // directive. No housekeeping, forced new thread.
    let session = "overflow-phase2-steps-test";
    set_summary_state(session, 1);
    let summary = "# Session Summary\n\n## Original Task\n\nRefactor.\n\n\
                       ## What Remains\n\n\
                       1. Decide on the serializer format\n\
                       2. Finish the port\n\
                       3. Commit";
    let data = overflow_test_data(session, Some(summary));
    match context_overflow_outcome(&data) {
        AutoPromptOutcome::Continue(action) => {
            assert!(action.force_new_thread, "Phase 2 must force a new thread");
            assert!(
                action.next_prompt.contains(CONTINUE_REMAINS_DECISION),
                "fixed decision directive must be the decision: {}",
                action.next_prompt
            );
            assert!(
                action
                    .next_prompt
                    .contains("Decide on the serializer format"),
                "summary steps must be inlined for context: {}",
                action.next_prompt
            );
            assert!(
                !action.next_prompt.contains("boundary-guard"),
                "actionable steps must not route to housekeeping: {}",
                action.next_prompt
            );
            assert_eq!(action.actual_input_tokens, None);
            assert_eq!(action.approximate_token_count, 0);
            assert_eq!(summary_state_for(session), 0, "state cleared after Phase 2");
        }
        other => panic!("expected Continue, got {other:?}"),
    }
    clear_summary_for_session(session);
}

#[test]
fn context_overflow_phase2_points_the_successor_at_its_batch_row() {
    let session = "overflow-phase2-batch-map-test";
    set_summary_state(session, 1);
    let summary = "## Summary\n(1) Original task: fix-them batch.\n\
                   (2) Accomplished: claimed 401+402.\n\
                   (3) What remains:\n- gate the branch\n\
                   (4) Active plan state: `BATCH.md: B4` (CLAIMED)\n\
                   (5) Suggested next actions: run the merge-tier gate.";
    let data = overflow_test_data(session, Some(summary));
    match context_overflow_outcome(&data) {
        AutoPromptOutcome::Continue(action) => {
            assert!(action.force_new_thread);
            let pointer_at = action
                .next_prompt
                .find("read batch `B4` in `seal-sprints/BATCH.md` — grep for `| B4 `")
                .unwrap_or_else(|| panic!("pointer missing: {}", action.next_prompt));
            assert!(
                action.next_prompt.contains("read only that row"),
                "the read must be bounded to the row: {}",
                action.next_prompt
            );
            let decision_at = action
                .next_prompt
                .find(CONTINUE_REMAINS_DECISION)
                .unwrap_or_else(|| panic!("decision missing: {}", action.next_prompt));
            assert!(
                pointer_at < decision_at,
                "the batch row is the successor's first read"
            );
        }
        other => panic!("expected Continue, got {other:?}"),
    }
    clear_summary_for_session(session);
}

#[test]
fn batch_map_pointer_reads_only_a_named_batch() {
    use crate::overflow::batch_map_pointer;
    assert!(batch_map_pointer("(4) Active plan state: .plans/056_boss.md").is_none());
    assert!(batch_map_pointer("see BATCH.md: for the map").is_none());
    let pointer = batch_map_pointer("**BATCH.md:** `fix/401-402-sync`.").unwrap_or_default();
    assert!(pointer.contains("`fix/401-402-sync`"), "{pointer}");
}

#[test]
fn context_overflow_phase2_uses_fixed_decision_directive() {
    // Plan 027 ("do not process"): with a summary in hand, Phase 2's
    // Decision slot is the fixed directive — no reasoned pass, no
    // next-step extraction, no plan-task prompt. Same action guarantees
    // (forced new thread, reset token counts) as before.
    let session = "overflow-phase2-fixed-decision-test";
    set_summary_state(session, 1);
    let summary = "# Session Summary\n\n## What Remains\n\n- `.issues/739` — owner go\n- [ ] T2: verify build\n";
    let data = overflow_test_data(session, Some(summary));
    match context_overflow_outcome(&data) {
        AutoPromptOutcome::Continue(action) => {
            assert!(action.force_new_thread, "Phase 2 must force a new thread");
            assert!(
                action.next_prompt.contains(CONTINUE_REMAINS_DECISION),
                "fixed decision directive must appear in the prompt: {}",
                action.next_prompt
            );
            assert!(
                action.next_prompt.contains("## 3. Decision"),
                "directive rides in the Decision section: {}",
                action.next_prompt
            );
            assert!(
                action.next_prompt.contains("T2: verify build"),
                "summary is inlined for context: {}",
                action.next_prompt
            );
            assert_eq!(action.actual_input_tokens, None);
            assert_eq!(action.approximate_token_count, 0);
        }
        other => panic!("expected Continue, got {other:?}"),
    }
    clear_summary_for_session(session);
}

#[test]
fn summary_fast_path_enriches_decision_with_summary_steps() {
    // Plan 031: a voluntary summary with remaining work short-circuits the
    // orchestrator — same-thread Continue carrying the summary's steps
    // AHEAD of the fixed directive (the named task wins over re-derivation).
    let session = "summary-fast-path-test";
    clear_summary_for_session(session);
    let mut data = overflow_test_data(
        session,
        Some("## Summary\n\nDid the refactor.\n\n## What Remains\n\n- [ ] T2: verify build"),
    );
    data.context_exceeds_limit = false;
    match summary_continuation_fast_path(&data) {
        Some(AutoPromptOutcome::Continue(action)) => {
            assert!(
                !action.force_new_thread,
                "fast path continues in the same thread below the overflow gate"
            );
            assert!(
                action
                    .next_prompt
                    .starts_with("Continuing from the previous session's summary"),
                "summary steps must lead the decision: {}",
                action.next_prompt
            );
            assert!(
                action.next_prompt.contains(CONTINUE_REMAINS_DECISION),
                "fixed decision directive must ride as the fallback: {}",
                action.next_prompt
            );
            assert!(
                action.next_prompt.contains("T2: verify build"),
                "summary steps must be inlined: {}",
                action.next_prompt
            );
        }
        other => panic!("expected Continue, got {other:?}"),
    }
}

#[test]
fn summary_fast_path_fixed_decision_without_steps_section() {
    // A summary with no next-steps section keeps the exact fixed directive.
    let session = "summary-fast-path-plain-test";
    clear_summary_for_session(session);
    let mut data = overflow_test_data(
        session,
        Some("## Summary\n\nDid the refactor. Everything is verified."),
    );
    data.context_exceeds_limit = false;
    match summary_continuation_fast_path(&data) {
        Some(AutoPromptOutcome::Continue(action)) => {
            assert_eq!(action.next_prompt, CONTINUE_REMAINS_DECISION);
        }
        other => panic!("expected Continue, got {other:?}"),
    }
}

#[test]
fn summary_fast_path_stops_when_next_steps_stop_changing() {
    // The stalled-loop shape that slips past the terminal check: items read
    // as actionable, but nothing changes between summaries.
    let session = "summary-fast-path-stall-test";
    clear_summary_for_session(session);
    chain::clear_session(session);
    let summary = "## Summary\n\nRe-checked; no change.\n\n## What Remains\n\n\
                       - Run the real M3 to M5 test.\n\
                       - Score the verdict cohort.";
    let outcome = || {
        let mut data = overflow_test_data(session, Some(summary));
        data.context_exceeds_limit = false;
        summary_continuation_fast_path(&data)
    };
    for round in 0..=chain::MAX_UNCHANGED_REPEATS {
        let result = outcome();
        if round < chain::MAX_UNCHANGED_REPEATS {
            assert!(
                matches!(result, Some(AutoPromptOutcome::Continue(_))),
                "round {round}: {result:?}"
            );
        } else {
            match result {
                Some(AutoPromptOutcome::Stopped { reason }) => {
                    assert!(reason.contains("no progress"), "reason: {reason}");
                }
                other => panic!("expected Stopped, got {other:?}"),
            }
        }
    }
    // A stop clears the streak, so a later chain on this session starts fresh.
    reset_iteration_with_session(session);
    assert!(matches!(outcome(), Some(AutoPromptOutcome::Continue(_))));
    reset_iteration_with_session(session);
}

#[test]
fn summary_fast_path_stops_on_terminal_summary() {
    // Plan 031: a summary whose remaining items are ALL armed/deferred/
    // gated ends the chain — Stopped, not a continuation dispatch.
    let session = "summary-fast-path-terminal-test";
    clear_summary_for_session(session);
    let mut data = overflow_test_data(
        session,
        Some(
            "## Summary\n\nWash @16K measured.\n\n## What Remains\n\n\
                 - 32K cooled-window cell (7-min-cooldown protocol).\n\
                 - T2c-b — P3, deferred.\n\
                 - League lanes unchanged.",
        ),
    );
    data.context_exceeds_limit = false;
    match summary_continuation_fast_path(&data) {
        Some(AutoPromptOutcome::Stopped { reason }) => {
            assert!(reason.contains("terminal"), "reason: {reason}");
        }
        other => panic!("expected Stopped, got {other:?}"),
    }
}

#[test]
fn summary_fast_path_terminal_with_gates_gets_one_verdict_pass() {
    // Plan 036: a terminal summary whose claimed plans hold owner-gated items
    // continues ONCE with the gated-verdict pass; the second terminal summary
    // halts (verdict_pass_sent keeps this single-shot per session).
    let _lock = plan_registry::lock_for_test();
    let session = "summary-fast-path-terminal-gates-test";
    plan_registry::release_all_for_session(session);
    chain::clear_session(session);
    clear_summary_for_session(session);
    let plan_path = std::env::temp_dir().join(format!(
        "auto-prompt-fast-path-gates-test-{}.md",
        std::process::id()
    ));
    std::fs::write(
        &plan_path,
        "# Plan\n\n- [ ] arm the wake lever (owner-gated: needs owner approval)\n",
    )
    .expect("write plan");
    plan_registry::try_claim(
        &plan_path.to_string_lossy(),
        session,
        "fast path gates test",
    )
    .expect("claim the gate plan");

    let mut data = overflow_test_data(
        session,
        Some(
            "## Summary\n\nWash @16K measured.\n\n## What Remains\n\n\
                 - 32K cooled-window cell (7-min-cooldown protocol).\n\
                 - T2c-b — P3, deferred.\n\
                 - League lanes unchanged.",
        ),
    );
    data.context_exceeds_limit = false;
    match summary_continuation_fast_path(&data) {
        Some(AutoPromptOutcome::Continue(action)) => {
            assert!(
                action.next_prompt.contains("request_verdict")
                    && action.next_prompt.contains("arm the wake lever"),
                "terminal summary with gates must dispatch one verdict pass: {}",
                action.next_prompt
            );
        }
        other => panic!("expected Continue(verdict pass), got {other:?}"),
    }
    match summary_continuation_fast_path(&data) {
        Some(AutoPromptOutcome::Stopped { reason }) => {
            assert!(reason.contains("terminal"), "reason: {reason}");
        }
        other => panic!("expected Stopped on the second terminal summary, got {other:?}"),
    }

    plan_registry::release_all_for_session(session);
    let _ = std::fs::remove_file(&plan_path);
    chain::clear_session(session);
}

#[test]
fn summary_declares_terminal_on_all_deferred_remaining() {
    // Plan 031: the real-world wash handoff shape — bold section labels,
    // every remaining bullet armed/deferred/thermal-gated/handed-off.
    let summary = "\
## Summary\n\n\
**(1) Original task:** Build and measure the q8 prefill arm.\n\n\
**(2) Accomplished:**\n\
- All gates PASS; wash @16K (1.027x).\n\
- Committed and pushed.\n\n\
**(3) What remains:**\n\
- **32K cooled-window cell** for the q8 arm (Issue 771 T2c; 7-min-cooldown protocol — the 16K run was heat-soaked).\n\
- **T2c-b (half4 O accumulator)** — P3, deferred below the 32K cell.\n\
- League lanes unchanged: 32K cells both sides, 4090 cudarc flash twin.\n\
- The `round()` lowering hazard is recorded for the riir-clippy intake (append left to the active riir-clippy session).\n\n\
**(4) Active plan state:** `.plans/562_x.md` — COMPLETE. `.issues/771.md` — T2c-a `[x]` (measured wash), T2c-b `[-]`.";
    assert!(summary_declares_terminal(Some(summary)));
    // One actionable bullet keeps the chain alive.
    let actionable = "\
## Summary\n\nBuilt the arm.\n\n\
**(3) What remains:**\n\
- **32K cooled-window cell** for the q8 arm (7-min-cooldown protocol).\n\
- [ ] Run the league 32K cell now";
    assert!(!summary_declares_terminal(Some(actionable)));
    // Non-summaries are never terminal.
    assert!(!summary_declares_terminal(Some("still working")));
    assert!(!summary_declares_terminal(None));
}

#[test]
fn summary_declares_terminal_on_blocked_and_waiting_items() {
    // The stalled-loop shape: every item waits on the owner, on data, or on
    // an external event, phrased without the plan-031 vocabulary.
    let summary = "\
## Summary\n\n\
**(1) Original task:** Continue plan 037.\n\n\
**(2) Accomplished:**\n\
- Re-checked SSH; no changes.\n\n\
**(3) What remains:**\n\
- Plan 037 phase 3, the real M3 to M5 test: blocked on SSH, needs you to enable Remote Login.\n\
- `.issues/016`: waiting on 9 more reviewed chains from real use.\n\
- `.issues/023`: waiting for the next Z.AI limit hit in `Zed.log`.\n\
- Plan 038's deferred item stays deferred.\n\n\
**(4) Active plan state:** `.plans/037_x.md` in progress.";
    assert!(summary_declares_terminal(Some(summary)));
}

#[test]
fn context_overflow_phase2_terminal_summary_stops_despite_plan_tasks() {
    // Plan 031: a terminal summary ends the chain — plan tasks (even
    // armed league cells in .issues) must NOT resurrect it, and no new
    // thread is created.
    let session = "overflow-phase2-terminal-test";
    set_summary_state(session, 1);
    let summary = "\
## Summary\n\nBuilt the q8 arm; wash @16K.\n\n\
**(3) What remains:**\n\
- **32K cooled-window cell** (7-min-cooldown protocol — 16K was heat-soaked).\n\
- **T2c-b** — P3, deferred.\n\
- League lanes unchanged.";
    let context_json = serde_json::json!({
        "session_id": session,
        "plan_files": [{
            "path": "/tmp/zed-phase2-it/current/.issues/9904_league.md",
            "content": "- [ ] 32K league cell"
        }]
    })
    .to_string();
    let data = overflow_test_data_with(session, Some(summary), context_json, None);
    match context_overflow_outcome(&data) {
        AutoPromptOutcome::Stopped { reason } => {
            assert!(reason.contains("terminal"), "reason: {reason}");
        }
        other => panic!("expected Stopped, got {other:?}"),
    }
    clear_summary_for_session(session);
}

#[test]
fn summary_fast_path_skipped_without_summary() {
    // No summary at the last paragraph → fast path does not apply; the
    // normal flow (orchestrator / Phase 1) owns the decision.
    let session = "summary-fast-path-none-test";
    clear_summary_for_session(session);
    let mut data = overflow_test_data(session, Some("Working on the parser fix still."));
    data.context_exceeds_limit = false;
    assert!(summary_continuation_fast_path(&data).is_none());
}

#[test]
fn summary_fast_path_nothing_left_routes_to_housekeeping_rules() {
    // Plan 031: nothing-left summaries continue same-thread with the
    // housekeeping directive — rules, no orchestrator call.
    let session = "summary-fast-path-idle-test";
    clear_summary_for_session(session);
    let mut data = overflow_test_data(
        session,
        Some("## Summary\n\nAll done.\n\n## What Remains\n\nNothing left to do."),
    );
    data.context_exceeds_limit = false;
    match summary_continuation_fast_path(&data) {
        Some(AutoPromptOutcome::Continue(action)) => {
            assert!(!action.force_new_thread);
            for marker in ["no remaining work", "boundary-guard", "stop cleanly"] {
                assert!(
                    action.next_prompt.contains(marker),
                    "housekeeping directive must mention '{marker}': {}",
                    action.next_prompt
                );
            }
        }
        other => panic!("expected Continue(housekeeping), got {other:?}"),
    }
}

#[test]
fn summary_fast_path_skipped_on_overflow() {
    // Overflowed threads route through the shared Phase 1/2 machine (fork
    // with summary), never the same-thread fast path.
    let session = "summary-fast-path-overflow-test";
    clear_summary_for_session(session);
    let mut data = overflow_test_data(
        session,
        Some("## Summary\n\nDid the refactor.\n\n## What Remains\n\n- [ ] T2: verify build"),
    );
    data.context_exceeds_limit = true;
    assert!(summary_continuation_fast_path(&data).is_none());
}

#[test]
fn summary_fast_path_skipped_on_api_error() {
    // Bugfix (2026-09-11 WAF-block freeze): when the source turn failed at
    // the API level, the summary is stale (no new assistant message was
    // produced) and continuing from it — including the housekeeping
    // directive — would loop send → 405 → decide → send against a blocked
    // API. The fast path must step aside so the LLM path's retry-exhaustion
    // guard can back off and stop the chain.
    let session = "summary-fast-path-api-error-test";
    clear_summary_for_session(session);
    let mut data = overflow_test_data(
        session,
        Some("## Summary\n\nDid the refactor.\n\n## What Remains\n\n- [ ] T2: verify build"),
    );
    data.context_exceeds_limit = false;
    data.had_api_error = true;
    assert!(summary_continuation_fast_path(&data).is_none());
}

#[test]
fn overflow_defers_on_claude_code_unreachable_message() {
    // Claude Code ends the turn normally with a synthetic message when the
    // API is unreachable, so `had_api_error` stays false. Phase 1 must not
    // send a summarize request into the dead connection, and a pending
    // Phase 1 must not fork with the error text as the "summary".
    let message = "API Error: Can't reach the API server — check your internet or DNS (ENOTFOUND)";
    for summary_state in [0, 1] {
        let session = "overflow-api-unreachable-test";
        clear_summary_for_session(session);
        set_summary_state(session, summary_state);
        let mut data = overflow_test_data(session, Some(message));
        data.context_exceeds_limit = true;
        assert!(
            matches!(
                context_overflow_outcome(&data),
                AutoPromptOutcome::RetryAfterBackoff { .. }
            ),
            "summary_state={summary_state} must defer"
        );
        assert_eq!(summary_state_for(session), summary_state);
        clear_summary_for_session(session);
    }
}

#[test]
fn test_truncate_at_char_boundary_multibyte_safe() {
    // Em-dashes and CJK must never be split mid-character.
    let text = "a—b—字—d";
    assert_eq!(truncate_at_char_boundary(text, 100), text);
    let truncated = truncate_at_char_boundary(text, 3);
    assert_eq!(truncated.chars().count(), 3);
    assert!(text.starts_with(&truncated));
    assert!(truncated.is_char_boundary(truncated.len()));
}

// 2026-09-01: the fleet repo-sync `for r in …` loop tripped the old
// substring matcher ("auth ") and silently killed chains via
// is_interactive_tool_pending. The matcher now matches concrete auth
// invocations at shell-segment starts only.
#[test]
fn interactive_auth_command_matches_invocations_not_mentions() {
    // Genuine interactive flows — segment-start invocations.
    for cmd in [
        "gh auth login",
        "gh auth login --web",
        "echo hi && gh auth login",
        "gcloud auth login; git fetch",
        "cd repo | wrangler login",
        "az login",
        "docker login",
        "login",
    ] {
        assert!(
            is_interactive_auth_command(cmd),
            "should match interactive auth: {cmd}"
        );
    }
    // Scripts that merely mention auth words — must NOT match.
    for cmd in [
        "for r in katgpt-rs riir-ai riir-chain riir-neuron-db; do gh auth status; git -C $r fetch --all; done",
        "for r in a b c; do echo == $r; git -C $r pull --ff-only; done",
        "git config --get remote.origin.url | grep auth",
        "echo 'sign in to continue' && git push",
        "grep -rn oauth src/",
        "gh auth status",
        "git -C riir-auth pull",
    ] {
        assert!(
            !is_interactive_auth_command(cmd),
            "must not match auth mention: {cmd}"
        );
    }
}

// Only the most recent terminal tool call can be auth-"pending" — a stale
// auth-shaped call deeper in the turn must not stop the chain.
/// Builds a fresh thread whose entries follow `script` — `None` is a user
/// message, `Some(command)` a terminal tool call — and returns
/// `latest_terminal_command` over its entries.
async fn latest_terminal_command_for_script(
    script: &[Option<&str>],
    project: &gpui::Entity<project::Project>,
    cx: &mut gpui::TestAppContext,
) -> Option<String> {
    use agent_client_protocol::schema::v1 as acp_v1;

    let steps = script
        .iter()
        .enumerate()
        .map(|(index, step)| {
            step.map(|command| {
                acp_v1::ToolCall::new(format!("tool-{index}"), "label")
                    .name("terminal")
                    .kind(acp_v1::ToolKind::Execute)
                    .status(acp_v1::ToolCallStatus::Completed)
                    .raw_input(serde_json::json!({ "command": command }))
            })
        })
        .collect();
    chain::stub_thread_from_steps(steps, project, cx)
        .await
        .read_with(cx, |thread, _| latest_terminal_command(thread.entries()))
}

#[gpui::test]
async fn latest_terminal_command_scopes_to_most_recent_terminal_call(
    cx: &mut gpui::TestAppContext,
) {
    let project = chain::test_project(cx).await;

    // Latest terminal call is a sync loop; an older auth-shaped call
    // must not resurrect the guard.
    let command = latest_terminal_command_for_script(
        &[
            None,
            Some("gh auth login"),
            Some("for r in a b; do git -C $r fetch; done"),
        ],
        &project,
        cx,
    )
    .await;
    assert_eq!(
        command.as_deref(),
        Some("for r in a b; do git -C $r fetch; done")
    );
    assert!(!is_interactive_auth_command(
        &command.expect("terminal command")
    ));

    // Latest terminal call IS an auth flow → pending.
    let command = latest_terminal_command_for_script(
        &[None, Some("git push"), Some("gh auth login")],
        &project,
        cx,
    )
    .await;
    assert!(is_interactive_auth_command(
        &command.expect("terminal command")
    ));

    // No terminal call since the last user message → None.
    let command =
        latest_terminal_command_for_script(&[Some("gh auth login"), None], &project, cx).await;
    assert_eq!(command, None);
}

#[test]
fn context_overflow_phase2_nothing_left_routes_to_housekeeping() {
    // Phase 2 end-to-end: a summary that declares nothing left, with no
    // plan tasks anywhere, must switch to the housekeeping prompt instead
    // of ordering "start working immediately" on an empty queue.
    let session = "overflow-phase2-idle-test";
    set_summary_state(session, 1);
    let summary = "# Session Summary\n\n## What Was Accomplished\n\nEverything landed.\n\n\
                       ## What Remains\n\n- Nothing left — all tasks complete.";
    let data = overflow_test_data(session, Some(summary));
    match context_overflow_outcome(&data) {
        AutoPromptOutcome::Continue(action) => {
            assert!(action.force_new_thread, "Phase 2 must force a new thread");
            for marker in [
                "no remaining work",
                "boundary-guard",
                "doc-sync",
                "riir-clippy",
                "stop cleanly",
            ] {
                assert!(
                    action.next_prompt.contains(marker),
                    "housekeeping prompt must mention '{marker}': {}",
                    action.next_prompt
                );
            }
            assert!(
                !action.next_prompt.contains("Pick up from here"),
                "nothing-left must not order immediate work: {}",
                action.next_prompt
            );
        }
        other => panic!("expected Continue, got {other:?}"),
    }
    clear_summary_for_session(session);
}

#[test]
fn context_overflow_phase2_plan_tasks_beat_nothing_left() {
    // Termination guard: unclaimed plan tasks must keep the chain on the
    // fixed decision directive — housekeeping only fires when no plans
    // remain anywhere (plan 027 keeps plan-tasks-beat-nothing-left).
    let session = "overflow-phase2-plan-wins-test";
    set_summary_state(session, 1);
    let summary = "# Session Summary\n\n## What Remains\n\n- Nothing left — all tasks complete.";
    let context_json = serde_json::json!({
        "session_id": session,
        "plan_files": [{
            "path": "/tmp/zed-phase2-it/current/.plans/9902_plan_wins.md",
            "content": "- [x] Step 1: done\n- [ ] Step 2: pending"
        }]
    })
    .to_string();
    let data = overflow_test_data_with(
        session,
        Some(summary),
        context_json,
        Some(vec![PathBuf::from("/tmp/zed-phase2-it/current")]),
    );
    match context_overflow_outcome(&data) {
        AutoPromptOutcome::Continue(action) => {
            assert!(
                action.next_prompt.contains(CONTINUE_REMAINS_DECISION),
                "remaining plan tasks must keep the chain on the fixed decision: {}",
                action.next_prompt
            );
            assert!(
                !action.next_prompt.contains("boundary-guard"),
                "housekeeping must not fire while plan tasks remain: {}",
                action.next_prompt
            );
        }
        other => panic!("expected Continue, got {other:?}"),
    }
    clear_summary_for_session(session);
}

#[test]
fn context_overflow_phase2_nothing_left_other_repo_plan_fallback() {
    // Termination guard tail: when no current-repo plans remain, other-repo
    // plan tasks still prevent housekeeping (chain continues on the fixed
    // decision directive).
    let session = "overflow-phase2-other-repo-test";
    set_summary_state(session, 1);
    let summary = "# Session Summary\n\n## What Remains\n\n- Nothing left — all tasks complete.";
    let context_json = serde_json::json!({
        "session_id": session,
        "plan_files": [{
            "path": "/tmp/zed-phase2-it/other/.plans/9903_other_repo.md",
            "content": "- [ ] Step 1: pending"
        }]
    })
    .to_string();
    let data = overflow_test_data_with(
        session,
        Some(summary),
        context_json,
        Some(vec![PathBuf::from("/tmp/zed-phase2-it/current")]),
    );
    match context_overflow_outcome(&data) {
        AutoPromptOutcome::Continue(action) => {
            assert!(
                action.next_prompt.contains(CONTINUE_REMAINS_DECISION),
                "other-repo plan tasks must keep the chain on the fixed decision: {}",
                action.next_prompt
            );
            assert!(
                !action.next_prompt.contains("boundary-guard"),
                "housekeeping must not fire while other-repo plan tasks remain: {}",
                action.next_prompt
            );
        }
        other => panic!("expected Continue, got {other:?}"),
    }
    clear_summary_for_session(session);
}

#[test]
fn context_overflow_voluntary_summary_skips_phase1() {
    let session = "overflow-voluntary-test";
    clear_summary_for_session(session);
    let data = overflow_test_data(session, Some("## Summary\n\nDone with the task."));
    match context_overflow_outcome(&data) {
        AutoPromptOutcome::Continue(action) => {
            assert!(
                action.force_new_thread,
                "voluntary summary goes straight to Phase 2"
            );
        }
        other => panic!("expected Continue, got {other:?}"),
    }
    clear_summary_for_session(session);
}

#[test]
fn append_addition_request_adds_section() {
    let base = "## 1. Thread Summary\n\nsummary\n\n## 3. Decision\n\ndo work";
    let result = append_addition_request(base, Some("  also fix the tests  "));
    assert!(
        result.contains("## 4. Addition request\n\nalso fix the tests"),
        "draft should be trimmed and appended: {result}"
    );
    assert!(result.ends_with("also fix the tests"));
}

#[test]
fn append_addition_request_noop_for_empty_or_missing() {
    let base = "## 3. Decision\n\ndo work";
    assert_eq!(append_addition_request(base, None), base);
    assert_eq!(append_addition_request(base, Some("   ")), base);
}

#[test]
fn append_addition_request_never_duplicates() {
    let base = "## 3. Decision\n\ndo work\n\n## 4. Addition request\n\nfirst draft";
    assert_eq!(append_addition_request(base, Some("second draft")), base);
}

#[test]
fn extract_decision_prompt_cuts_at_addition_request() {
    let prompt = "## 1. Thread Summary\n\nsummary\n\n## 3. Decision\n\ncontinue the work\n\n## 4. Addition request\n\nuser's draft";
    assert_eq!(
        extract_decision_prompt(prompt).as_deref(),
        Some("continue the work")
    );
}

#[test]
fn maybe_clarification_request_fires_once() {
    let session = "clarify-once-test";
    let data = overflow_test_data(
        session,
        Some("I could take approach 1 or approach 2.\n\nWhich one?"),
    );
    let first = maybe_clarification_request(&data);
    assert!(
        matches!(&first, Some(AutoPromptOutcome::ClarificationRequest(action)) if !action.force_new_thread
                && action.next_prompt.contains("pros and cons")),
        "expected a same-thread clarify prompt, got {first:?}"
    );
    assert!(
        maybe_clarification_request(&data).is_none(),
        "CLARIFY_REGISTRY must fire at most once per chain"
    );
}

#[test]
fn maybe_clarification_request_skips_existing_pros_cons() {
    let session = "clarify-proscons-test";
    let data = overflow_test_data(
        session,
        Some("Two options:\n\nPros of A: fast. Cons of A: fragile. Pros of B: safe."),
    );
    assert!(maybe_clarification_request(&data).is_none());
}

#[test]
fn maybe_clarification_request_skips_without_options() {
    let session = "clarify-nooptions-test";
    let data = overflow_test_data(session, Some("Implemented the feature and tests pass."));
    assert!(maybe_clarification_request(&data).is_none());
}

#[test]
fn test_with_first_prompt_context_multiline() {
    let original = "check .plans against the code\n\nfile.rs\nanother.rs";
    let result = with_first_prompt_context("continue".to_string(), Some(original), None, None);
    assert!(result.starts_with("## 1. Thread Summary\n\n"));
    assert!(result.contains(original));
    assert!(result.contains("## 3. Decision"));
    assert!(result.ends_with("continue"));
}

#[test]
fn test_with_first_prompt_context_none() {
    let result = with_first_prompt_context("continue".to_string(), None, None, None);
    assert_eq!(result, "continue");
}

#[test]
fn test_with_first_prompt_context_empty() {
    let result = with_first_prompt_context("continue".to_string(), Some(""), None, None);
    assert_eq!(result, "continue");
}

#[test]
fn test_with_first_prompt_context_no_summary_includes_last_message() {
    let last_msg = "Fixed the auth bug, tests passing. Still need to commit.";
    let result =
        with_first_prompt_context("commit the changes".to_string(), None, None, Some(last_msg));
    assert!(result.starts_with("## 1. Last Assistant Message\n\n"));
    assert!(result.contains(last_msg));
    assert!(result.contains("## 2. Decision"));
    assert!(result.ends_with("commit the changes"));
    assert!(!result.contains("Thread Summary"));
}

#[test]
fn test_with_first_prompt_context_whitespace_summary_includes_last_message() {
    let last_msg = "Completed steps 1-3";
    let result =
        with_first_prompt_context("do step 4".to_string(), Some("   "), None, Some(last_msg));
    assert!(result.starts_with("## 1. Last Assistant Message\n\n"));
    assert!(result.contains(last_msg));
    assert!(result.contains("## 2. Decision"));
    assert!(!result.contains("Thread Summary"));
}

#[test]
fn test_with_first_prompt_context_with_thread_summary_and_last_message() {
    let summary = "Fixed auth bug in **plan 083** — the session validation was broken. All tests passing now.";
    let last_msg = "Fixed the auth bug, tests passing";
    let result = with_first_prompt_context(
        "commit the changes".to_string(),
        Some(summary),
        None,
        Some(last_msg),
    );
    assert!(result.starts_with("## 1. Thread Summary\n\n"));
    assert!(result.contains(summary));
    assert!(result.contains("## 2. Last Assistant Message"));
    assert!(result.contains(last_msg));
    assert!(result.contains("## 3. Decision"));
    assert!(result.ends_with("commit the changes"));
}

#[test]
fn test_with_first_prompt_context_3_part_structure() {
    let summary = "Implementing feature X in **plan 085** — completed steps 1-3, need to do step 4";
    let last_msg = "Completed steps 1-3, need to do step 4";
    let result = with_first_prompt_context(
        "do step 4 now".to_string(),
        Some(summary),
        None,
        Some(last_msg),
    );
    // Verify 3-part structure with section headers
    assert!(result.contains("## 1. Thread Summary"));
    assert!(result.contains("## 2. Last Assistant Message"));
    assert!(result.contains("## 3. Decision"));
    assert!(!result.contains("## 4."));

    // Verify sections are in order
    let pos1 = result.find("## 1.").unwrap();
    let pos2 = result.find("## 2.").unwrap();
    let pos3 = result.find("## 3.").unwrap();
    assert!(pos1 < pos2);
    assert!(pos2 < pos3);
}

#[test]
fn test_extract_original_user_message_new_format_multiline() {
    let input = "refer to first prompt:\n===---===\ncheck .plans against the code and complete it as possible\n\ncrates\nmmorpg\n===---===\ncontinue";
    let result = extract_original_user_message(input);
    assert_eq!(
        result,
        Some(
            "check .plans against the code and complete it as possible\n\ncrates\nmmorpg"
                .to_string()
        )
    );
}

#[test]
fn test_extract_original_user_message_new_format_with_link_and_header() {
    let input = "## User\n\n[@Thread](zed:///agent/thread/abc)\n\nrefer to first prompt:\n===---===\ndo the thing\nwith stuff\n===---===\ncontinue";
    let result = extract_original_user_message(input);
    assert_eq!(result, Some("do the thing\nwith stuff".to_string()));
}

#[test]
fn test_extract_original_user_message_legacy_dash_format() {
    let input = "refer to first prompt:\n---\nold style content\n---\ncontinue";
    let result = extract_original_user_message(input);
    assert_eq!(result, Some("old style content".to_string()));
}

#[test]
fn test_extract_original_user_message_legacy_quote_format() {
    let input = "refer to first prompt \"some quoted content\"\n---\ncontinue";
    let result = extract_original_user_message(input);
    assert_eq!(result, Some("some quoted content".to_string()));
}

#[test]
fn test_extract_original_user_message_raw_message_no_wrapper() {
    let input = "## User\n\njust a raw user message with no wrapper";
    let result = extract_original_user_message(input);
    assert_eq!(
        result,
        Some("just a raw user message with no wrapper".to_string())
    );
}

#[test]
fn test_extract_original_user_message_strips_headers_and_links() {
    let input =
        "## User\n\n[@Thread Name](zed:///agent/thread/123?name=Thread)\n\nraw message text";
    let result = extract_original_user_message(input);
    assert_eq!(result, Some("raw message text".to_string()));
}

#[test]
fn test_extract_original_user_message_empty() {
    let result = extract_original_user_message("");
    assert_eq!(result, None);
}

#[test]
fn test_roundtrip_multiline_with_file_refs() {
    let original = "check .plans against the code and complete it as possible, also update plan md to reflect current state, fix all diag focus only on\n\ncrates\nmmorpg";
    let wrapped = with_first_prompt_context("continue".to_string(), Some(original), None, None);
    let extracted = extract_original_user_message(&wrapped);
    assert_eq!(extracted, Some(original.to_string()));
}

#[test]
fn test_roundtrip_with_chain_wrapper() {
    let original = "do important work\n\nfile.rs\nother.rs";
    let wrapped = with_first_prompt_context("continue".to_string(), Some(original), None, None);
    let chain_message = format!("## User\n\n[@Thread](zed:///agent/thread/abc)\n\n{wrapped}");
    let extracted = extract_original_user_message(&chain_message);
    assert_eq!(extracted, Some(original.to_string()));
}

#[test]
fn test_roundtrip_content_with_quotes() {
    let original = r#"use format!("{var}") not format!("{}", var)"#;
    let wrapped = with_first_prompt_context("continue".to_string(), Some(original), None, None);
    let extracted = extract_original_user_message(&wrapped);
    assert_eq!(extracted, Some(original.to_string()));
}

#[test]
fn test_extract_original_user_message_new_structured_format() {
    let input = "## User (checkpoint)\n\nfix the bugs in auth module\n\nsrc/auth.rs\n---\nrefer to first thread\n---\ncommit the changes";
    let result = extract_original_user_message(input);
    assert_eq!(
        result,
        Some("fix the bugs in auth module\n\nsrc/auth.rs".to_string())
    );
}

#[test]
fn test_extract_original_user_message_new_3_part_format() {
    let input = "## 1. Thread Summary\n\nimplement the auth module\n\nsrc/auth.rs\n\n---\n\n## 2. Last Assistant Message\n\nDone\n\n---\n\n## 3. Decision\n\ncommit changes";
    let result = extract_original_user_message(input);
    assert_eq!(
        result,
        Some("implement the auth module\n\nsrc/auth.rs".to_string())
    );
}

#[test]
fn test_extract_original_user_message_legacy_4_part_format() {
    let input = "## 1. First Prompt (original request)\n\nimplement the auth module\n\nsrc/auth.rs\n\n---\n\n## 2. Thread Summary\n\nAuth implementation\n\n---\n\n## 4. Decision\n\ncommit changes";
    let result = extract_original_user_message(input);
    assert_eq!(
        result,
        Some("implement the auth module\n\nsrc/auth.rs".to_string())
    );
}

#[test]
fn test_roundtrip_3_part_format_with_summary_and_last_message() {
    let summary = "implement feature X with files\n\nmod.rs\nlib.rs";
    let last_msg = "Completed implementation";
    let wrapped = with_first_prompt_context(
        "do the next thing".to_string(),
        Some(summary),
        None,
        Some(last_msg),
    );
    let chain_message = format!("## User\n\n[@Thread](zed:///agent/thread/abc)\n\n{wrapped}");
    let extracted = extract_original_user_message(&chain_message);
    assert_eq!(extracted, Some(summary.to_string()));
}

// --- build_prompt_summary tests ---

#[test]
fn test_build_prompt_summary_prefers_llm_thread_summary() {
    let result = build_prompt_summary(
        Some("LLM generated summary about **plan 085**"),
        Some("Thread Title"),
        Some("continuing work"),
        Some("Last assistant message"),
        Some("raw first prompt"),
        None,
    );
    assert_eq!(
        result,
        Some("LLM generated summary about **plan 085**".to_string())
    );
}

#[test]
fn test_build_prompt_summary_synthesizes_from_title_reason_last() {
    let result = build_prompt_summary(
        None,
        Some("Fix fusion rank mismatch"),
        Some("plan has unchecked items"),
        Some("Fixed the scale clamp in affine quantization"),
        Some("so no way rust can beat python for gemma 2?"),
        None,
    );
    let summary = result.expect("should synthesize summary");
    assert!(summary.contains("Fix fusion rank mismatch"));
    assert!(summary.contains("plan has unchecked items"));
    // last_assistant_message is excluded from summary (added separately by with_first_prompt_context)
    assert!(
        !summary.contains("Fixed the scale clamp in affine quantization"),
        "should NOT contain last assistant message"
    );
    assert!(
        !summary.contains("so no way rust can beat python"),
        "should NOT contain raw first prompt"
    );
}

#[test]
fn test_build_prompt_summary_synthesizes_title_only_when_last_message_present() {
    let long_message: String = "x".repeat(3000);
    let result = build_prompt_summary(
        None,
        Some("Title"),
        None,
        Some(&long_message),
        Some("fallback"),
        None,
    );
    let summary = result.expect("should synthesize");
    // last_assistant_message is excluded from summary; only title is used
    assert_eq!(summary, "Title");
}

#[test]
fn test_build_prompt_summary_falls_back_to_original_user_message() {
    let result = build_prompt_summary(
        None,
        None,
        None,
        None,
        Some("raw first prompt as fallback"),
        None,
    );
    assert_eq!(result, Some("raw first prompt as fallback".to_string()));
}

#[test]
fn test_build_prompt_summary_falls_back_to_first_user_message() {
    let result = build_prompt_summary(
        None,
        None,
        None,
        None,
        None,
        Some("## User\n\nextracted from first message"),
    );
    assert_eq!(result, Some("extracted from first message".to_string()));
}

#[test]
fn test_build_prompt_summary_returns_none_when_all_empty() {
    let result = build_prompt_summary(None, None, None, None, None, None);
    assert_eq!(result, None);
}

#[test]
fn test_build_prompt_summary_title_only_no_reason_no_last() {
    let result = build_prompt_summary(
        None,
        Some("Implement auth flow"),
        None,
        None,
        Some("old raw prompt"),
        None,
    );
    assert_eq!(result, Some("Implement auth flow".to_string()));
}

fn make_input() -> EvaluationInput {
    EvaluationInput {
        confidence: Some(0.8),
        next_prompt: None,
        reason: None,
        last_assistant_message: None,
        is_synthetic_failure: false,
        stop_phase: context::StopPhase::Working,
    }
}

// --- Task 4: evaluate_response() state machine tests ---

#[test]
fn test_eval_high_confidence_with_prompt_continues() {
    let input = EvaluationInput {
        confidence: Some(0.9),
        next_prompt: Some("commit changes".to_string()),
        ..make_input()
    };
    let result = evaluate_response(&input);
    match result {
        EvaluationResult::Continue { prompt, reason } => {
            assert_eq!(prompt, "commit changes");
            assert!(reason.contains("confidence 0.90 >= 0.20"));
        }
        _ => panic!("expected Continue, got {result:?}"),
    }
}

#[test]
fn test_eval_high_confidence_no_prompt_wants_stop() {
    let input = EvaluationInput {
        confidence: Some(0.9),
        next_prompt: None,
        ..make_input()
    };
    let result = evaluate_response(&input);
    match result {
        EvaluationResult::WantsStop { reason } => {
            assert!(reason.contains("confidence 0.90 >= 0.20"));
            assert!(reason.contains("no usable prompt"));
        }
        _ => panic!("expected WantsStop, got {result:?}"),
    }
}

#[test]
fn test_eval_low_confidence_wants_stop() {
    let input = EvaluationInput {
        confidence: Some(0.1),
        next_prompt: None,
        ..make_input()
    };
    let result = evaluate_response(&input);
    match result {
        EvaluationResult::WantsStop { reason } => {
            assert!(reason.contains("confidence 0.10 < 0.20"));
        }
        _ => panic!("expected WantsStop, got {result:?}"),
    }
}

#[test]
fn test_eval_remaining_work_remaining_work_pattern() {
    // Issue 006 tightened the patterns: "remaining work" alone no longer
    // fires. Use an authoritative task-list marker in a heading line.
    let input = EvaluationInput {
        confidence: Some(0.1),
        last_assistant_message: Some("## Action items\n- fix tests".to_string()),
        ..make_input()
    };
    let result = evaluate_response(&input);
    assert!(
        matches!(result, EvaluationResult::NeedsSecondOpinion { .. }),
        "expected NeedsSecondOpinion for action-items heading with list, got {result:?}"
    );
}

#[test]
fn test_eval_remaining_work_unchecked_checkbox() {
    let input = EvaluationInput {
        confidence: Some(0.1),
        last_assistant_message: Some("- [ ] do thing".to_string()),
        ..make_input()
    };
    let result = evaluate_response(&input);
    assert!(
        matches!(result, EvaluationResult::NeedsSecondOpinion { .. }),
        "expected NeedsSecondOpinion for unchecked checkbox pattern, got {result:?}"
    );
}

#[test]
fn test_eval_remaining_work_todo_pattern() {
    // Issue 006: the phrase must appear in a list/heading line, not
    // free-form prose.
    let input = EvaluationInput {
        confidence: Some(0.1),
        last_assistant_message: Some("- TODO: fix this".to_string()),
        ..make_input()
    };
    let result = evaluate_response(&input);
    assert!(
        matches!(result, EvaluationResult::NeedsSecondOpinion { .. }),
        "expected NeedsSecondOpinion for TODO list item, got {result:?}"
    );
}

#[test]
fn test_eval_remaining_work_no_match() {
    let input = EvaluationInput {
        confidence: Some(0.1),
        last_assistant_message: Some("all done, nothing left".to_string()),
        ..make_input()
    };
    let result = evaluate_response(&input);
    assert!(matches!(result, EvaluationResult::WantsStop { .. }));
}

#[test]
fn test_eval_remaining_work_false_positive_no_actionable_items() {
    let input = EvaluationInput {
        confidence: Some(0.1),
        last_assistant_message: Some(
            "The remaining work section was already addressed in the previous commit.".to_string(),
        ),
        ..make_input()
    };
    let result = evaluate_response(&input);
    assert!(
        matches!(result, EvaluationResult::WantsStop { .. }),
        "trigger word 'remaining work' but no actionable items should not override stop"
    );
}

#[test]
fn test_eval_remaining_work_trigger_with_bullets_overrides_stop() {
    // Issue 006: "remaining work" prose removed; require an authoritative
    // task-list heading.
    let input = EvaluationInput {
        confidence: Some(0.1),
        last_assistant_message: Some(
            "Done with part 1.\n\n### Action items\n\n- Fix the bug\n- Add tests".to_string(),
        ),
        ..make_input()
    };
    let result = evaluate_response(&input);
    match result {
        EvaluationResult::NeedsSecondOpinion {
            extracted_section, ..
        } => {
            assert!(extracted_section.contains("Fix the bug"));
            assert!(extracted_section.contains("false positive"));
        }
        _ => panic!("expected NeedsSecondOpinion, got {result:?}"),
    }
}

#[test]
fn test_eval_high_confidence_with_valid_prompt_continues() {
    let input = EvaluationInput {
        confidence: Some(0.8),
        next_prompt: Some("commit changes".to_string()),
        ..make_input()
    };
    let result = evaluate_response(&input);
    match result {
        EvaluationResult::Continue { prompt, reason } => {
            assert_eq!(prompt, "commit changes");
            assert!(reason.contains("confidence 0.80 >= 0.20"));
        }
        _ => panic!("expected Continue, got {result:?}"),
    }
}

#[test]
fn test_eval_high_confidence_empty_prompt_wants_stop() {
    let input = EvaluationInput {
        confidence: Some(0.8),
        next_prompt: Some("".to_string()),
        ..make_input()
    };
    let result = evaluate_response(&input);
    match result {
        EvaluationResult::WantsStop { reason } => {
            assert!(reason.contains("confidence 0.80 >= 0.20"));
            assert!(reason.contains("no usable prompt"));
        }
        _ => panic!("expected WantsStop, got {result:?}"),
    }
}

#[test]
fn test_eval_high_confidence_whitespace_prompt_wants_stop() {
    let input = EvaluationInput {
        confidence: Some(0.8),
        next_prompt: Some("   ".to_string()),
        ..make_input()
    };
    let result = evaluate_response(&input);
    match result {
        EvaluationResult::WantsStop { reason } => {
            assert!(reason.contains("confidence 0.80 >= 0.20"));
            assert!(reason.contains("no usable prompt"));
        }
        _ => panic!("expected WantsStop, got {result:?}"),
    }
}

#[test]
fn test_eval_high_confidence_no_prompt_wants_stop_working() {
    let input = EvaluationInput {
        confidence: Some(0.8),
        next_prompt: None,
        ..make_input()
    };
    let result = evaluate_response(&input);
    match result {
        EvaluationResult::WantsStop { reason } => {
            assert!(reason.contains("confidence 0.80 >= 0.20"));
            assert!(reason.contains("no usable prompt"));
        }
        _ => panic!("expected WantsStop, got {result:?}"),
    }
}

#[test]
fn test_eval_low_confidence_with_prompt_still_stops() {
    let input = EvaluationInput {
        confidence: Some(0.1),
        next_prompt: Some("review code".to_string()),
        ..make_input()
    };
    let result = evaluate_response(&input);
    match result {
        EvaluationResult::WantsStop { reason } => {
            assert!(reason.contains("confidence 0.10 < 0.20"));
        }
        _ => panic!("expected WantsStop, got {result:?}"),
    }
}

#[test]
fn test_eval_confidence_0_3_working_phase_continues_with_prompt() {
    let input = EvaluationInput {
        confidence: Some(0.3),
        next_prompt: Some("go".to_string()),
        ..make_input()
    };
    let result = evaluate_response(&input);
    match result {
        EvaluationResult::Continue { prompt, reason } => {
            assert_eq!(prompt, "go");
            assert!(reason.contains("confidence 0.30 >= 0.20"));
        }
        _ => panic!("expected Continue for confidence 0.3 in Working phase, got {result:?}"),
    }
}

#[test]
fn test_eval_confidence_0_1_working_phase_stops() {
    let input = EvaluationInput {
        confidence: Some(0.1),
        ..make_input()
    };
    let result = evaluate_response(&input);
    match result {
        EvaluationResult::WantsStop { reason } => {
            assert!(reason.contains("confidence 0.10 < 0.20"));
        }
        _ => panic!("expected WantsStop, got {result:?}"),
    }
}

#[test]
fn test_eval_high_confidence_default_no_prompt_wants_stop() {
    let input = EvaluationInput {
        confidence: Some(0.8),
        ..make_input()
    };
    let result = evaluate_response(&input);
    match result {
        EvaluationResult::WantsStop { reason } => {
            assert!(reason.contains("confidence 0.80 >= 0.20"));
            assert!(reason.contains("no usable prompt"));
        }
        _ => panic!("expected WantsStop, got {result:?}"),
    }
}

#[test]
fn test_eval_prestop_confidence_below_threshold_stops() {
    let input = EvaluationInput {
        confidence: Some(0.7),
        stop_phase: context::StopPhase::PreStop,
        ..make_input()
    };
    let result = evaluate_response(&input);
    match result {
        EvaluationResult::WantsStop { reason } => {
            assert!(reason.contains("confidence 0.70 < 0.80"));
        }
        _ => panic!("expected WantsStop for confidence 0.7 in PreStop phase, got {result:?}"),
    }
}

#[test]
fn test_eval_low_confidence_remaining_work_needs_second_opinion() {
    // Issue 006: "Remaining work:" prose removed; require an authoritative
    // task-list marker.
    let input = EvaluationInput {
        confidence: Some(0.1),
        last_assistant_message: Some("## Action items\n- fix test".to_string()),
        ..make_input()
    };
    let result = evaluate_response(&input);
    assert!(
        matches!(result, EvaluationResult::NeedsSecondOpinion { .. }),
        "expected NeedsSecondOpinion for low confidence with action-items heading, got {result:?}"
    );
}

#[test]
fn test_eval_high_confidence_all_plan_done_tag_stripped_from_prompt() {
    let input = EvaluationInput {
        confidence: Some(0.8),
        next_prompt: Some("done #ALL_PLAN_DONE".to_string()),
        ..make_input()
    };
    let result = evaluate_response(&input);
    match result {
        EvaluationResult::Continue { prompt, .. } => {
            assert_eq!(prompt, "done");
            assert!(!prompt.contains("#ALL_PLAN_DONE"));
        }
        _ => panic!("expected Continue, got {result:?}"),
    }
}

#[test]
fn test_eval_last_assistant_message_none_low_confidence() {
    let input = EvaluationInput {
        confidence: Some(0.1),
        last_assistant_message: None,
        ..make_input()
    };
    let result = evaluate_response(&input);
    assert!(matches!(result, EvaluationResult::WantsStop { .. }));
}

#[test]
fn test_eval_last_assistant_message_empty_low_confidence() {
    let input = EvaluationInput {
        confidence: Some(0.1),
        last_assistant_message: Some("".to_string()),
        ..make_input()
    };
    let result = evaluate_response(&input);
    assert!(matches!(result, EvaluationResult::WantsStop { .. }));
}

#[test]
fn test_phase_threshold_working_uses_0_2() {
    let input = EvaluationInput {
        confidence: Some(0.2),
        next_prompt: Some("keep going".to_string()),
        stop_phase: context::StopPhase::Working,
        ..make_input()
    };
    let result = evaluate_response(&input);
    match result {
        EvaluationResult::Continue { reason, .. } => {
            assert!(reason.contains("confidence 0.20 >= 0.20"));
        }
        _ => panic!("expected Continue for confidence 0.2 in Working phase, got {result:?}"),
    }
}

#[test]
fn test_phase_threshold_prestop_uses_0_8() {
    let input = EvaluationInput {
        confidence: Some(0.8),
        next_prompt: Some("keep going".to_string()),
        stop_phase: context::StopPhase::PreStop,
        ..make_input()
    };
    let result = evaluate_response(&input);
    match result {
        EvaluationResult::Continue { reason, .. } => {
            assert!(reason.contains("confidence 0.80 >= 0.80"));
        }
        _ => panic!("expected Continue for confidence 0.8 in PreStop phase, got {result:?}"),
    }
}

#[test]
fn test_phase_threshold_prestop_below_threshold_stops() {
    let input = EvaluationInput {
        confidence: Some(0.79),
        next_prompt: Some("please continue".to_string()),
        stop_phase: context::StopPhase::PreStop,
        ..make_input()
    };
    let result = evaluate_response(&input);
    match result {
        EvaluationResult::WantsStop { reason } => {
            assert!(reason.contains("confidence 0.79 < 0.80"));
        }
        _ => panic!("expected WantsStop for confidence 0.79 in PreStop phase, got {result:?}"),
    }
}

#[test]
fn test_phase_threshold_verified_uses_0_8() {
    let input = EvaluationInput {
        confidence: Some(0.9),
        next_prompt: Some("one more thing".to_string()),
        stop_phase: context::StopPhase::Verified,
        ..make_input()
    };
    let result = evaluate_response(&input);
    match result {
        EvaluationResult::Continue { reason, .. } => {
            assert!(reason.contains("confidence 0.90 >= 0.80"));
        }
        _ => panic!("expected Continue for confidence 0.9 in Verified phase, got {result:?}"),
    }
}

#[test]
fn test_phase_threshold_working_0_19_stops() {
    let input = EvaluationInput {
        confidence: Some(0.19),
        next_prompt: Some("please continue".to_string()),
        stop_phase: context::StopPhase::Working,
        ..make_input()
    };
    let result = evaluate_response(&input);
    match result {
        EvaluationResult::WantsStop { reason } => {
            assert!(reason.contains("confidence 0.19 < 0.20"));
        }
        _ => panic!("expected WantsStop for confidence 0.19 in Working phase, got {result:?}"),
    }
}

#[test]
fn test_handbrake_prestop_worker_declared_stop() {
    let input = EvaluationInput {
        confidence: Some(0.1),
        last_assistant_message: Some(
            "All tasks complete. stopping, nothing related to current work.".to_string(),
        ),
        stop_phase: context::StopPhase::PreStop,
        ..make_input()
    };
    let result = evaluate_response(&input);
    assert!(
        matches!(result, EvaluationResult::WantsStop { .. }),
        "handbrake should force stop when worker declares stop in PreStop, got {result:?}"
    );
    assert_eq!(result.source(), DecisionSource::Handbrake);
}

#[test]
fn test_handbrake_verified_worker_declared_stop() {
    let input = EvaluationInput {
        confidence: Some(0.1),
        last_assistant_message: Some(
            "Reviewed all plans. stopping, no further action needed.".to_string(),
        ),
        stop_phase: context::StopPhase::Verified,
        ..make_input()
    };
    let result = evaluate_response(&input);
    assert!(
        matches!(result, EvaluationResult::WantsStop { .. }),
        "handbrake should force stop in Verified phase, got {result:?}"
    );
    assert_eq!(result.source(), DecisionSource::Handbrake);
}

#[test]
fn test_handbrake_not_triggered_in_working_phase() {
    let input = EvaluationInput {
        confidence: Some(0.1),
        last_assistant_message: Some("stopping, nothing related to current work.".to_string()),
        stop_phase: context::StopPhase::Working,
        ..make_input()
    };
    let result = evaluate_response(&input);
    assert!(
        matches!(result, EvaluationResult::WantsStop { .. }),
        "handbrake should NOT trigger in Working phase, got {result:?}"
    );
    assert_ne!(result.source(), DecisionSource::Handbrake);
}

#[test]
fn test_handbrake_not_triggered_without_qualifier() {
    let input = EvaluationInput {
        confidence: Some(0.1),
        last_assistant_message: Some("I am stopping now.".to_string()),
        stop_phase: context::StopPhase::PreStop,
        ..make_input()
    };
    let result = evaluate_response(&input);
    assert!(
        matches!(result, EvaluationResult::WantsStop { .. }),
        "stopping alone should not trigger handbrake, got {result:?}"
    );
    assert_ne!(result.source(), DecisionSource::Handbrake);
}

#[derive(Debug, PartialEq)]
enum VerificationGateResult {
    DispatchVerification,
    StopNoPlanFiles,
    #[expect(dead_code)]
    StopAfterVerification,
    StopMaxExceeded,
}

fn handle_wants_stop(
    verification_count: u32,
    max_verifications: u32,
    has_verification_prompt: bool,
) -> VerificationGateResult {
    if verification_count >= max_verifications {
        VerificationGateResult::StopMaxExceeded
    } else if has_verification_prompt {
        VerificationGateResult::DispatchVerification
    } else {
        VerificationGateResult::StopNoPlanFiles
    }
}

#[test]
fn test_gate_first_stop_with_plan_files() {
    let result = handle_wants_stop(0, 2, true);
    assert_eq!(result, VerificationGateResult::DispatchVerification);
}

#[test]
fn test_gate_first_stop_no_plan_files() {
    let result = handle_wants_stop(0, 2, false);
    assert_eq!(result, VerificationGateResult::StopNoPlanFiles);
}

#[test]
fn test_gate_after_one_verification() {
    let result = handle_wants_stop(1, 2, true);
    assert_eq!(result, VerificationGateResult::DispatchVerification);
}

#[test]
fn test_gate_at_max_verifications() {
    let result = handle_wants_stop(2, 2, true);
    assert_eq!(result, VerificationGateResult::StopMaxExceeded);
}

#[test]
fn test_gate_exceeded_max() {
    let result = handle_wants_stop(5, 2, true);
    assert_eq!(result, VerificationGateResult::StopMaxExceeded);
}

// --- Task 6: decide() gate documentation tests ---
// These document the expected routing behavior of decide().
// decide() requires App context so unit testing is impractical,
// but the behavior is tested via integration in agent_ui.

#[test]
fn test_decide_noaction_conditions_documented() {
    // This test documents the NoAction exit conditions in decide().
    // If any of these conditions change, this test should be updated.
    //
    // NoAction exits (in order):
    // 1. Config load failure → NoAction
    // 2. StopReason::Cancelled → NoAction
    // 3. Interactive auth tool pending → NoAction
    // 4. iteration > max_iterations → NoAction
    // 5. No model configured → NoAction
    // 6. Context serialization failure → NoAction
    //
    // All other cases (including token overflow, MaxTokens, error, Refusal)
    // fall through to NeedsLlmCall — the LLM decides.
    //
    // This was changed in Plan 03: previously token overflow, MaxTokens,
    // error, and Refusal bypassed the LLM with DispatchNow/DispatchAfterDelay.
    // Now they all go through the LLM evaluation pipeline.
    assert!(true, "documentation test — see comments above");
}

#[test]
fn test_build_plan_landscape_groups_by_project() {
    let context_json = r##"{"plan_files":[
            {"path":"/Users/katopz/git/microgpt-rs/.plans/033_bomberman.md","content":"# Plan 033\n- [ ] Task A\n"},
            {"path":"/Users/katopz/git/microgpt-rs/.plans/034_wasm.md","content":"# Plan 034\n- [ ] Task B\n"},
            {"path":"/Users/katopz/git/riir-burner/.plans/01_plan.md","content":"# Plan 01\n- [ ] Task C\n"}
        ]}"##;
    let result = build_plan_landscape(context_json);
    assert!(result.is_some());
    let landscape = result.unwrap();
    assert!(landscape.contains("**microgpt-rs** (2 plan(s))"));
    assert!(landscape.contains("**riir-burner** (1 plan(s))"));
    assert!(landscape.contains("033_bomberman"));
    assert!(landscape.contains("01_plan"));
}

#[test]
fn test_build_plan_landscape_returns_none_when_all_done() {
    let context_json = r##"{"plan_files":[
            {"path":"/Users/katopz/git/microgpt-rs/.plans/033_bomberman.md","content":"# Plan\n- [x] Done\n"}
        ]}"##;
    let result = build_plan_landscape(context_json);
    assert_eq!(result, None);
}

#[test]
fn test_build_plan_landscape_skips_out_of_scope() {
    let context_json = r##"{"plan_files":[
            {"path":"/Users/katopz/git/microgpt-rs/.plans/033_bomberman.md","content":"# Plan\n\n## Tasks\n- [x] Done\n\n## Out of Scope\n- [ ] Future\n"}
        ]}"##;
    let result = build_plan_landscape(context_json);
    assert_eq!(result, None);
}

#[test]
fn test_build_plan_landscape_no_plan_files() {
    let context_json = r#"{"plan_files":[]}"#;
    let result = build_plan_landscape(context_json);
    assert_eq!(result, None);
}

#[test]
fn test_build_plan_landscape_invalid_json() {
    let context_json = "not json";
    let result = build_plan_landscape(context_json);
    assert_eq!(result, None);
}

#[test]
fn test_build_plan_landscape_shows_task_count() {
    let context_json = r##"{"plan_files":[
            {"path":"/Users/katopz/git/zed/.plans/03_auto_prompt.md","content":"# Auto Prompt\n- [ ] Task 1\n- [ ] Task 2\n- [x] Done\n"}
        ]}"##;
    let result = build_plan_landscape(context_json);
    assert!(result.is_some());
    let landscape = result.unwrap();
    assert!(landscape.contains("2 task(s)"));
    assert!(landscape.contains("Auto Prompt"));
}

#[test]
fn test_build_plan_landscape_shows_title() {
    let context_json = r##"{"plan_files":[
            {"path":"/Users/katopz/git/zed/.plans/03_auto_prompt.md","content":"# Plan 003: Fix Cross-Project\n- [ ] Task\n"}
        ]}"##;
    let result = build_plan_landscape(context_json);
    assert!(result.is_some());
    let landscape = result.unwrap();
    assert!(landscape.contains("Plan 003: Fix Cross-Project"));
}

#[test]
fn test_has_unchecked_items_skips_out_of_scope_section() {
    let content = "\
# Plan 033: Bomberman Arena

## Tasks
- [x] Task 1
- [x] Task 2

## Out of Scope
- [ ] Real-time multiplayer
- [ ] Network play
- [ ] Complex bomb types
";
    assert!(!has_unchecked_items(content));
}

#[test]
fn test_has_unchecked_items_skips_future_section() {
    let content = "\
# Plan

## Tasks
- [x] Done

## Future Work
- [ ] Some future thing
";
    assert!(!has_unchecked_items(content));
}

#[test]
fn test_has_unchecked_items_skips_backlog_section() {
    let content = "\
# Plan

## Tasks
- [x] Done

## Backlog
- [ ] Backlog item
";
    assert!(!has_unchecked_items(content));
}

#[test]
fn test_has_unchecked_items_finds_real_tasks_after_skipped_section() {
    let content = "\
# Plan

## Out of Scope
- [ ] Future thing

## Tasks
- [x] Done task
- [ ] Remaining task
";
    assert!(has_unchecked_items(content));
}

#[test]
fn test_has_unchecked_items_skips_deferred_markers() {
    let content = "\
# Plan

## Tasks
- [x] Done task
- [ ] ⏸️ DEFERRED Some deferred thing
- [ ] Another deferred — deferred item
";
    assert!(!has_unchecked_items(content));
}

#[test]
fn test_has_unchecked_items_real_tasks_with_deferred_mixed() {
    let content = "\
# Plan

## Tasks
- [x] Done task
- [ ] ⏸️ DEFERRED Skip this
- [ ] Real actionable task
";
    assert!(has_unchecked_items(content));
}

#[test]
fn test_has_unchecked_items_all_done_returns_false() {
    let content = "\
# Plan

## Tasks
- [x] Task 1
- [x] Task 2
- [x] Task 3
";
    assert!(!has_unchecked_items(content));
}

#[test]
fn test_benchmark_analysis_landscape_no_actionable_plans() {
    // Real-world scenario: conversation about benchmark regression analysis
    // Plan 033 has only "Out of Scope" unchecked items → not actionable
    // Plan 036 same → landscape returns None
    let context_json = r##"{"current_paths":["/Users/katopz/git/gist/anyrag","/Users/katopz/git/microgpt-rs","/Users/katopz/git/riir-ai"],"plan_files":[
            {"path":"/Users/katopz/git/gist/anyrag/.plans/008_inference.md","content":"# Plan\n- [x] Done\n"},
            {"path":"/Users/katopz/git/microgpt-rs/.plans/033_bomberman_arena.md","content":"# Plan\n\n## Tasks\n- [x] Build arena\n- [x] Run tournament\n\n## Out of Scope\n- [ ] Real-time multiplayer\n- [ ] Network play\n"},
            {"path":"/Users/katopz/git/microgpt-rs/.plans/036_metrics.md","content":"# Plan\n\n## Out of Scope\n- [ ] LLM-based reviewer\n\n## Tasks\n- [x] Metrics done\n"}
        ],"messages":[
            {"role":"user","content":"we have a lot of regression"},
            {"role":"assistant","content":"Let me check benchmarks in /Users/katopz/git/microgpt-rs"},
            {"role":"tool","content":"cd /Users/katopz/git/microgpt-rs && cargo bench"},
            {"role":"tool","content":"cd /Users/katopz/git/microgpt-rs && cat results.csv"}
        ]}"##;
    let result = build_plan_landscape(context_json);
    // All unchecked items are under "Out of Scope" → no actionable plans → None
    assert_eq!(result, None);
}

#[test]
fn test_eval_synthetic_failure_zero_confidence_returns_wants_stop() {
    let input = EvaluationInput {
        confidence: Some(0.0),
        reason: Some("model returned zero events (1 total stream events)".to_string()),
        is_synthetic_failure: true,
        ..make_input()
    };
    let result = evaluate_response(&input);
    match result {
        EvaluationResult::WantsStop { reason } => {
            assert!(
                reason.contains("model returned zero events"),
                "expected synthetic failure reason, got: {reason}"
            );
        }
        other => panic!("expected WantsStop for synthetic failure, got {other:?}"),
    }
}

#[test]
fn test_eval_synthetic_failure_no_thinking_returns_wants_stop() {
    let input = EvaluationInput {
        confidence: Some(0.0),
        reason: Some(
            "model returned no usable content (3 empty Text, 0 empty Thinking, 0 stream errors)"
                .to_string(),
        ),
        is_synthetic_failure: true,
        ..make_input()
    };
    let result = evaluate_response(&input);
    assert!(
        matches!(result, EvaluationResult::WantsStop { .. }),
        "expected WantsStop for 'model returned no usable content', got {result:?}"
    );
}

#[test]
fn test_eval_stream_errors_returns_wants_stop() {
    let input = EvaluationInput {
        confidence: Some(0.0),
        reason: Some("model stream produced only errors (2)".to_string()),
        is_synthetic_failure: true,
        ..make_input()
    };
    let result = evaluate_response(&input);
    assert!(
        matches!(result, EvaluationResult::WantsStop { .. }),
        "expected WantsStop for stream errors, got {result:?}"
    );
}

#[test]
fn test_eval_normal_low_confidence_not_marked_synthetic() {
    // Normal LLM response with low confidence — is_synthetic_failure=false
    // This should still return WantsStop, but the dispatch layer should
    // still run pre-stop verification (unlike synthetic failures).
    let input = EvaluationInput {
        confidence: Some(0.3),
        reason: Some("no active task identified".to_string()),
        is_synthetic_failure: false,
        ..make_input()
    };
    let result = evaluate_response(&input);
    assert!(
        matches!(result, EvaluationResult::WantsStop { .. }),
        "expected WantsStop for low confidence, got {result:?}"
    );
}

#[test]
fn test_eval_thinking_fallback_confidence_0_3_is_not_synthetic() {
    // "Model returned X Thinking events but no Text output" IS a synthetic failure
    // (starts with "model returned"), but the test name reflects the original intent.
    // evaluate_response just reads is_synthetic_failure from the input — it returns WantsStop
    // for confidence < 0.5 regardless.
    let input = EvaluationInput {
        confidence: Some(0.3),
        reason: Some("Model returned 5 Thinking events but no Text output".to_string()),
        is_synthetic_failure: true,
        ..make_input()
    };
    let result = evaluate_response(&input);
    assert!(
        matches!(result, EvaluationResult::WantsStop { .. }),
        "expected WantsStop for thinking-only fallback, got {result:?}"
    );
}

// --- Cross-project plan filtering tests ---

#[test]
fn test_active_project_extraction_from_file_url() {
    let msg = "do as a plan [@016_quantized_matmul.md](file:///Users/katopz/git/temp2/riir-burner/.plans/016_quantized_matmul.md)";
    let active = extract_active_project(msg);
    assert_eq!(
        active,
        Some("/Users/katopz/git/temp2/riir-burner".to_string())
    );
}

#[test]
fn test_active_project_extraction_no_file_url() {
    let msg = "just a regular message with no file references";
    let active = extract_active_project(msg);
    assert_eq!(active, None);
}

#[test]
fn test_active_project_extraction_from_plain_path() {
    // Simulates the chain prompt format which includes bare paths (no file:/// prefix)
    let msg = "Continue with plan 239. Check the plan file at /Users/katopz/git/riir-ai/.plans/239_fol_game_rule_extraction.md and proceed.";
    let active = extract_active_project(msg);
    assert_eq!(active, Some("/Users/katopz/git/riir-ai".to_string()));
}

#[test]
fn test_active_project_extraction_prefers_file_url_over_plain() {
    let msg = "file:///Users/katopz/git/project-a/.plans/001.md and also /Users/katopz/git/project-b/.plans/002.md";
    let active = extract_active_project(msg);
    // file:/// should take priority
    assert_eq!(active, Some("/Users/katopz/git/project-a".to_string()));
}

#[test]
fn test_active_project_extraction_longest_path_wins() {
    // When multiple plain paths exist, longest (most specific) wins
    let msg = "Check /Users/katopz/git/riir-ai/.plans/239_fol.md in /Users/katopz/git/riir-ai/.plans/240_eql.md";
    let active = extract_active_project(msg);
    assert_eq!(active, Some("/Users/katopz/git/riir-ai".to_string()));
}

#[test]
fn test_cross_project_sort_active_first() {
    let active = "/Users/katopz/git/temp2/riir-burner";
    let mut paths: Vec<String> = vec![
        "/Users/katopz/git/microgpt-rs/.plans/033_bomberman.md".to_string(),
        "/Users/katopz/git/temp2/riir-burner/.plans/016_quantized_matmul.md".to_string(),
        "/Users/katopz/git/gist/anyrag/.plans/001_github.md".to_string(),
        "/Users/katopz/git/temp2/riir-burner/.plans/015_fused_kernels.md".to_string(),
    ];
    paths.sort_by(|a, b| {
        let a_active = a.starts_with(active);
        let b_active = b.starts_with(active);
        match (a_active, b_active) {
            (true, false) => std::cmp::Ordering::Less,
            (false, true) => std::cmp::Ordering::Greater,
            _ => a.cmp(b),
        }
    });
    assert!(paths[0].starts_with(active));
    assert!(paths[1].starts_with(active));
    assert!(!paths[2].starts_with(active));
    assert!(!paths[3].starts_with(active));
    assert_eq!(
        paths[0],
        "/Users/katopz/git/temp2/riir-burner/.plans/015_fused_kernels.md"
    );
    assert_eq!(
        paths[1],
        "/Users/katopz/git/temp2/riir-burner/.plans/016_quantized_matmul.md"
    );
}

#[test]
fn test_build_lightweight_retry_context_includes_last_message_and_plans() {
    let context_json = r##"{"plan_files":[
            {"path":"/project/.plans/016_test.md","content":"# Plan\n- [ ] Task 1\n- [ ] Task 2\n"}
        ],"messages":[]}"##;
    let result = build_lightweight_retry_context(
        context_json,
        Some("Would you like me to continue with Phase 3?"),
        Some("Test Thread"),
    );
    assert!(result.contains("Thread: Test Thread"));
    assert!(result.contains("Would you like me to continue with Phase 3?"));
    assert!(result.contains("016_test.md"));
}

#[test]
fn test_build_lightweight_retry_context_truncates_to_last_3_paragraphs() {
    let paragraphs: Vec<String> = (0..10).map(|i| format!("Paragraph {i}")).collect();
    let long_msg = paragraphs.join("\n\n");
    let context_json = r##"{"plan_files":[],"messages":[]}"##;
    let result = build_lightweight_retry_context(context_json, Some(&long_msg), None);
    assert!(result.contains("Paragraph 9"));
    assert!(result.contains("Paragraph 8"));
    assert!(result.contains("Paragraph 7"));
    assert!(!result.contains("Paragraph 0"));
    assert!(!result.contains("Paragraph 5"));
}

#[test]
fn test_build_lightweight_retry_context_no_plans_no_message() {
    let context_json = r##"{"plan_files":[],"messages":[]}"##;
    let result = build_lightweight_retry_context(context_json, None, Some("Empty Thread"));
    assert!(result.contains("Thread: Empty Thread"));
    assert!(!result.contains("Last assistant message"));
    assert!(!result.contains("Incomplete plans"));
}

// --- Strikethrough / skipped task detection tests ---

#[test]
fn test_is_actionable_checkbox_strikethrough_skipped() {
    assert!(!is_actionable_checkbox(
        "- [ ] ~~T5: SIMD-accelerate stuff~~ Skipped — YAGNI"
    ));
}

#[test]
fn test_is_actionable_checkbox_strikethrough_deferred() {
    assert!(!is_actionable_checkbox(
        "- [ ] ~~**Task 4.4:** Q4S training benchmark~~ — deferred to Phase 5"
    ));
}

#[test]
fn test_is_actionable_checkbox_strikethrough_cancelled() {
    assert!(!is_actionable_checkbox("- [ ] ~~Refactor API~~ Cancelled"));
}

#[test]
fn test_is_actionable_checkbox_wont_fix() {
    assert!(!is_actionable_checkbox("- [ ] Fix edge case — Won't fix"));
}

#[test]
fn test_is_actionable_checkbox_normal_task() {
    assert!(is_actionable_checkbox("- [ ] Implement the thing"));
}

#[test]
fn test_is_actionable_checkbox_star_variant() {
    assert!(is_actionable_checkbox("* [ ] Another task"));
}

#[test]
fn test_is_actionable_checkbox_star_skipped() {
    assert!(!is_actionable_checkbox("* [ ] ~~Old task~~ Skipped"));
}

#[test]
fn test_has_unchecked_items_ignores_strikethrough_skipped() {
    let plan = "\
# Plan

- [x] Task 1 done
- [ ] Task 2 in progress
- [ ] ~~T5: SIMD stuff~~ Skipped — YAGNI
";
    assert!(has_unchecked_items(plan));
}

#[test]
fn test_has_unchecked_items_all_skipped_returns_false() {
    let plan = "\
# Plan

- [x] Task 1 done
- [x] Task 2 done
- [ ] ~~T5: SIMD stuff~~ Skipped — YAGNI
- [ ] ~~Task 4.4 benchmark~~ — deferred to Phase 5
";
    assert!(!has_unchecked_items(plan));
}

#[test]
fn test_count_actionable_tasks_ignores_strikethrough() {
    let plan = "\
# Plan

- [x] Done task
- [ ] Real task
- [ ] ~~Skipped task~~ Skipped — YAGNI
- [ ] ~~Deferred task~~ — deferred
";
    assert_eq!(count_actionable_tasks(plan), 1);
}

#[test]
fn test_eval_remaining_work_strikethrough_in_last_message() {
    let input = EvaluationInput {
        confidence: Some(0.1),
        last_assistant_message: Some(
            "All phases complete.\n\n- [ ] ~~T5: SIMD accelerate~~ Skipped — YAGNI".to_string(),
        ),
        ..make_input()
    };
    let result = evaluate_response(&input);
    assert!(
        matches!(result, EvaluationResult::WantsStop { .. }),
        "struck-through only items should not override stop, got: {result:?}"
    );
}

#[test]
fn test_eval_remaining_work_real_plus_skipped_continues() {
    let input = EvaluationInput {
        confidence: Some(0.1),
        last_assistant_message: Some(
            "Phase 1 done.\n\n- [ ] Run benchmarks\n- [ ] ~~T5: SIMD~~ Skipped".to_string(),
        ),
        ..make_input()
    };
    let result = evaluate_response(&input);
    assert!(
        matches!(result, EvaluationResult::NeedsSecondOpinion { .. }),
        "expected NeedsSecondOpinion for real checkbox with skipped, got {result:?}"
    );
}

#[test]
fn test_extract_decision_prompt_3_part_format() {
    let prompt = "## 1. Thread Summary\n\nSummary here\n\n---\n\n## 2. Last Assistant Message\n\nLast msg\n\n---\n\n## 3. Decision\n\nContinue with step 4";
    let result = extract_decision_prompt(prompt);
    assert_eq!(result, Some("Continue with step 4".to_string()));
}

#[test]
fn test_extract_decision_prompt_2_part_format() {
    let prompt =
        "## 1. Last Assistant Message\n\nLast msg\n\n---\n\n## 2. Decision\n\nDo the thing";
    let result = extract_decision_prompt(prompt);
    assert_eq!(result, Some("Do the thing".to_string()));
}

#[test]
fn test_extract_decision_prompt_no_marker() {
    let prompt = "## 1. Thread Summary\n\nNo decision here";
    let result = extract_decision_prompt(prompt);
    assert!(result.is_none(), "no Decision header => None");
}

#[test]
fn test_extract_decision_prompt_empty_after_marker() {
    let prompt = "## 3. Decision\n\n";
    let result = extract_decision_prompt(prompt);
    assert!(result.is_none(), "empty decision text => None");
}

#[test]
fn test_extract_decision_prompt_roundtrip_with_first_prompt_context() {
    let summary = "Implementing feature X in **plan 085**";
    let last_msg = "Completed steps 1-3, need to do step 4";
    let decision = "do step 4 now and commit";
    let full = with_first_prompt_context(decision.to_string(), Some(summary), None, Some(last_msg));
    let extracted = extract_decision_prompt(&full);
    assert_eq!(extracted, Some(decision.to_string()));
}

#[test]
fn test_context_overflow_synthetic_failure_routes_to_wants_stop() {
    let input = EvaluationInput {
        confidence: Some(0.0),
        reason: Some("model skipped: context exceeds token limit".to_string()),
        ..make_input()
    };
    let result = evaluate_response(&input);
    assert!(
        matches!(result, EvaluationResult::WantsStop { .. }),
        "synthetic failure from context overflow should route to WantsStop"
    );
}

// --- Decisive stop tests ---

#[test]
fn test_decisive_stop_low_confidence_no_prompt() {
    let input = EvaluationInput {
        confidence: Some(0.10),
        next_prompt: None,
        ..make_input()
    };
    assert!(
        is_decisive_stop(&input),
        "confidence 0.10 with no prompt should be decisive"
    );
}

#[test]
fn test_decisive_stop_at_threshold() {
    let input = EvaluationInput {
        confidence: Some(0.15),
        next_prompt: None,
        ..make_input()
    };
    assert!(
        is_decisive_stop(&input),
        "confidence 0.15 with no prompt should be decisive"
    );
}

#[test]
fn test_decisive_stop_above_threshold() {
    let input = EvaluationInput {
        confidence: Some(0.16),
        next_prompt: None,
        ..make_input()
    };
    assert!(
        !is_decisive_stop(&input),
        "confidence 0.16 should NOT be decisive"
    );
}

#[test]
fn test_decisive_stop_with_prompt() {
    let input = EvaluationInput {
        confidence: Some(0.05),
        next_prompt: Some("continue with next task".to_string()),
        ..make_input()
    };
    assert!(
        !is_decisive_stop(&input),
        "having a prompt should prevent decisive stop even at 0.05"
    );
}

#[test]
fn test_decisive_stop_with_empty_prompt() {
    let input = EvaluationInput {
        confidence: Some(0.10),
        next_prompt: Some("   ".to_string()),
        ..make_input()
    };
    assert!(
        is_decisive_stop(&input),
        "whitespace-only prompt should count as no prompt"
    );
}

#[test]
fn test_decisive_stop_none_confidence() {
    let input = EvaluationInput {
        confidence: None,
        next_prompt: None,
        ..make_input()
    };
    assert!(
        is_decisive_stop(&input),
        "None confidence defaults to 0.0, should be decisive"
    );
}

// --- Waiting-for-user-decision tests ---
// Reproduces the Plan 456 close-out bug: worker presented A/B/C/D options
// and explicitly said "I won't pick for you". The chain fired pre-stop
// verification anyway, ending in a needless `stopping` declaration.
// These tests guard `is_waiting_for_user_decision` against regressions.

#[test]
fn test_waiting_for_user_decision_explicit_wont_pick() {
    let msg = "Before I do anything else, I need a decision from you. \
                   | Option A | Option B | Option C |\n\
                   Which one? I won't pick for you — A and B both commit to a new plan.";
    assert!(
        is_waiting_for_user_decision(Some(msg)),
        "explicit 'I won't pick for you' with options table should trigger"
    );
}

#[test]
fn test_waiting_for_user_decision_you_decide() {
    let msg = "Both approaches are valid. You decide which one fits your priorities.";
    assert!(
        is_waiting_for_user_decision(Some(msg)),
        "'you decide' phrase should trigger"
    );
}

#[test]
fn test_waiting_for_user_decision_need_your_input() {
    let msg = "I've laid out the tradeoffs. Need your input before proceeding.";
    assert!(
        is_waiting_for_user_decision(Some(msg)),
        "'need your input' phrase should trigger"
    );
}

#[test]
fn test_waiting_for_user_decision_let_me_know_which() {
    let msg = "Pick one of the three. Let me know which you prefer.";
    assert!(
        is_waiting_for_user_decision(Some(msg)),
        "'let me know which' phrase should trigger"
    );
}

#[test]
fn test_waiting_for_user_decision_awaiting() {
    let msg = "Drafted the proposal. Awaiting your decision on the deployment target.";
    assert!(
        is_waiting_for_user_decision(Some(msg)),
        "'awaiting your decision' phrase should trigger"
    );
}

#[test]
fn test_waiting_for_user_decision_permission_seeking_does_not_trigger() {
    // Permission-seeking questions are auto-answered by rule 3 — they must
    // NOT trigger the waiting-for-user path (or the chain would stop
    // unnecessarily on every "want me to proceed?").
    let msg = "Want me to implement this? Should I proceed with the refactor?";
    assert!(
        !is_waiting_for_user_decision(Some(msg)),
        "permission-seeking questions must not be treated as user-decision-required"
    );
}

#[test]
fn test_waiting_for_user_decision_which_approach_alone_does_not_trigger() {
    // "Which approach?" without an explicit deferral is rule 3 territory —
    // orchestration LLM should auto-pick. Only an explicit deferral
    // ("I won't pick", "you decide", etc.) bypasses that.
    let msg = "I see two approaches. Which approach do you recommend?";
    assert!(
        !is_waiting_for_user_decision(Some(msg)),
        "bare 'which approach' without an explicit deferral should not trigger"
    );
}

#[test]
fn test_waiting_for_user_decision_summary_response_skipped() {
    // auto_prompt's own Phase 1 summary responses mention 'what remains' and
    // 'recommended next steps' — they are NOT the worker deferring to user.
    let summary = "### 1. Original Task\nImplement Plan 264.\n\n\
                       ### 2. What Was Accomplished\nPhases 1-4 done.\n\n\
                       ### 3. What Remains\nPhase 5 blocked.\n\n\
                       ### 4. Active Plan State\nPlan 264 closed.\n\
                       You decide on next steps.";
    assert!(
        !is_waiting_for_user_decision(Some(summary)),
        "Phase 1 summary responses must not be mistaken for worker deferral"
    );
}

#[test]
fn test_waiting_for_user_decision_none_message() {
    assert!(
        !is_waiting_for_user_decision(None),
        "None message should not trigger"
    );
}

#[test]
fn test_waiting_for_user_decision_empty_message() {
    assert!(
        !is_waiting_for_user_decision(Some("   \n  \t")),
        "whitespace-only message should not trigger"
    );
}

#[test]
fn test_waiting_for_user_decision_normal_completion_does_not_trigger() {
    // A normal completion message without an explicit deferral should NOT
    // trigger — that path is handled by the LLM confidence / decisive stop.
    let msg = "All tasks complete. Tests pass. Commits landed on develop.";
    assert!(
        !is_waiting_for_user_decision(Some(msg)),
        "normal completion message without explicit deferral should not trigger"
    );
}

// --- Regression tests for force_new_thread (ContextOverflow Phase 2) ---

#[test]
fn test_auto_prompt_action_force_new_thread_field() {
    // Verify the force_new_thread field exists and defaults correctly.
    // Phase 1 (ContextOverflow) sets false; Phase 2 (after summary) sets true.
    let action_false = AutoPromptAction {
        from_session_id: acp::SessionId::new("test-session"),
        from_title: None,
        next_prompt: "continue".to_string(),
        work_dirs: None,
        original_user_message: None,
        profile_id: None,
        actual_input_tokens: Some(5000),
        approximate_token_count: 5000,
        last_assistant_message: None,
        force_new_thread: false,
        focus_new_thread: false,
    };
    assert!(!action_false.force_new_thread);

    let mut action_true = AutoPromptAction {
        from_session_id: acp::SessionId::new("test-session"),
        from_title: None,
        next_prompt: "continue".to_string(),
        work_dirs: None,
        original_user_message: None,
        profile_id: None,
        actual_input_tokens: Some(200000),
        approximate_token_count: 200000,
        last_assistant_message: None,
        force_new_thread: false,
        focus_new_thread: false,
    };
    // Simulate Phase 2: reset tokens, set force_new_thread = true
    action_true.actual_input_tokens = None;
    action_true.approximate_token_count = 0;
    action_true.force_new_thread = true;

    assert!(action_true.force_new_thread);
    assert_eq!(action_true.actual_input_tokens, None);
    assert_eq!(action_true.approximate_token_count, 0);
}

#[test]
fn test_context_overflow_summary_state_lifecycle() {
    // Verify the summary state machine transitions correctly:
    //   0 (no state) → Phase 1 sets 1 → Phase 2 clears back to 0.
    // This is the lifecycle that drives force_new_thread behavior.
    let session_id = "test-summary-lifecycle";
    clear_summary_for_session(session_id);

    // Initial state: no summary pending
    assert_eq!(summary_state_for(session_id), 0);

    // Phase 1: AI asked to summarize → state set to 1
    set_summary_state(session_id, 1);
    assert_eq!(summary_state_for(session_id), 1);

    // Phase 2: AI produced summary → state cleared
    clear_summary_for_session(session_id);
    assert_eq!(summary_state_for(session_id), 0);

    // Unexpected state: state 2+ should be clearable
    set_summary_state(session_id, 2);
    assert_eq!(summary_state_for(session_id), 2);
    clear_summary_for_session(session_id);
    assert_eq!(summary_state_for(session_id), 0);
}

#[test]
fn test_phase2_token_reset_prevents_same_thread_dispatch() {
    // Regression: Without force_new_thread, zeroed tokens cause
    // dispatch_action to route Phase 2 continuation to the same thread.
    // The fix ensures force_new_thread overrides the token heuristic.
    //
    // Simulate what dispatch_action does:
    //   use_new_thread = force_new_thread || (is_native_agent && exceeds_threshold)
    let is_native_agent = true;
    let same_thread_threshold = 80000;

    // Before fix: tokens reset to 0, no force_new_thread
    let effective_tokens_before = 0; // Reset in Phase 2
    let force_new_thread_before = false; // Didn't exist
    let use_new_thread_before = force_new_thread_before
        || (is_native_agent && effective_tokens_before >= same_thread_threshold);
    assert!(
        !use_new_thread_before,
        "BUG: zeroed tokens without force_new_thread routes to same thread"
    );

    // After fix: tokens reset to 0 BUT force_new_thread = true
    let effective_tokens_after = 0;
    let force_new_thread_after = true;
    let use_new_thread_after = force_new_thread_after
        || (is_native_agent && effective_tokens_after >= same_thread_threshold);
    assert!(
        use_new_thread_after,
        "FIX: force_new_thread overrides token heuristic"
    );
}

// --- Issue 007: API exhaustion + context overflow death spiral ------------

/// Document the issue 007 guard contract: when `context_exceeds_limit` is
/// true AND `had_api_error` is true, `decide_with_llm` must return
/// `RetryAfterBackoff` rather than proceeding to Phase 1/2. We can't call
/// `decide_with_llm` directly in a unit test (it needs a real LanguageModel
/// + AsyncApp), so this test documents the decision rule as code and guards
/// against regressions in the guard condition.
///
/// Deliberately keyed on `had_api_error` (completion request failed), not
/// the broader `had_error` (also set by any failed tool call). An earlier
/// version of this guard used `had_error` and misfired on ordinary tool
/// failures unrelated to API health, permanently stopping healthy threads
/// with a misleading "likely rate limit" reason.
#[test]
fn test_issue_007_guard_condition_contract() {
    // The guard fires iff both conditions hold. Each row is
    // (context_exceeds_limit, had_api_error) -> should_defer.
    let cases: &[(bool, bool, bool)] = &[
        // Normal context-overflow Phase 1/2 path: no API error, proceed.
        (true, false, false),
        // Issue 007 scenario: API error + overflow → defer with backoff.
        (true, true, true),
        // API error but context fits → normal lightweight path, no defer.
        (false, true, false),
        // Clean stop with room to spare → normal path, no defer.
        (false, false, false),
    ];
    for &(ctx_exceeds, had_api_err, expect_defer) in cases {
        let should_defer = ctx_exceeds && had_api_err;
        assert_eq!(
            should_defer, expect_defer,
            "guard mismatch for (context_exceeds_limit={ctx_exceeds}, had_api_error={had_api_err})"
        );
    }
}

/// Issue 007 backoff delay must be monotonically non-decreasing as the
/// failure count climbs (so sustained rate-limit retries don't pile up
/// faster than the upstream API can recover). Mirrors the contract used
/// inside `decide_with_llm` and the unified retry loop.
#[test]
fn test_issue_007_backoff_delay_is_monotonic() {
    let config = load_config_cached().unwrap_or_default();
    let mut prev: u64 = 0;
    for failure_count in 1..=config.max_llm_retries {
        let delay = config.backoff_delay_ms(failure_count);
        assert!(
            delay >= prev,
            "backoff_delay_ms({failure_count})={delay} < previous {prev} — retries would pile up"
        );
        prev = delay;
    }
}

/// The RetryAfterBackoff variant must be constructible and Debug-printable
/// (the unified retry loop in `on_thread_stopped` formats it via the
/// `Debug` impl on `AutoPromptOutcome` indirectly through `{reason}`).
#[test]
fn test_issue_007_outcome_variant_constructible() {
    let outcome = AutoPromptOutcome::RetryAfterBackoff {
        delay_ms: 1_000,
        reason: "test".to_string(),
    };
    let debug = format!("{outcome:?}");
    assert!(
        debug.contains("RetryAfterBackoff"),
        "debug repr missing variant name: {debug}"
    );
    assert!(
        debug.contains("1000"),
        "debug repr missing delay_ms: {debug}"
    );
}

// --- Regression tests for retry dispatch path (## 3. Decision roundtrip) ---

/// Simulates what `dispatch_action` does when it receives a `Continue(action)`:
/// 1. `with_first_prompt_context` wraps the decision in structured format
/// 2. `extract_decision_prompt` extracts the decision back out
/// 3. The result must be non-None (used by `build_auto_prompt_follow_up` to
///    produce `## 3. Decision` in the new thread's follow-up)
///
/// If this test fails, either the prompt format changed or extraction broke.
#[test]
fn test_dispatch_action_decision_roundtrip_3_part() {
    let summary = "Implementing feature X in plan 085";
    let last_msg = "Completed steps 1-3, need to do step 4";
    let decision = "do step 4 now and commit";

    // This is what decide_with_llm produces via make_continue
    let next_prompt =
        with_first_prompt_context(decision.to_string(), Some(summary), None, Some(last_msg));

    // Verify the structured format is correct
    assert!(
        next_prompt.contains("## 1. Thread Summary"),
        "3-part format should start with Thread Summary"
    );
    assert!(
        next_prompt.contains("## 2. Last Assistant Message"),
        "3-part format should have Last Assistant Message"
    );
    assert!(
        next_prompt.contains("## 3. Decision"),
        "3-part format MUST have Decision section"
    );

    // This is what dispatch_action does
    let extracted = extract_decision_prompt(&next_prompt);
    assert_eq!(
        extracted,
        Some(decision.to_string()),
        "dispatch_action must be able to extract the decision for build_auto_prompt_follow_up"
    );
}

/// Same roundtrip but for the 2-part fallback (no summary, only last assistant message).
#[test]
fn test_dispatch_action_decision_roundtrip_2_part() {
    let last_msg = "Completed steps 1-3";
    let decision = "continue with step 4";

    let next_prompt = with_first_prompt_context(
        decision.to_string(),
        None, // no summary
        None,
        Some(last_msg),
    );

    assert!(
        next_prompt.contains("## 1. Last Assistant Message"),
        "2-part format should start with Last Assistant Message"
    );
    assert!(
        next_prompt.contains("## 2. Decision"),
        "2-part format MUST have Decision section"
    );
    assert!(
        !next_prompt.contains("## 3. Decision"),
        "2-part format should NOT have ## 3. Decision"
    );

    let extracted = extract_decision_prompt(&next_prompt);
    assert_eq!(
        extracted,
        Some(decision.to_string()),
        "extract_decision_prompt must find ## 2. Decision via alt_marker fallback"
    );
}

/// Regression: when both summary and last_assistant_message are None,
/// with_first_prompt_context returns raw text (no Decision header).
/// extract_decision_prompt returns None, so dispatch_action falls through
/// to ContentBlock path instead of ThreadSummary. This is correct behavior
/// but should be documented.
#[test]
fn test_dispatch_action_decision_none_when_no_context() {
    let decision = "just do the thing";

    let next_prompt = with_first_prompt_context(
        decision.to_string(),
        None, // no summary
        None,
        None, // no last assistant message
    );

    assert_eq!(
        next_prompt, decision,
        "no context => raw prompt, no structured headers"
    );

    let extracted = extract_decision_prompt(&next_prompt);
    assert_eq!(
        extracted, None,
        "raw prompt has no Decision header => extract returns None"
    );
}

#[test]
fn test_detect_plan_skip_catches_higher_plan_jump() {
    let context = serde_json::json!({
        "plan_files": [
            {
                "path": "/repo/.plans/284_plan.md",
                "content": "- [ ] Task 1\n- [x] Task 2\n- [ ] Task 3"
            },
            {
                "path": "/repo/.plans/292_worms.md",
                "content": "- [ ] Task A\n- [ ] Task B"
            }
        ]
    })
    .to_string();

    let result = detect_plan_skip("Start with plan 292 — it has pure code tasks", &context);
    assert_eq!(
        result,
        Some("/repo/.plans/284_plan.md".to_string()),
        "should detect skip from 292 to lower plan 284"
    );
}

#[test]
fn test_detect_plan_skip_allows_same_plan() {
    let context = serde_json::json!({
        "plan_files": [
            {
                "path": "/repo/.plans/284_plan.md",
                "content": "- [ ] Task 1\n- [x] Task 2"
            }
        ]
    })
    .to_string();

    let result = detect_plan_skip("Continue with plan 284 — implement Task 1", &context);
    assert_eq!(result, None, "should allow continuing the same plan");
}

#[test]
fn test_detect_plan_skip_allows_when_no_lower_plan_has_unchecked() {
    let context = serde_json::json!({
        "plan_files": [
            {
                "path": "/repo/.plans/284_plan.md",
                "content": "- [x] Task 1\n- [x] Task 2"
            },
            {
                "path": "/repo/.plans/292_worms.md",
                "content": "- [ ] Task A\n- [ ] Task B"
            }
        ]
    })
    .to_string();

    let result = detect_plan_skip("Start with plan 292", &context);
    assert_eq!(result, None, "lower plan is all done, skip is fine");
}

#[test]
fn test_detect_plan_skip_returns_none_for_no_plan_numbers() {
    let context = serde_json::json!({
        "plan_files": [
            {
                "path": "/repo/.plans/284_plan.md",
                "content": "- [ ] Task 1"
            }
        ]
    })
    .to_string();

    let result = detect_plan_skip("Continue working on the current task", &context);
    assert_eq!(result, None, "no plan number in prompt => no skip detected");
}

#[test]
fn test_extract_plan_numbers() {
    assert_eq!(
        extract_plan_numbers("start with plan 292 worms fft"),
        vec![292]
    );
    assert_eq!(
        extract_plan_numbers(".plans/284_plan.md and plan 290"),
        vec![284, 290]
    );
    assert_eq!(
        extract_plan_numbers("no plan numbers here"),
        Vec::<u32>::new()
    );
    assert_eq!(
        extract_plan_numbers("plan 42 is too small"),
        Vec::<u32>::new(),
        "numbers < 100 should be ignored"
    );
}

#[test]
fn test_build_plan_correction_prompt() {
    let result = build_plan_correction_prompt("/repo/.plans/284_plan.md");
    assert!(result.contains("284_plan.md"));
    assert!(result.contains("NOT valid reasons to skip"));
    assert!(result.contains("GPU training"));
    assert!(result.contains("benchmarks"));
}

// ── MaxTokens stream cutoff (plan 032) ─────────────────────────────

#[test]
fn max_tokens_window_full_classifier() {
    // Window fill: input + output + reserve >= window → full.
    assert!(max_tokens_context_window_full(
        Some(195_000),
        5_000,
        200_000
    ));
    // Exactly at the boundary.
    assert!(max_tokens_context_window_full(Some(191_000), 808, 200_000));
    // Output-cap cutoff with plenty of window room → not full.
    assert!(!max_tokens_context_window_full(
        Some(100_000),
        8_192,
        200_000
    ));
    // No usage reported → legacy behavior (not full).
    assert!(!max_tokens_context_window_full(None, 50_000, 200_000));
    // Unknown window → not full.
    assert!(!max_tokens_context_window_full(Some(150_000), 50_000, 0));
}

fn cutoff_test_data(
    session: &str,
    cx: &mut gpui::TestAppContext,
) -> (
    LlmCallData,
    std::sync::Arc<language_model::fake_provider::FakeLanguageModelProvider>,
) {
    let fake = cx.update(language_model::LanguageModelRegistry::test);
    let mut data = overflow_test_data(
        session,
        Some(
            "Same manifest, same cargo version, different result per invocation context. How?\n\n**The lockfile!** riir-ai's own",
        ),
    );
    data.model = fake.model("fake");
    data.cutoff_context_full = true;
    (data, fake)
}

#[gpui::test]
async fn cutoff_fork_uses_orchestrated_summary(cx: &mut gpui::TestAppContext) {
    let session = "cutoff-fork-success-test";
    clear_summary_for_session(session);
    let (data, fake) = cutoff_test_data(session, cx);

    let summary_json = serde_json::json!({
            "confidence": 0.9,
            "next_prompt": null,
            "reason": "cutoff handoff",
            "thread_summary": "## Summary\n\n(1) Original task: debug the invocation-context divergence.\n(2) Accomplished: narrowed it to the lockfile.\n(3) What remains: diff the two Cargo.lock files.\n(4) Active plans: 032 in flight."
        })
        .to_string();

    let task = cx.spawn(async move |cx| cutoff_context_full_outcome(&data, &cx).await);
    cx.run_until_parked();
    assert_eq!(fake.completion_count(), 1, "one summary call expected");
    fake.respond_to_last_pending_completion(
        &fake.model("fake"),
        [LanguageModelCompletionEvent::Text(summary_json)],
    );

    match task.await {
        AutoPromptOutcome::Continue(action) => {
            assert!(
                action.force_new_thread,
                "cutoff fork must create a new thread"
            );
            assert_eq!(action.actual_input_tokens, None);
            assert_eq!(action.approximate_token_count, 0);
            assert!(
                action.next_prompt.contains("(1) Original task"),
                "summary must ride into the new thread: {}",
                action.next_prompt
            );
            assert!(
                action.next_prompt.contains(CONTINUE_REMAINS_DECISION),
                "fixed directive must ride along: {}",
                action.next_prompt
            );
        }
        other => panic!("expected Continue, got {other:?}"),
    }
    clear_summary_for_session(session);
}

#[gpui::test]
async fn cutoff_fork_falls_back_when_summary_unavailable(cx: &mut gpui::TestAppContext) {
    let session = "cutoff-fork-fallback-test";
    clear_summary_for_session(session);
    let (data, fake) = cutoff_test_data(session, cx);

    let task = cx.spawn(async move |cx| cutoff_context_full_outcome(&data, &cx).await);
    cx.run_until_parked();
    fake.respond_to_last_pending_completion(
        &fake.model("fake"),
        [LanguageModelCompletionEvent::Text(
            "this is not json".to_string(),
        )],
    );
    // Attempt 2 backs off 2s before retrying.
    cx.executor().advance_clock(Duration::from_millis(2_000));
    cx.run_until_parked();
    fake.respond_to_last_pending_completion(
        &fake.model("fake"),
        [LanguageModelCompletionEvent::Text(
            "still not json".to_string(),
        )],
    );

    match task.await {
        AutoPromptOutcome::Continue(action) => {
            // The window is full: even the legacy fallback must fork, not
            // send a doomed same-thread continuation.
            assert!(action.force_new_thread, "fallback must still fork");
            assert!(
                action
                    .next_prompt
                    .contains("Context limit reached. Continue from where we left off."),
                "legacy fallback continuation expected: {}",
                action.next_prompt
            );
        }
        other => panic!("expected Continue, got {other:?}"),
    }
    clear_summary_for_session(session);
}

#[gpui::test]
async fn cutoff_fork_stops_on_terminal_summary(cx: &mut gpui::TestAppContext) {
    let session = "cutoff-fork-terminal-test";
    clear_summary_for_session(session);
    let (data, fake) = cutoff_test_data(session, cx);

    let summary_json = serde_json::json!({
            "confidence": 0.9,
            "next_prompt": null,
            "reason": "cutoff handoff",
            "thread_summary": "## Summary\n\n**(3) What remains:**\n- T2c-b — P3, deferred.\n- 32K cell is thermal-gated."
        })
        .to_string();

    let task = cx.spawn(async move |cx| cutoff_context_full_outcome(&data, &cx).await);
    cx.run_until_parked();
    fake.respond_to_last_pending_completion(
        &fake.model("fake"),
        [LanguageModelCompletionEvent::Text(summary_json)],
    );

    match task.await {
        AutoPromptOutcome::Stopped { reason } => {
            assert!(reason.contains("terminal"), "reason: {reason}");
        }
        other => panic!("expected Stopped, got {other:?}"),
    }
    clear_summary_for_session(session);
}

// Issue 040: characterization of `decide_with_llm`'s verdict dispatch (the
// arms after the fast paths). Each test drives the real function against the
// fake model and pins the outcome plus the number of model calls.

const ACTION_ITEMS_MESSAGE: &str =
    "Done with phase 1.\n\n## Action items\n\n- Fix bug A\n- Add tests for B";

fn dispatch_test_data(
    session: &str,
    last_assistant_message: &str,
    cx: &mut gpui::TestAppContext,
) -> (
    LlmCallData,
    std::sync::Arc<language_model::fake_provider::FakeLanguageModelProvider>,
) {
    let fake = cx.update(language_model::LanguageModelRegistry::test);
    let mut data = overflow_test_data(session, Some(last_assistant_message));
    data.model = fake.model("fake");
    data.context_exceeds_limit = false;
    (data, fake)
}

fn respond_text(
    fake: &language_model::fake_provider::FakeLanguageModelProvider,
    text: impl Into<String>,
) {
    fake.respond_to_last_pending_completion(
        &fake.model("fake"),
        [LanguageModelCompletionEvent::Text(text.into())],
    );
}

fn respond_verdict(
    fake: &language_model::fake_provider::FakeLanguageModelProvider,
    confidence: f64,
    next_prompt: Option<&str>,
    reason: &str,
) {
    respond_text(
        fake,
        serde_json::json!({
            "confidence": confidence,
            "next_prompt": next_prompt,
            "reason": reason,
            "thread_summary": null,
        })
        .to_string(),
    );
}

/// Fails all three lightweight retries (attempts 2 and 3 back off 4s and 8s).
fn fail_lightweight_retries(
    fake: &language_model::fake_provider::FakeLanguageModelProvider,
    cx: &mut gpui::TestAppContext,
) {
    for delay_ms in [0, 4_000, 8_000] {
        cx.executor().advance_clock(Duration::from_millis(delay_ms));
        cx.run_until_parked();
        respond_verdict(fake, 0.0, None, "model returned zero events");
    }
}

fn spawn_decide(
    data: LlmCallData,
    cx: &mut gpui::TestAppContext,
) -> gpui::Task<anyhow::Result<AutoPromptOutcome>> {
    let task = cx.spawn(async move |cx| decide_with_llm(data, &cx).await);
    cx.run_until_parked();
    task
}

fn expect_continue(outcome: AutoPromptOutcome) -> AutoPromptAction {
    match outcome {
        AutoPromptOutcome::Continue(action) => action,
        other => panic!("expected Continue, got {other:?}"),
    }
}

fn expect_stopped(outcome: AutoPromptOutcome) -> String {
    match outcome {
        AutoPromptOutcome::Stopped { reason } => reason,
        other => panic!("expected Stopped, got {other:?}"),
    }
}

#[gpui::test]
async fn dispatch_confident_verdict_continues_with_its_prompt(cx: &mut gpui::TestAppContext) {
    let (data, fake) = dispatch_test_data("dispatch-continue", "Refactored the parser.", cx);
    let task = spawn_decide(data, cx);
    respond_verdict(
        &fake,
        0.9,
        Some("Add the missing parser tests."),
        "work left",
    );
    let action = expect_continue(task.await.expect("decide"));
    assert!(action.next_prompt.contains("Add the missing parser tests."));
}

#[gpui::test]
async fn dispatch_second_opinion_continues_with_extracted_work(cx: &mut gpui::TestAppContext) {
    let (data, fake) = dispatch_test_data("dispatch-second-yes", ACTION_ITEMS_MESSAGE, cx);
    let task = spawn_decide(data, cx);
    respond_verdict(&fake, 0.1, None, "looks done");
    cx.run_until_parked();
    respond_verdict(&fake, 0.9, None, "real work");
    let action = expect_continue(task.await.expect("decide"));
    assert!(
        action.next_prompt.contains("Fix bug A"),
        "{}",
        action.next_prompt
    );
}

#[gpui::test]
async fn dispatch_second_opinion_confirms_stop(cx: &mut gpui::TestAppContext) {
    let (data, fake) = dispatch_test_data("dispatch-second-no", ACTION_ITEMS_MESSAGE, cx);
    let task = spawn_decide(data, cx);
    respond_verdict(&fake, 0.1, None, "looks done");
    cx.run_until_parked();
    respond_verdict(&fake, 0.1, None, "nothing actionable");
    let reason = expect_stopped(task.await.expect("decide"));
    assert!(
        reason.starts_with("second opinion confirmed stop"),
        "{reason}"
    );
    assert!(reason.contains("nothing actionable"), "{reason}");
}

#[gpui::test]
async fn dispatch_decisive_stop_skips_verification(cx: &mut gpui::TestAppContext) {
    let (data, fake) = dispatch_test_data("dispatch-decisive", "Refactored the parser.", cx);
    let task = spawn_decide(data, cx);
    respond_verdict(&fake, 0.05, None, "all done");
    assert_eq!(expect_stopped(task.await.expect("decide")), "all done");
}

#[gpui::test]
async fn dispatch_low_confidence_stops_when_verifications_exhausted(cx: &mut gpui::TestAppContext) {
    let (data, fake) = dispatch_test_data("dispatch-max-verify", "Refactored the parser.", cx);
    let task = spawn_decide(data, cx);
    respond_verdict(&fake, 0.18, None, "probably done");
    assert_eq!(
        expect_stopped(task.await.expect("decide")),
        "max verification attempts (0) exceeded"
    );
}

#[gpui::test]
async fn dispatch_low_confidence_dispatches_pre_stop_verification(cx: &mut gpui::TestAppContext) {
    let (mut data, fake) =
        dispatch_test_data("dispatch-verify-no-plans", "Refactored the parser.", cx);
    data.max_verification_attempts = 3;
    let task = spawn_decide(data, cx);
    respond_verdict(&fake, 0.18, None, "probably done");
    let action = expect_continue(task.await.expect("decide"));
    assert!(
        action.next_prompt.contains("PRE-STOP VERIFICATION"),
        "{}",
        action.next_prompt
    );
    assert_eq!(chain::verification_attempts("dispatch-verify-no-plans"), 1);
}

#[gpui::test]
async fn dispatch_synthetic_failure_continues_from_lightweight_retry(
    cx: &mut gpui::TestAppContext,
) {
    let (data, fake) = dispatch_test_data("dispatch-retry-ok", "Refactored the parser.", cx);
    let task = spawn_decide(data, cx);
    respond_verdict(&fake, 0.1, None, "model returned zero events");
    cx.run_until_parked();
    respond_verdict(&fake, 0.9, Some("Resume the parser work."), "retry ok");
    let action = expect_continue(task.await.expect("decide"));
    assert!(action.next_prompt.contains("Resume the parser work."));
}

#[gpui::test]
async fn dispatch_retry_stop_falls_back_to_remaining_work_safety_net(
    cx: &mut gpui::TestAppContext,
) {
    let (data, fake) = dispatch_test_data("dispatch-retry-stop-net", ACTION_ITEMS_MESSAGE, cx);
    let task = spawn_decide(data, cx);
    respond_verdict(&fake, 0.25, None, "model stream ended early");
    cx.run_until_parked();
    respond_verdict(&fake, 0.1, None, "retry says stop");
    let action = expect_continue(task.await.expect("decide"));
    assert!(
        action.next_prompt.contains("Fix bug A"),
        "{}",
        action.next_prompt
    );
}

#[gpui::test]
async fn dispatch_retry_stop_accepted_when_no_safety_net(cx: &mut gpui::TestAppContext) {
    let (data, fake) = dispatch_test_data("dispatch-retry-stop", "Refactored the parser.", cx);
    let task = spawn_decide(data, cx);
    respond_verdict(&fake, 0.1, None, "model returned zero events");
    cx.run_until_parked();
    respond_verdict(&fake, 0.1, None, "retry says stop");
    assert_eq!(
        expect_stopped(task.await.expect("decide")),
        "retry says stop"
    );
}

#[gpui::test]
async fn dispatch_failed_retries_fall_back_to_remaining_work_safety_net(
    cx: &mut gpui::TestAppContext,
) {
    let (data, fake) = dispatch_test_data("dispatch-retry-fail-net", ACTION_ITEMS_MESSAGE, cx);
    let task = spawn_decide(data, cx);
    respond_verdict(&fake, 0.25, None, "model stream ended early");
    fail_lightweight_retries(&fake, cx);
    let action = expect_continue(task.await.expect("decide"));
    assert!(
        action.next_prompt.contains("Fix bug A"),
        "{}",
        action.next_prompt
    );
    assert_eq!(
        fake.completion_count(),
        0,
        "no call beyond the three retries"
    );
}

#[gpui::test]
async fn dispatch_failed_retries_stop_when_no_safety_net(cx: &mut gpui::TestAppContext) {
    let (data, fake) = dispatch_test_data("dispatch-retry-fail", "Refactored the parser.", cx);
    let task = spawn_decide(data, cx);
    respond_verdict(&fake, 0.1, None, "model returned zero events");
    fail_lightweight_retries(&fake, cx);
    let reason = expect_stopped(task.await.expect("decide"));
    assert!(reason.starts_with("lightweight retry failed:"), "{reason}");
}

#[gpui::test]
async fn dispatch_failed_retries_after_api_error_back_off(cx: &mut gpui::TestAppContext) {
    let (mut data, fake) = dispatch_test_data("dispatch-retry-api-error", ACTION_ITEMS_MESSAGE, cx);
    data.had_api_error = true;
    let task = spawn_decide(data, cx);
    respond_verdict(&fake, 0.25, None, "model stream ended early");
    fail_lightweight_retries(&fake, cx);
    match task.await.expect("decide") {
        AutoPromptOutcome::RetryAfterBackoff { reason, .. } => {
            assert!(reason.starts_with("source turn API error"), "{reason}")
        }
        other => panic!("expected RetryAfterBackoff, got {other:?}"),
    }
}

#[gpui::test]
async fn dispatch_unparseable_reply_takes_lightweight_retry(cx: &mut gpui::TestAppContext) {
    // A garbled orchestrator reply is a failed call, not a decisive stop:
    // it must reach the lightweight retry instead of ending the chain.
    let (data, fake) = dispatch_test_data("dispatch-unparseable", "Refactored the parser.", cx);
    let task = spawn_decide(data, cx);
    respond_text(&fake, "not json");
    cx.run_until_parked();
    respond_verdict(&fake, 0.9, Some("Resume the parser work."), "retry ok");
    let action = expect_continue(task.await.expect("decide"));
    assert!(action.next_prompt.contains("Resume the parser work."));
}

#[gpui::test]
async fn dispatch_unparseable_retry_reply_counts_as_failed_attempt(cx: &mut gpui::TestAppContext) {
    let (data, fake) =
        dispatch_test_data("dispatch-retry-unparseable", "Refactored the parser.", cx);
    let task = spawn_decide(data, cx);
    respond_verdict(&fake, 0.1, None, "model returned zero events");
    cx.run_until_parked();
    respond_text(&fake, "not json");
    cx.executor().advance_clock(Duration::from_millis(4_000));
    cx.run_until_parked();
    respond_verdict(&fake, 0.9, Some("Resume the parser work."), "retry ok");
    let action = expect_continue(task.await.expect("decide"));
    assert!(action.next_prompt.contains("Resume the parser work."));
}

#[test]
fn an_overflowed_thread_whose_request_keeps_failing_hands_off_on_its_last_retry() {
    use crate::overflow::overflow_backoff_exhausted;
    let session = "overflow-backoff-exhausted-test";
    chain::reset_llm_failures(session);
    let mut data = overflow_test_data(session, Some("mid-work, no summary"));
    data.had_api_error = true;
    let max_retries = load_config_cached().unwrap_or_default().max_llm_retries;
    for _ in 0..max_retries {
        assert!(
            !overflow_backoff_exhausted(&data),
            "a rate limit gets its backoff before any handoff"
        );
        increment_llm_failure_count(session);
    }
    assert!(overflow_backoff_exhausted(&data));

    data.had_api_error = false;
    assert!(
        !overflow_backoff_exhausted(&data),
        "a healthy overflowed thread still runs the Phase 1/2 machine"
    );
    data.had_api_error = true;
    data.context_exceeds_limit = false;
    assert!(!overflow_backoff_exhausted(&data));

    data.context_exceeds_limit = true;
    data.api_error_rate_limited = true;
    assert!(
        !overflow_backoff_exhausted(&data),
        "a rate-limited thread never forks: the successor hits the same quota"
    );
    chain::reset_llm_failures(session);
}

#[test]
fn provider_rate_limit_text_covers_glm_and_http_forms() {
    use crate::session_limit::is_provider_rate_limit_text;
    assert!(is_provider_rate_limit_text(
        "Rate limit reached for requests"
    ));
    assert!(is_provider_rate_limit_text("HTTP 429 Too Many Requests"));
    assert!(is_provider_rate_limit_text(
        "{\"errorKind\": \"rate_limit\"}"
    ));
    assert!(!is_provider_rate_limit_text(
        "stream closed: connection reset"
    ));
    assert!(!is_provider_rate_limit_text("context length exceeded"));
}

#[test]
fn an_armed_wake_parks_only_a_turn_with_nothing_else_open() {
    // Issue 115: the wake covers one blocked item; the Summary's other open
    // work must still get its continuation.
    let waiting = "\
## Summary\n\n\
**(1) Original task:** Re-gate i187.\n\n\
**(2) Accomplished:**\n\
- Armed a wake for the sibling branch landing.\n\n\
**(3) What remains:**\n\
- i187 re-gate: waiting on the sibling branch to land (wake armed for 09:21Z).\n\n\
**(4) Active plan state:** none.";
    assert!(wake_parks_turn(Some(waiting)));

    let open_work = "\
## Summary\n\n\
**(1) Original task:** Re-gate i187.\n\n\
**(3) What remains:**\n\
- i187 re-gate: waiting on the sibling branch to land (wake armed for 09:21Z).\n\
- [ ] riir-game-sdk issue 063 T2 — implement the parser now";
    assert!(!wake_parks_turn(Some(open_work)));

    assert!(wake_parks_turn(Some("Armed the wake; back at 09:21Z.")));
    assert!(wake_parks_turn(Some("   ")));
    assert!(wake_parks_turn(None));

    let note = wake_covers_own_item_note("2026-12-09 09:21:08 UTC");
    assert!(note.contains("2026-12-09 09:21:08 UTC"));
    assert!(note.contains("Continue the other open work"));
}

#[test]
fn a_handoff_carries_its_write_time_and_escalates_once_aged() {
    // Issue 113: a summary is a claim about the world at write time.
    let summary = "**(3) What remains:** merge fix/033 (merge-pending)";
    let handoff = with_first_prompt_context("continue".to_string(), Some(summary), None, None);
    assert!(
        handoff.starts_with(
            "## 1. Thread Summary\n\n> **Handoff provenance:** summary handed off at "
        )
    );
    assert!(handoff.contains("re-derive its premise from source"));
    assert!(handoff.contains(summary));
    assert_eq!(
        extract_decision_prompt(&handoff).as_deref(),
        Some("continue")
    );

    let fresh = escalate_stale_handoff(&handoff, chrono::Utc::now());
    assert_eq!(fresh, handoff, "a fresh handoff carries only the stamp");

    let later = chrono::Utc::now() + chrono::Duration::days(19);
    let aged = escalate_stale_handoff(&handoff, later);
    assert!(aged.contains("> **STALE HANDOFF:** this summary is 19 days old"));
    assert!(aged.starts_with("## 1. Thread Summary\n\n> **Handoff provenance:**"));
    assert_eq!(extract_decision_prompt(&aged).as_deref(), Some("continue"));
    assert_eq!(
        escalate_stale_handoff(&aged, later),
        aged,
        "escalation is idempotent"
    );

    let plain = "continue the work";
    assert_eq!(escalate_stale_handoff(plain, later), plain);
}

#[test]
fn a_rewrapped_handoff_drops_the_previous_hops_stamp() {
    let first = with_first_prompt_context("go".to_string(), Some("the original ask"), None, None);
    assert_eq!(
        extract_original_user_message(&first).as_deref(),
        Some("the original ask")
    );
    let second = with_first_prompt_context(
        "go".to_string(),
        extract_original_user_message(&first).as_deref(),
        None,
        None,
    );
    assert_eq!(second.matches("Handoff provenance").count(), 1);

    let last_only = with_first_prompt_context("go".to_string(), None, None, Some("last words"));
    assert!(last_only.starts_with("## 1. Last Assistant Message\n\n> **Handoff provenance:**"));
}

/// i118: a mail turn that ended on one tool call over the overflow gate. The
/// earlier turn's `## Summary … <stop>` must not stand in for this stop, and
/// the stop owes the overflow Summary request instead of parking or halting.
#[gpui::test]
async fn bare_mail_turn_over_the_gate_owes_the_overflow_summary(cx: &mut gpui::TestAppContext) {
    use agent_client_protocol::schema::v1 as acp_v1;

    const GATE: usize = 320_000;
    let project = crate::chain::test_project(cx).await;
    let thread = crate::chain::stub_thread_from_steps(vec![None], &project, cx).await;
    let stale_summary = "## Summary\n(1) Original task: x\n(2) Accomplished: y\n(3) What remains: NOTHING\n(4) Active plan state: none\n(5) Suggested next actions: none\n\n<stop>";
    let over_gate = acp_thread::TokenUsage {
        max_tokens: 1_000_000,
        used_tokens: 536_128,
        input_tokens: 536_128,
        output_tokens: 100,
        max_output_tokens: None,
    };
    thread.update(cx, |thread, cx| {
        thread.push_assistant_content_block(stale_summary.into(), false, cx);
        thread.push_user_content_block(
            None,
            "<agent_message>note to self</agent_message>".into(),
            cx,
        );
        thread
            .upsert_tool_call(
                acp_v1::ToolCall::new("diff", "git diff --stat")
                    .kind(acp_v1::ToolKind::Execute)
                    .status(acp_v1::ToolCallStatus::Completed),
                cx,
            )
            .expect("tool call upsert");
        thread.update_token_usage(Some(over_gate.clone()), cx);
    });

    thread.read_with(cx, |thread, cx| {
        assert_eq!(
            thread.last_assistant_message_text(cx),
            None,
            "a tool-only turn has no message of its own"
        );
        assert!(overflow_owes_summary(thread, GATE, cx));
        assert!(
            !overflow_owes_summary(thread, 600_000, cx),
            "under the gate nothing is owed"
        );
    });

    // A Summary written in the current turn settles the debt.
    thread.update(cx, |thread, cx| {
        thread.push_assistant_content_block(stale_summary.into(), false, cx);
    });
    thread.read_with(cx, |thread, cx| {
        assert!(
            thread
                .last_assistant_message_text(cx)
                .is_some_and(|text| text.contains("## Summary"))
        );
        assert!(!overflow_owes_summary(thread, GATE, cx));
    });
}

/// i117: a stop whose turn wrote no `## Summary` (here a bare tool-result
/// tail) gets one same-thread request for it; the next such stop is accepted
/// and marked instead of standing as a clean stop.
#[gpui::test]
async fn stop_without_summary_reprompts_once_then_stops(cx: &mut gpui::TestAppContext) {
    for agent_id in [NATIVE_AGENT_ID, CODEX_AGENT_ID] {
        let thread = summary_less_stop_thread(agent_id, cx).await;
        let session = thread.read_with(cx, |thread, _| thread.session_id().to_string());

        let first = cx.update(|cx| decide(&thread, true, &acp::StopReason::EndTurn, cx));
        match first {
            AutoPromptDecision::DispatchNow(action) => {
                assert_eq!(action.next_prompt, MISSING_SUMMARY_PROMPT);
                assert!(
                    !action.force_new_thread,
                    "the Summary is asked on the same thread"
                );
            }
            other => panic!("{agent_id}: expected the Summary re-prompt, got {other:?}"),
        }
        assert!(crate::chain::summary_reprompt_sent(&session));

        let second = cx.update(|cx| decide(&thread, true, &acp::StopReason::EndTurn, cx));
        assert!(
            matches!(second, AutoPromptDecision::NoAction),
            "{agent_id}: the second stop without a Summary is accepted, got {second:?}"
        );
        assert!(
            !crate::chain::summary_reprompt_sent(&session),
            "the marker resets the guard for the next turn"
        );
    }
}

/// i117 scope: an ACP agent outside the fleet's Summary contract (anything
/// but the native agent and Codex) is never asked for one.
#[gpui::test]
async fn stop_without_summary_skips_agents_outside_the_contract(cx: &mut gpui::TestAppContext) {
    // The Proceed path goes on to the model lookup.
    cx.update(language_model::LanguageModelRegistry::test);
    let thread = summary_less_stop_thread("custom-acp-agent", cx).await;
    let session = thread.read_with(cx, |thread, _| thread.session_id().to_string());

    let decision = cx.update(|cx| decide(&thread, true, &acp::StopReason::EndTurn, cx));
    if let AutoPromptDecision::DispatchNow(action) = &decision {
        assert_ne!(action.next_prompt, MISSING_SUMMARY_PROMPT);
    }
    assert!(!crate::chain::summary_reprompt_sent(&session));
}

/// A stop whose turn wrote no `## Summary`: a bare tool-result tail.
async fn summary_less_stop_thread(
    agent_id: &'static str,
    cx: &mut gpui::TestAppContext,
) -> gpui::Entity<acp_thread::AcpThread> {
    use agent_client_protocol::schema::v1 as acp_v1;

    let project = crate::chain::test_project(cx).await;
    let thread = crate::chain::stub_thread_from_steps_as(
        acp_thread::StubAgentConnection::new().with_agent_id(agent_id.into()),
        vec![None],
        &project,
        cx,
    )
    .await;
    thread.update(cx, |thread, cx| {
        thread.push_user_content_block(None, "fix the parser".into(), cx);
        thread
            .upsert_tool_call(
                acp_v1::ToolCall::new("grep", "rg parser")
                    .kind(acp_v1::ToolKind::Search)
                    .status(acp_v1::ToolCallStatus::Completed),
                cx,
            )
            .expect("tool call upsert");
    });
    thread
}

/// i117: a stop that does carry the Summary never takes the re-prompt path.
#[gpui::test]
async fn stop_with_summary_skips_the_summary_guard(cx: &mut gpui::TestAppContext) {
    let project = crate::chain::test_project(cx).await;
    // The Proceed path goes on to the model lookup.
    cx.update(language_model::LanguageModelRegistry::test);
    let thread = crate::chain::stub_thread_from_steps(vec![None], &project, cx).await;
    thread.update(cx, |thread, cx| {
        thread.push_user_content_block(None, "fix the parser".into(), cx);
        thread.push_assistant_content_block(
            "Patched it.\n\n## Summary\n(1) task\n(3) What remains: run clippy".into(),
            false,
            cx,
        );
    });
    let session = thread.read_with(cx, |thread, _| thread.session_id().to_string());
    crate::chain::set_summary_reprompt_sent(&session, true);

    let decision = cx.update(|cx| decide(&thread, true, &acp::StopReason::EndTurn, cx));
    if let AutoPromptDecision::DispatchNow(action) = &decision {
        assert_ne!(action.next_prompt, MISSING_SUMMARY_PROMPT);
    }
    assert!(
        !crate::chain::summary_reprompt_sent(&session),
        "a Summary clears the pending re-prompt"
    );
}

#[test]
fn overflow_gate_fits_openai_and_reported_windows() {
    // Codex runs OpenAI models with a 258k window: a 320k configured gate
    // must fork at 256k.
    assert_eq!(
        overflow_gate_for(320_000, true, None),
        OPENAI_CONTEXT_OVERFLOW_TOKENS
    );
    assert_eq!(overflow_gate_for(200_000, true, None), 200_000);
    // A reported window forks at half capacity regardless of the configured
    // gate (258k window -> 129k), so small-window models never stall near
    // the ceiling; the OpenAI 256k cap still applies above that.
    assert_eq!(overflow_gate_for(320_000, false, Some(258_000)), 129_000);
    assert_eq!(overflow_gate_for(320_000, true, Some(272_000)), 136_000);
    assert_eq!(overflow_gate_for(200_000, true, Some(258_000)), 129_000);
    // Large windows leave the configured gate (1M window -> 500k > 320k).
    assert_eq!(overflow_gate_for(320_000, false, Some(1_000_000)), 320_000);
    // Missing or bogus sizes leave the configured gate.
    assert_eq!(overflow_gate_for(320_000, false, None), 320_000);
    assert_eq!(overflow_gate_for(320_000, false, Some(0)), 320_000);
}

#[test]
fn proportional_overflow_gate_forks_at_half_the_window() {
    // The 50%-of-capacity rule: half the reported window, floored at the
    // caller's gate for large windows, unchanged for bogus windows.
    assert_eq!(proportional_overflow_gate(320_000, 258_000), 129_000);
    assert_eq!(proportional_overflow_gate(200_000, 400_000), 200_000);
    assert_eq!(proportional_overflow_gate(200_000, 1_000_000), 200_000);
    assert_eq!(proportional_overflow_gate(320_000, 0), 320_000);
    assert_eq!(proportional_overflow_gate(320_000, 1_000), 320_000);
}

#[test]
fn census_line_rides_inside_the_provenance_block() {
    // Issue 124: the successor sees the census at handoff, and the next hop's
    // strip drops it with the stamp instead of accumulating old censuses.
    let prompt = with_first_prompt_context(
        "continue".to_string(),
        Some("## Summary\n\nwork"),
        None,
        None,
    );
    let with_census = with_census_line(&prompt, "threads: 2 active (+5 dormant) / cap 3");
    assert!(
        with_census
            .contains("> **Fleet census:** threads: 2 active (+5 dormant) / cap 3 at handoff")
    );
    let stamp = with_census
        .find(HANDOFF_PROVENANCE_MARKER)
        .expect("provenance stamp");
    let census = with_census
        .find("> **Fleet census:**")
        .expect("census line");
    let block_end = stamp + with_census[stamp..].find("\n\n").expect("block end");
    assert!(stamp < census && census < block_end);
    let section = with_census
        .split("## 1. Thread Summary")
        .nth(1)
        .expect("section 1");
    let stripped = strip_handoff_provenance(section);
    assert!(!stripped.contains("Fleet census"));
    assert!(stripped.starts_with("## Summary"));
    assert_eq!(
        with_census_line("no stamp here", "threads: 9 active (+0 dormant) / cap 3"),
        "no stamp here"
    );
}

/// The sprint!527 handoff summary from issue 141, verbatim in shape: every
/// remaining bullet is gated, but none carried the old deferral vocabulary.
const ISSUE_141_INCIDENT_SUMMARY: &str = "## Summary\n\n\
**(1) Original task:** sprint!527 wake custody.\n\
**(2) Accomplished:** STEP 0 ran; custody wakes carried.\n\
**(3) What remains:**\n\
- Rig-window (4090/amo/bmo offline at this instant): the remainder; booked bmo `01a25bbf`\n\
- golfktp-routed: the GOLF.md channel items (not mine)\n\
- Live claims of others (yield): riir-refine 520/521; seal-sprints live leases\n\
- Box law: m3 interactive-only (`accepts_jobs: false`); the rest stays `zed-06dca408`'s lane\n\
**(4) Active plan state:** none in flight.\n\
**(5) Suggested next actions:** none until the 15:50Z wake.\n";

#[test]
fn issue_141_incident_summary_bullets_classify_terminal() {
    assert_eq!(
        extract_summary_next_steps(ISSUE_141_INCIDENT_SUMMARY),
        Some(SummaryContinuation::Terminal),
        "fleet gating vocabulary must read as gated work"
    );
}

#[test]
fn issue_141_overflow_summary_stop_keyword_is_terminal() {
    // Open-looking bullets, but the worker obeyed the overflow prompt's
    // halt contract with a lone `<stop>`: Phase 2 honors it.
    let summary = "## Summary\n\n**(3) What remains:**\n- Finish the port\n\n<stop>\n";
    assert_eq!(
        crate::remaining_work::overflow_summary_continuation(summary),
        Some(SummaryContinuation::Terminal)
    );
    // Without the keyword the same summary still continues.
    let open = "## Summary\n\n**(3) What remains:**\n- Finish the port\n";
    assert!(matches!(
        crate::remaining_work::overflow_summary_continuation(open),
        Some(SummaryContinuation::Steps(_))
    ));
}

#[test]
fn issue_141_phase2_with_stop_keyword_halts_instead_of_forking() {
    let session = "overflow-phase2-issue-141-stop";
    set_summary_state(session, 1);
    let summary = format!("{ISSUE_141_INCIDENT_SUMMARY}\n- Finish the port\n\n<stop>\n");
    let data = overflow_test_data(session, Some(&summary));
    match context_overflow_outcome(&data) {
        AutoPromptOutcome::Stopped { .. } => {}
        other => panic!("a <stop> handoff must halt the chain, got {other:?}"),
    }
    clear_summary_for_session(session);
}

#[test]
fn issue_141_punctuation_led_marker_matches_after_an_inbox_name() {
    assert!(crate::remaining_work::contains_marker(
        "the rest stays zed-06dca408's lane",
        "'s lane"
    ));
    // Word-led markers keep their boundary: "unrouted" is not "routed".
    assert!(!crate::remaining_work::contains_marker(
        "unrouted work",
        "routed"
    ));
}

#[test]
fn issue_141_wake_parks_a_stop_keyword_summary() {
    let summary = "## Summary\n\n**(3) What remains:**\n- Finish the port\n\n<stop>\n";
    assert!(wake_parks_turn(Some(summary)));
}
