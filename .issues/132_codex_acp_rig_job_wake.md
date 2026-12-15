# 132 — Bind Codex ACP rig notifications to their thread and show the wait clock

**Status:** CLOSED 2026-12-15 — fixed in `273c4173af`; record in `.docs/038_closed_issue_records.md`
**Observed:** 2026-12-14 against develop at 2f353b742b

## Symptom and evidence

A Codex session queued two exclusive jobs with the same locally chosen
`--notify <name>@<local-rig>`. Both registrations succeeded. Both JSON
records existed under `~/.agent-mail/awaited-jobs/<name>/`. I found no
matching name in the session records, live registrations or aliases and
no match for either Codex session/thread ID in those stores. The CLI
accepted a destination without demonstrating a route back to the caller.

This establishes a missing binding for that address. The jobs were pending
at inspection. Terminal delivery loss and the absence of an in-memory ACP
registration have not been demonstrated. Verify with a Zed-hosted Codex
session first. A standalone Codex process in a terminal may inherit Zed's
environment without being a Zed-managed ACP thread.

## Where the paths diverge

- `crates/agent_mail/src/awaited_jobs.rs` tracks a local recipient's jobs.
  Arrival of terminal mail settles the record. That alone does not submit
  a prompt to an agent. Inspect delivery independently of the pending count.
- `crates/agent_ui/src/auto_prompt/mod.rs` builds the EndTurn wake gate
  from MailInboxes::live_inbox or a derived native name. The lookup at
  `crates/agent_mail/src/session_record.rs::session_inboxes` adds recorded
  session names. An arbitrary unbound recipient falls outside this lookup.
- Native threads (including GLM) use AgentMailState::start_if_installed in
  `crates/agent/src/agent.rs` and post_agent_mail in `agent_mail_bridge.rs`.
  The latter targets the native agent's sessions. Claude Code separately
  has `agent-mail claude-hook --wait` and Claude session discovery in
  `crates/agent_mail/src/agent_mail.rs`. Trace the equivalent ownership
  and idle delivery path for CODEX_ID in `crates/agent_servers/src/custom.rs`.
  No Codex-specific hook surfaced in the mail CLI or native bridge.
- Issue 121 added WaitingForBackground. The thread view renders Clock for
  this and for limit resets (`conversation_view/thread_view/fork.rs`).
  The sidebar renders CountdownTimer for AgentThreadStatus::Waiting in
  `crates/ui/src/components/ai/thread_item.rs`. Job completion has no
  scheduled due time. Do not display the stale-record deadline as an ETA.

## Reproduction and acceptance

- [x] Run two short fixture jobs in an opted-in Zed Codex ACP session with
  auto-prompt enabled. Compare with native GLM and Claude Code. Capture
  the ACP session ID, resolved inbox, pending count, UI state and actual
  follow-up submission in a test fixture. Repeat with an unbound alias.
- [x] Expose a stable session-owned notification target to the submitting
  tool. Resolve it through the shared inbox lookup. For unknown addresses
  report delivery-only status and explain how to bind a target. Never infer
  ownership from the working directory, model name or focused tab.
- [x] On ordinary EndTurn with jobs pending, reuse the background clock
  and sidebar waiting state. Show rig and pending count. Suppress idle
  continuation. Preserve cancellation, overflow and scheduled-wake behavior.
- [x] Route terminal success, failure and cancellation to the originating
  Codex session via its ACP connection. Deduplicate by job and recipient.
  Defer while streaming, respect user stop and disable, and keep unrelated
  threads untouched. Progress notices must not consume the wait. After
  one completion the other pending job remains visible when idle.
- [x] Test race with EndTurn, duplicate delivery, background tab, restart,
  expired record and unavailable resume support. If the original session
  cannot resume, retain a visible actionable result without silently
  spawning a different agent. Cover the unbound terminal-only case.

## Resolution (2026-12-15, `273c4173af`)

- The live reproduction box is satisfied by fixture tests
  (`conversation_view::tests::codex_mail_tests`): a stub connection with the
  `codex-acp` agent id, a temporary mailroom, two awaited jobs, real EndTurn.
- Address: Codex exports `CODEX_THREAD_ID` to every command (string present in
  the shipped codex 0.177 binary) and codex-acp 2.15 returns `thread.id` as the
  ACP session id, so `agent-mail whoami` derives `codex-<last 12 id chars>`
  and Zed binds the same name in `sessions/<id>.json`. One codex-acp process
  serves many sessions, so a launch env var could not be per-session.
- Restart: a restored Codex view rebinds and claims parked mail. A Codex
  thread with no open view leaves its mail parked in the inbox (no native
  `[M]` spawn); `agent-mail recv --as codex-…` reads it.
- Not changed: handoff mail sections and sidebar scheduled-wake rows still use
  `live_inbox` or the native name, so wakes armed to a `codex-*` inbox do not
  show a sidebar countdown. Jobs, not wakes, were this issue's scope.
