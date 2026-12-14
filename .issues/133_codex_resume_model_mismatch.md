# 133 — Codex repeatedly warns of a model change on resume without a user switch
**Status:** ATTRIBUTED UPSTREAM 2026-12-14 (codex-acp 2.14.1 + codex 0.177.4): resume omits the model, so the Codex runtime warns before Zed can restore the pick. No Zed-side fix exists. The upstream report below still needs posting (an outward-facing step that waits for the owner's OK). Live ordered-event capture is still owed.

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

## Attribution (2026-12-14, read from the installed adapter)

- The warning string lives in the Codex runtime binary
  (`@openai/codex-darwin-arm64` 0.177.4, `bin/codex`), not in Zed or the
  adapter's JS.
- `@agentclientprotocol/codex-acp` 2.14.1 `loadSession` and `resumeSession`
  call `thread/resume` with `{ excludeTurns, config, cwd, modelProvider,
  threadId }`. There is no `model`, and `createSessionConfig` adds none. Codex
  therefore resumes on its own config default (no `model` in the local
  `~/.codex/config.toml`, so `gpt-6.2-sol`), compares that with the rollout's
  recorded `gpt-6.3-astra` and emits the warning. Only afterwards does Zed's
  `apply_default_config_options` (ACP v1) set the model back to the picker
  value, so the next turn probably runs on the right model while the warning
  stays in the transcript.
- Zed cannot carry the model in `session/load` (the request has no model
  field, and the adapter reads none from `_meta`). The fix belongs in the
  adapter: pass the recorded model, or the client's pending `model` config
  option, to `thread/resume`.
- User-side workaround until then: set `model = "gpt-6.3-astra"` in
  `~/.codex/config.toml`, so Codex's resume default matches the recorded model.

Upstream report draft (for `agentclientprotocol/codex-acp`): "`session/load`
and `session/resume` call `thread/resume` without `model`, so a session
recorded on a non-default model always resumes on the config default. The
Codex runtime then warns 'This session was recorded with model X but is
resuming with Y' even though the client restores X immediately afterwards.
Pass the recorded model (or the client's `model` config option) in the
`thread/resume` params."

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
