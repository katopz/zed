# 133 — Codex repeatedly warns of a model change on resume without a user switch
**Status:** OPEN — reported on 2026-12-14, live reproduction and attribution pending

## Report

The user repeatedly sees this warning on a resumed Codex conversation and
reports no model change. Screenshot transcribed verbatim.

> This session was recorded with model `gpt-6.3-astra` but is resuming with `gpt-6.2-sol`. Consider switching back to `gpt-6.3-astra`, as it may affect Codex performance.

At inspection, Zed's user setting
`agent_servers.codex-acp.default_config_options.model` was `gpt-6.3-astra`,
matching the recorded ID. No explicit model line appeared in the local
Codex config. The screenshot establishes the warning. It does not establish
which model served the next turn or which component chose the resume default.

## Investigation leads

At 7ff1676aa5 the exact warning text was absent from Zed crates. Trace the
adapter and Codex runtime as well as the editor. In particular, check whether
a server reports its startup default before the client can restore the pick.

- [ACP v1](../crates/agent_servers/src/acp/v1.rs) constructs load/resume
  requests without an explicit model field, then runs
  `apply_default_config_options` against returned options. The fork comment
  near line 1083 explains the Claude compatibility reason. Preserve coverage
  in `loaded_sessions_reapply_saved_config_defaults`.
- [ACP v2](../crates/agent_servers/src/acp/v2.rs) tests the opposite policy
  for session restoration near line 2968. Determine the active protocol and
  whether the warning is replayed history or newly emitted on each resume.
- Separate from Issue 132, which concerns mail routing and job wake-up.

## Reproduction and acceptance

- [ ] Start a Codex ACP thread on the configured model, send one prompt,
  reopen twice without touching the picker, then repeat after reconnect.
  Compare with direct Codex resume on the same versions and model availability.
- [ ] Record ordered events for recorded ID, effective defaults, returned
  config, warning, picker changes, config acknowledgements and first-turn
  effective model where observable. Capture IDs and timing only, no prompts.
- [ ] With the recorded model available and unchanged, keep the picker and
  active model aligned. No spurious warning on reopen, replay or reconnect.
- [ ] Test an intentional switch and an unavailable recorded model. Preserve
  truthful fallback warnings and never silently reset a deliberate selection.
- [ ] Add regression coverage for the responsible path. If the mismatch
  originates upstream, attach a minimal reproduction and route it there.
