# 141 — auto_prompt overflow-fork loop: terminal summaries classified as open work (deferral-marker gap), stop budgets reset per fork, no pending-wake gate

**Status:** OPEN — filed 2026-12-16T10:05Z (m3, owner directive: "when wait and schedule icon exist auto_prompt must not trigger new thread"). Unclaimed; route = next zed code lane. Incident owner-visible: ~45 wasted GLM turns burned before the owner noticed the cascade.

## Incident (measured, 2026-12-16)

One sprint!527 wake-custody chain on m3 forked a fresh continuation thread every 1-8 minutes from 06:36:14Z to 09:02:50Z — 40+ `fork admitted` lines in `~/.agent-mail/continuation_census.log` (48 for the day), every line reading `threads: 0 active (+4-5 dormant) / cap 3`. Per hop:

1. fresh thread starts from the predecessor's handoff (title: "context overflow: continuing in new thread with summary"),
2. runs STEP 0 — `date -u`, `list_threads` (~70-thread JSON), `agent-mail scheduled` — three tool calls,
3. writes the five-part `## Summary` ending with a lone `<stop>`, exactly what `CONTEXT_OVERFLOW_SUMMARY_PROMPT` instructs (overflow.rs:68: "end the summary with a single line containing only <stop> **so the chain halts instead of continuing**"),
4. the turn overflows anyway (provider-side) → Phase 2 forks a successor whose opening prompt = summary steps + `CONTINUE_REMAINS_DECISION` ("Continue remaining work …").

The worker obeyed the halt contract every hop; the fork fired anyway. The chain stopped only when the owner intervened (~09:38Z; the newest member `zed-55c59800` has been idle since, with no further forks).

## Root causes

### 1. Terminal summaries misclassify — the deferral-marker vocabulary gap (primary)

Phase 2's ONLY terminal guard is `SummaryContinuation::Terminal` (overflow.rs:538). Classification requires EVERY bullet in the what-remains section to carry a `DEFERRED_ITEM_MARKERS` hit (`remaining_work.rs:620-635`; the 23 markers at :570: armed / defer / owner-gated / gated on / awaiting / parked / on hold / blocked * / waiting * / needs * / cooldown / thermal / …). The incident summaries' gated-work bullets carry none of them:

| bullet | tokens present | markers hit |
|---|---|---|
| "Rig-window (4090/amo/bmo offline at this instant): … remainder; … booked bmo `01a25bbf`" | offline · remainder · booked | none |
| "golfktp-routed: … (GOLF.md channel, not mine)" | routed | none |
| "Live claims of others (yield): riir-refine 520/521/…; seal-sprints live leases" | yield · live | none |
| "Box law: m3 interactive-only (`accepts_jobs: false`); … stays `zed-06dca408`'s lane" | stays <inbox>'s lane | none |

→ not Terminal → Steps branch → `CONTINUE_REMAINS_DECISION` + `force_new_thread = true` (overflow.rs:553-655). Phase 2 NEVER consults the literal `<stop>` keyword — `message_requests_stop` / `classify_keyword_stop` appear only in the same-thread `decide` path (`auto_prompt.rs:1632, 1838`). The overflow prompt's own halt contract is unenforceable on the only path that prompt feeds.

### 2. One-shot stop budgets are session-keyed — every fork resets them

`ChainState` (`chain.rs:46-119`, `static CHAINS: HashMap<String, ChainState>`) keys `stop_housekeeping_sent` ("a valid `<stop>` already got its one housekeeping pass; the next `<stop>` halts"), `verdict_pass_sent`, `stop_violation_fingerprint`, `summary_reprompt_sent` by SESSION id. The code documents the hole itself: "a fork starts a fresh session whose chain state cannot carry the once-flag" (overflow.rs:542-544). A chain whose turns overflow can never reach an in-session second stop; every hop restarts every budget.

### 3. No pending-wake gate on any continuation path (the owner directive)

The census already computes `pending_wake` (`census.rs:34`, `session_record.rs:69`; consumed at `agent_ui/src/auto_prompt/mod.rs:1806` and `continuation_cap.rs:107`) — but neither `context_overflow_outcome` nor `decide` consults it before dispatching a Continue/fork. During the incident the chain CARRIED three custody wakes (armed 08:34-08:37Z, moving with the handoff to each successor inbox) while forks continued 08:39→09:02Z. Owner law: a thread/chain holding a pending scheduled wake (the schedule icon) must not be auto-continued — the wake IS the continuation.

### 4. The cap cannot bind a sequential fork loop

The cap prices ACTIVE threads only (generating / chain_pending / fork_queued). A one-thread-at-a-time loop idles the predecessor before the next fork, so every admission read 0-1 / cap 3. The only cross-lineage breaker, `MAX_FORKS_PER_HOUR = 30` over a rolling 3600 s window (overflow.rs:25-66), is GLOBAL (one shared deque for all lineages) and never fired at the observed ~16-20 forks/hour peak — and one runaway chain consuming the global budget would also starve legitimate lanes.

### 5. Fuel: every fresh successor deterministically re-overflows

