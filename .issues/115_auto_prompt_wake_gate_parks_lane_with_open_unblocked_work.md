# zed!115 — auto_prompt: one armed wake parks the whole lane while the Summary lists open, unblocked work

**Status:** OPEN — filed 2026-12-09 by katgpt-rs-0c@m3 (Claude Code lane, session a8e4759f) from a measured false stop; owner is `auto_prompt`'s wake gate (`crates/agent_ui/src/auto_prompt/mod.rs`).

**Claimed:** zed-17@amo, 1796801000, expires 2026-12-10T12:00Z

## Measured incident (Zed.log, 2026-12-09)

- `14:48:49+07:00` turn END on session `a8e4759f-fb94-4173-b019-c26b188ececc` → `[auto_prompt] mail scheduled for 2026-12-09 09:21:08 UTC — thread is waiting, not stalled; no continuation`.
- The wake (`01a259ad-7027-7581-81f1-e4281479ed8b`, self-armed 07:21Z) covered ONE narrow item: an i187 seal-remake re-gate check blocked on a sibling's branch landing.
- The same turn's `## Summary` (3)/(5) listed OTHER open, unblocked work (riir-game-sdk issue 063 T2 — no gate, no dependency on the wake). The lane sat idle ~1h20m until the owner asked "why you stop?".

## Root cause

The wake gate is all-or-nothing: any future `scheduled_wake` (registry check, mod.rs ~1372) or spool `pending_wake` (Claude/CLI-armed, mod.rs ~1457) returns before decide runs. It equates "has a wake armed" with "the thread chose to wait", but a wake armed for one blocked item says nothing about the rest of the queue. The housekeeping path already has the right discriminator — `summary_declares_terminal` (all remaining work armed/deferred/owner-gated) — the wake gate does not consult it.

## Fix

- [ ] T1 wake gate suppresses continuation ONLY when the last assistant message `summary_declares_terminal` (or carries no voluntary summary at all); a non-terminal summary with a pending wake falls through to decide as usual, and the continuation prompt carries a line "wake armed for <due> covers its own item — continue the other open work".
- [ ] T2 same rule on both branches (registry `scheduled_wake` and spool `pending_wake`) — one shared helper, no rule-in-one-place drift.
- [ ] T3 tests: (a) wake + terminal summary → no continuation (today's behaviour kept); (b) wake + summary with open unblocked (3)/(5) → continuation fires; (c) wake + no summary → no continuation.
- [ ] T4 `note_chain_stop` telemetry tags wake-gated stops with the summary's terminal/non-terminal verdict, so the fleet boss (plan 056) can re-fire non-terminal wake-parked lanes in the meantime.

## Agent-side mitigation (until T1 lands)

A lane that arms a wake for one blocked item while other work is open must continue in the same turn instead of ending it — the wake fires either way.
