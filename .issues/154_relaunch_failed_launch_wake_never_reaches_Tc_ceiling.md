# Issue 154 — relaunch pass: a failed-launch wake never reaches the T-c ceiling (14-day bounce cycle)

**Status:** OPEN — reproduced live on amo via the katgpt-rs-01 self-wake chain (wakes 01a28f87 / 01a2902d / 01a29080 / 01a2915d / 01a291a2, armed 2026-12-19/20)

## Symptom

Five self-wakes armed from a session that died (record `c45828a5`, entrypoint `sdk-ts`, pid 22885 stopped 2026-12-20T11:39Z) bounced as doomed relaunch jobs — one per wake, ~30 min apart (12-23 10:06, 12-24 10:29 / 10:59 / 11:29 / 12:00), each dying `could not start: No such file or directory (os error 2)` (the pre-program-name log format — the deployed binary predates be711bf53a). The five wakes then sit `claimed-unconfirmed` in `cur/` with no terminal state.

## Root cause 1 — the attempt-row short-circuit hides the T-c ceiling

`relaunch.rs::pass` checks `state.attempts.contains_key(&envelope.id)` **before** the `past_expire` computation, and every early branch after it (including the pre-flight refusals) only expires when `past_expire` is reachable. A wake whose FIRST pass queued a relaunch job gets an Attempt row with outcome `queued <job-id>` — the pass never learns the job FAILED — and from then on the contains-key check skips it on every tick. Attempts prune after 14 days (`ATTEMPT_RETENTION`), so on ~2027-01-06 the same five wakes re-scan, re-launch doomed jobs (or dead-letter, depending on the deployed binary), and re-arm the cycle. The bounce is bounded per attempt row but periodic forever while the record stays unrecoverable.

Fix direction: record a failed/doomed launch as terminal for the wake (or let `past_expire` winsorize before the contains-key skip — an attempt row whose job ended in failure must not block the 24 h ceiling). The pass currently has no job-completion feedback channel; a failed `queued <job-id>` outcome should be re-classifiable (the rig job end mail names the same job id).

## Root cause 2 — a live successor session on the same inbox does not stop the relaunch

`live_claimer(&record)` (session_record.rs L370) probes only the record's own pid / claude-session file / waiter lock. The `no-record` branch checks `mailroom.live_agents()` inbox liveness (relaunch.rs L462-470), but the `with-record` branch (L494) does not. The inbox `katgpt-rs-01` was continuously owned by a LIVE glm thread (the successor continuation) while the pass kept relaunching its dead predecessor `c45828a5` — the successor never renders the wake from `cur/` (the bridge injected it once; the spool copy is the black-hole row from issue 1284's delivery-ack work), so nobody but the relaunch pass ever touches it.

Fix direction: in the with-record branch, also treat "a live agent currently owns this inbox name" as ALIVE (same sweep the no-record branch does), skipping the relaunch while the inbox has a live owner.

## Operational aggravation on this rig

- The deployed `~/.cargo/bin/agent-mail` (rebuilt 2026-12-25 08:41, source HEAD 382ed8aedd includes be711bf53a) still queued doomed jobs on 12-24, i.e. the ticks that launched them ran the older binary; with the pre-flight live, the failure becomes a refusal incident naming `AGENT_MAIL_CLAUDE_BIN`/install remedy instead of a doomed job, and the ceiling dead-letters it — but root cause 1 still delays that to the 14-day retention.
- `claude` resolves nowhere on amo (`~/.local/bin/claude` and `~/.claude/local/claude` absent, not on PATH), so every Claude-entrypoint relaunch on this rig is doomed until the binary is installed or `AGENT_MAIL_CLAUDE_BIN` is set.

## Remediation applied (this box, 2026-12-25)

The five stale wakes were dead-lettered by hand, mirroring `Mailroom::dead_letter` exactly (move `inbox/cur/<id>.json` → `inbox/dead/<id>.json`, no deletion; verified via `agent-mail scheduled --as katgpt-rs-01` now reading them as `dead-lettered ... recoverable in the inbox's dead/`). This stops the amo bounce cycle for this inbox; the code fixes remain open for every other inbox.

## Related

- katgpt-rs issue 1284 (delivery-ack view + claimed-wake requeue) — the states view made this greppable.
- zed issue 150 (Claude ACP self-wake claimed but never delivered) — same black-hole family, different arm.
- zed issue 098 T-c (WAKE_EXPIRE bounce-noise ceiling) — the ceiling this issue shows to be unreachable for launched-once wakes.
