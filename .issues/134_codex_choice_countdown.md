# 134 — Auto-Prompt choice countdown for Codex and a configurable 10-second default for all agents
**Status:** OPEN — updated 2026-12-14. Shared duration and AI settings requested. Live Codex ACP reproduction pending.

## User report

When Codex asks the user to select an answer on a thread with Auto-Prompt
enabled, the user expects the visible countdown familiar from Claude and
native GLM. An unanswered question should submit the first displayed option
(usually the recommendation) and let the same turn continue. A highlighted
radio button alone leaves the agent waiting.

## Shared countdown setting

- [ ] Change the default from 60 to **10 seconds** for every agent using
  Auto-Prompt choice cards, including Codex, Claude and native GLM.
  Use one default for new profiles, missing keys, resets and fallback paths.
  Leave explicit user values intact, including an intentional 60 seconds.
- [ ] Add **Choice countdown (seconds)** under Auto-Prompt in the AI/Agent
  settings panel. Show the effective duration and explain the first-option
  fallback. Accept positive whole seconds and provide reset to default.
- [ ] Bind the control to the same user setting in Zed’s settings.json.
  Include JSON schema validation and completion. Editing either surface
  must update the other and apply to the next question without a restart.
  An already visible countdown keeps its original deadline.
- [ ] Reuse the existing `elicitation_countdown_secs` name. Document precedence
  and preserve existing `auto_prompt.json` and environment overrides when
  the new user setting is absent. Avoid independent per-agent timers.

Proposed settings.json example with an explicit override

```json
{
  "agent": {
    "auto_prompt": {
      "elicitation_countdown_secs": 15
    }
  }
}
```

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
  [configuration](../crates/auto_prompt/src/config.rs) currently defaults to 60 seconds.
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
  the live card. Keep Claude and native GLM answer selection behavior
  unchanged apart from the shared countdown duration.
- [ ] Update the default assertions in `crates/auto_prompt/src/config.rs`.
  With no override, verify a 10-second timer on all three agents using
  fixtures without an early reasoner response. Test panel → JSON, JSON →
  panel, reset, legacy overrides and invalid values. Confirm the Codex card
  stays pending at 9 seconds and submits once at 10 seconds.