A successor starts from summary + `CONTINUE_REMAINS_DECISION` + carried mail + the platform pre-gather + the full inline AGENTS.md system prompt; its first STEP-0 turn adds a ~10k-token `list_threads` JSON on top. That crosses the provider's real context window even though auto_prompt's own threshold (`max_context_tokens: 320000` in `~/.config/zed/auto_prompt.json`) is never reached — the overflow signal is provider-side. Identical budget every hop → identical fate → the cadence never degrades on its own.

### 6. Instrumentation gap: the newest chain member never logged

`zed-55c59800` — the fork that ended the loop and the current holder of the 3 custody wakes — has ZERO entries in `continuation_census.log` (last line 09:02:50Z admits `d0305555`). Some fork path skips the census admission log entirely (the only variant on record is `admitted-manual`, 02:10:53Z). Post-mortems cannot see the fork that mattered most.

### 7. Display amplification (cosmetic, owner-reported)

The folded chain head renders the holder's wake countdown ("in 6h 11m 37m · ⌄45 earlier"), which reads as "46 threads scheduled to fire". Actual agent-mail state: 8 `later/` items fleet-wide, and the 3 custody wakes exist ONLY on the holder's inbox (`inbox/zed-55c59800/later/`) — the handoff MOVES `later/` items, never copies (verified: exactly one on-disk copy of each wake id). Only ONE thread fires at 15:50Z. The count is honest; the alarm is a labeling problem ("wake held by the head, children archived").

## Fix design

1. **Honor the overflow prompt's own contract first**: in `extract_summary_next_steps` / Phase 2, a lone `<stop>` line in the handoff summary (`message_requests_stop`) classifies Terminal unconditionally, before any bullet scan. Machine-decidable; matches the prompt that produced the summary.
2. **Widen the terminal vocabulary** to the fleet's standard gating words: `offline`, `rig-window`, `routed`, `yield`, `backstop`, `sibling-owned`, `lease`, `sheriff`, `booked`, `remainder`, `golfktp`, plus a `stays <inbox>'s lane` pattern. Test fixture: the exact incident summary must classify Terminal.
3. **Chain-scoped one-shot budgets**: key `ChainState` one-shots by lineage root (walk `continued_from_session_id`), or stamp `stop_housekeeping_sent` / violation fingerprints into the handoff payload the successor parses. A fork must inherit "a stop already got its pass".
4. **Pending-wake gate** (the owner's named expectation): before any Continue/fork outcome, consult `pending_wake` for the source session AND its chain's custodian inbox; a pending wake returns `Stopped { reason: "pending wake owns the next turn" }`.
5. **Lineage-scoped fork ceiling**: per-`continued_from`-root counter beside the global 30/hour, small (e.g. 5/hour) — a lineage that forks without progressing stops with its summary in-thread, without spending the fleet-wide budget.
6. **Census logging completeness**: every fork admission AND every `Stopped` outcome writes a census line naming the successor session id; canary test asserts no silent fork path.
7. **UI**: chain-head wake countdown labeled holder-scoped (e.g. "wake on head · 45 archived") so a folded chain cannot read as N pending fires.

## Tasks

- [ ] overflow summary `<stop>` → Terminal in Phase 2 (+ test: the five-part incident summary with `<stop>` halts the chain)
- [ ] `DEFERRED_ITEM_MARKERS` fleet-vocabulary extension (+ incident-summary fixture classifying Terminal)
- [ ] chain-lineage-scoped one-shot budgets (housekeeping / verdict / violation fingerprint survive forks)
- [ ] pending-wake gate on Continue/fork outcomes (+ gate test: armed wake blocks the fork)
- [ ] lineage-scoped fork ceiling (+ test)
- [ ] census log completeness canary (every fork/stop path logs the session id)
- [ ] chain-head wake label holder-scoped
- [ ] ops interim: until the fix lands, the 15:50Z custody wake can reignite one loop cycle on the current build (holder wakes → STEP 0 → overflow → Phase 2 fork). The kill switch `"paused": true` in `~/.config/zed/auto_prompt.json` (or env `ZED_AUTO_PROMPT_PAUSED`, config.rs:131-136, 401) stops ALL auto-prompt continuation box-wide — owner call.

## Evidence

- `~/.agent-mail/continuation_census.log`: 48 `fork admitted` lines on 2026-12-16; the sprint-527 burst runs 06:36:14Z→09:02:50Z, every line `threads: 0 active (+4-5 dormant) / cap 3`; `zed-55c59800` absent from the whole log.
- `~/.agent-mail/inbox/zed-55c59800/later/`: exactly the 3 custody wakes (15:50Z / 17:50Z / 19:50Z); fleet-wide `later/` = 8 items (3 + 5 unrelated lane waiters).
- `~/.config/zed/auto_prompt.json`: `{"max_context_tokens": 320000}` — no pause, no wake gate.
- Source: overflow.rs:68 (halt promise), :538-560 (Terminal guard / Steps fall-through), :578-655 (forced fork), chain.rs:46-119 (session-keyed budgets), remaining_work.rs:570 (markers), :620-635 (all-bullets-terminal rule), auto_prompt.rs:1266 (CONTINUE_REMAINS_DECISION).
