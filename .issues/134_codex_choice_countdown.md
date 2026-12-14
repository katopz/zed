# 134 — Auto-Prompt choice countdown for Codex and a configurable 10-second default for all agents
**Status:** IMPLEMENTED in a7172d114a (2026-12-15) — awaiting a live check of the Codex card on the new build

## User report

When Codex asks the user to select an answer on a thread with Auto-Prompt
enabled, the user expects the visible countdown familiar from Claude and
native GLM. An unanswered question should submit the first displayed option
(usually the recommendation) and let the same turn continue. A highlighted
radio button alone leaves the agent waiting.

## Shared countdown setting

- [x] Change the default from 60 to **10 seconds** for every agent using
  Auto-Prompt choice cards, including Codex, Claude and native GLM.
  Use one default for new profiles, missing keys, resets and fallback paths.
  Leave explicit user values intact, including an intentional 60 seconds.
- [x] Add **Choice countdown (seconds)** under Auto-Prompt in the AI/Agent
  settings panel. Show the effective duration and explain the first-option
  fallback. Accept positive whole seconds and provide reset to default.
- [x] Bind the control to the same user setting in Zed’s settings.json.
  Include JSON schema validation and completion. Editing either surface
  must update the other and apply to the next question without a restart.
  An already visible countdown keeps its original deadline.
- [x] Reuse the existing `elicitation_countdown_secs` name. Document precedence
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
- [x] Trace the incoming request type, session, entry ID, schema shape,
  timer arming and response dispatch without logging question contents.
  Confirm whether the card belongs to an ACP thread, a connection-level
  request or an adapter-specific UI. A standalone CLI is a separate case.

## Findings and fix (2026-12-14)

- Codex (`codex-acp` 2.14.1) sends `request_user_input` as a SESSION-scoped
  form elicitation (`sessionId` = thread, `toolCallId` = item). Each question
  is a property keyed by its id with `oneOf` options, a trailing
  "None of the above" when the question allows its own answer, an optional
  `<id>_note` text field and `required` = the question ids. The request
  carries `_meta.codex.autoResolutionMs`. Codex's MCP approvals and sign-in
  flows do not carry that key.
- That event reaches `arm_if_enabled`. The live log shows the auto-answer
  armed, reasoned and answered a Codex approval form at 20:47:51 on 12-14
  (an approval it should have left manual), while 60 s was the countdown.
- Fix in `agent_ui/src/auto_prompt/elicitation_auto_answer.rs`: a
  per-request `AnswerPolicy`. Codex forms are eligible only when they carry
  `_meta.codex.autoResolutionMs`, have exactly one choice question and leave
  no required free text. They use `FirstOptionAtDeadline`: no reasoner, the
  full countdown, then the first displayed option's value with no added
  note. Everything else Codex sends stays manual. Claude and native keep
  `Reasoned`. Every agent leaves a multi-question form, or one with a
  required field it would not fill, manual.
- Dispatch re-checks eligibility: its own registry entry must still be the
  armed one (an answer, cancel or replacement clears it), Auto-Prompt must
  still be on, and the form must be untouched (`ElicitationFormState::is_untouched`:
  no choice click, no edited text, no submit in flight). The label names the
  option it will submit.
- The duration is shared: `agent.auto_prompt.elicitation_countdown_secs`
  (positive whole seconds, default 10 in `default.json`), shown on the AI
  settings page as "Choice Countdown (seconds)". Precedence: a user
  `settings.json` value, then legacy `auto_prompt.json` or env, then 10. It
  is read at arm time, so the next question picks a change up and a visible
  countdown keeps its deadline.
- Log lines carry ids, policy, option count and timing, never the question text.
- Not covered by a test: the 9 s pending / 10 s submit live check on a Codex
  card, and the panel ↔ JSON round trip (the settings UI writes through its
  generic number field).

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

- [x] Reuse the configured duration and visible ticking label. Show which
  option will be submitted. For eligible Codex choices, allow the full
  countdown, then submit the first displayed option's actual value exactly
  once. Do not substitute the label, sort options, or answer early.
- [x] An explicit answer wins. Interacting with the form, entering text,
  cancellation, disabling Auto-Prompt or replacing the request must prevent
  stale automatic submission. Recheck eligibility at dispatch.
- [x] Bind the deadline to the originating session and request. Test a tab
  switch, simultaneous questions in different threads, a manual response
  racing expiry and a repeated render. Resume the correct turn once.
- [x] Keep approvals, permissions, destructive confirmations, authentication,
  sensitive inputs and free-text-only requests manual. Leave unsupported
  multi-question forms manual rather than submitting an incomplete response.
- [ ] Add a deterministic timer test with a Codex-shaped fixture and verify
  the live card. Keep Claude and native GLM answer selection behavior
  unchanged apart from the shared countdown duration.
- [x] Update the default assertions in `crates/auto_prompt/src/config.rs`.
  With no override, verify a 10-second timer on all three agents using
  fixtures without an early reasoner response. Test panel → JSON, JSON →
  panel, reset, legacy overrides and invalid values. Confirm the Codex card
  stays pending at 9 seconds and submits once at 10 seconds.
