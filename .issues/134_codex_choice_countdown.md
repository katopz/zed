# 134 — Codex choice cards should count down and submit the first option with Auto-Prompt enabled
**Status:** OPEN — reported 2026-12-14, live Codex ACP reproduction owed

## User report

When Codex asks the user to select an answer on a thread with Auto-Prompt
enabled, the user expects the visible countdown familiar from Claude and
native GLM. An unanswered question should submit the first displayed option
(usually the recommendation) and let the same turn continue. A highlighted
radio button alone leaves the agent waiting.

## Reproduce

- [ ] In a Zed Codex ACP thread enable Auto-Prompt and ask for a single
  routine preference with two choices, first recommended, plus optional
  free text. Leave the card untouched through the configured timeout.
  Record the countdown, returned choice and continuation. Compare with
  Claude and native GLM. Repeat with Auto-Prompt disabled.
- [ ] Trace the incoming request type, session, entry ID, schema shape,
  timer arming and response dispatch without logging question contents.
  Confirm whether the card belongs to an ACP thread, a connection-level
  request or an adapter-specific UI. A standalone CLI is a separate case.

## Investigation at c5c1e19437

- [Thread event handler](../crates/agent_ui/src/conversation_view.rs#L2116)
  arms the timer for ElicitationRequested when the owning thread view is
  present. Check the separate render_request_elicitations path as well.
- [Existing policy](../crates/agent_ui/src/auto_prompt/elicitation_auto_answer.rs)
  checks the thread toggle and elicitation_auto_answer_enabled. It extracts
  the first string enum or oneOf and races a reasoner against a timer.
  A reasoned choice can win early. Reusing this unmodified would not
  guarantee the requested full manual window and first-option selection.
- [Card renderer](../crates/agent_ui/src/conversation_view/elicitation.rs#L1996)
  needs a registered deadline to display the countdown. The shared
  [configuration](../crates/auto_prompt/src/config.rs) defaults to 60 seconds.
  The precise Codex failure point is unconfirmed.

## Acceptance

- [ ] Reuse the configured duration and visible ticking label. Show which
  option will be submitted. For eligible Codex choices, allow the full
  countdown, then submit the first displayed option's actual value exactly
  once. Do not substitute the label, sort options, or answer early.
- [ ] An explicit answer wins. Interacting with the form, entering text,
  cancellation, disabling Auto-Prompt or replacing the request must prevent
  stale automatic submission. Recheck eligibility at dispatch.
- [ ] Bind the deadline to the originating session and request. Test a tab
  switch, simultaneous questions in different threads, a manual response
  racing expiry and a repeated render. Resume the correct turn once.
- [ ] Keep approvals, permissions, destructive confirmations, authentication,
  sensitive inputs and free-text-only requests manual. Leave unsupported
  multi-question forms manual rather than submitting an incomplete response.
- [ ] Add a deterministic timer test with a Codex-shaped fixture and verify
  the live card. Preserve existing Claude and native GLM behavior.
