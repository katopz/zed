# Codex confirmation lost in thread — no jump back, no auto-decision

Status: done (commit pending)

Codex (and other ACP agents) block on a tool-call confirmation while the thread keeps
streaming (queued messages, auto-prompt continuation). The inline confirmation card ends
up far above the viewport; the bottom indicator only says "Awaiting Confirmation…" with
no way back to it, so the confirmation is lost until manual scrolling. With auto-prompt
enabled there is also no timeout: the chain stalls until a human notices.

- [x] C-series jump labels (`C1`, `C2`, …) for every pending confirmation of the active
  session (legacy tool-call permissions, generic tool-call permission requests, pending
  elicitations), ordered by entry position — same numbered-series pattern as `M*` mail.
- [x] Jump-back buttons on the "Awaiting Confirmation…" generating indicator (one `C*`
  button per pending confirmation).
- [x] `C*` buttons in the prompt-jump strip (kept out of the collapsed numbered strip so
  they never scroll out of view); they disappear once resolved.
- [x] Auto-prompt permission auto-decision: when auto-prompt is enabled for the thread,
  arm a countdown (`agent.auto_prompt.permission_countdown_secs` user setting >
  `permission_countdown_secs` in `auto_prompt.json`/`ZED_AUTO_PROMPT_PERMISSION_COUNTDOWN_SECS`
  > default 30s); at expiry call the default model (the operator's Claude) for a verdict
  on the offered options and dispatch the chosen outcome (conservative fallback:
  reject-once; never allow-always/reject-always; `AuthorizationKind::ActionChoice` and
  requests without a reject-once option stay manual). Countdown label on the
  awaiting-permission card(s) while armed. Registry cleared on
  `ToolAuthorizationReceived` (every resolve path emits it, incl. cancel + connection
  loss), so no stale deadline survives.

Notes:
- The "Claude verdict" uses the default model via the same
  `stream_model_completion` seam as the elicitation auto-answer — the right grain for a
  per-permission choice; the `request_verdict`/ClaudeCode reviewer flow stays reserved
  for agent-summary negotiations.
- Unrelated pre-existing breakage fixed to unblock `cargo test -p agent_ui`:
  `codex_mail.rs` test helper missed the `Envelope::delivered_late_secs` field
  (issue 1284 field addition).

Fixed by: 806fe383ad (codex_mail test-helper unblock: df764bbbcc)
