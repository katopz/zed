# 124 — fleet continuation-thread admission cap: per-lane fan-out is fixed (i122), the fleet-level gate is missing, so N armed chains burn the 5-hour window overnight

**Status:** IN PROGRESS — owner asked the amo zed lane to fix it (2026-12-11); filed by zed-6724bda9@m3
**Claimed:** amo zed lane 2026-12-11T09:30Z until 2026-12-11T15:30Z

## Symptom (owner report, 2026-12-11 morning)

The owner left auto prompt running on 1–2 threads overnight. By morning ~10 continuation threads were live and burning the account's 5-hour usage window. Census at filing time (m3, `list_threads`): **76 live threads — 3 generating, 73 idle** — and the titles are almost all continuation vocabulary: "wake continuation", "overflow continuation", "Continuing …", "Resuming …", "… handoff". Each one is a potential turn-start the moment its wake, re-fire or mail lands.

No gate exists anywhere in that chain:
- the overflow fork (Phase 1/2 summarize→fork) creates its successor without consulting how many threads fleet-wide are already armed to continue;
- the boss lane's re-fire dispatches queued work without a census;
- scheduled wakes (`deliver_at`) and awaited-job notices (i121) start turns with no admission check;
- a handed-off agent receives a provenance line (timestamp only) with no thread census and no instruction to stand down when the fleet is over capacity.

i122 (`a1a3ede460` + `d15b72c215`) fixed the per-lane shape — one GLM stream per `continued_from_session_id` lane, one queued fork per lane, inbox handoff to the successor. The overnight shape is the next layer up: **8 lanes × 1 armed fork each = 8 streams**. The gate this issue asks for is a resource-budget gate (the 5-hour window is account-wide), not a correctness gate.

## Why "active" must be defined before it can be capped

Threads cannot all be closed, so an exists-census grows forever and eventually walls all work on ghosts (the m3 census above is already 76). The countable unit is **continuation-armed**:

- `generating` right now, OR
- auto prompt enabled on the thread, OR
- a pending scheduled wake (`deliver_at`) targeting it, OR
- an awaited rig job recorded for its inbox (i121 `awaited_jobs`), OR
- a queued background fork in its lane (i122's queue).

Idle, unarmed, finished threads are inventory, not load — they don't count (the housekeeping sweep should still prune/close them so the census stays honest).

## The constant (owner: "the 3 should be a const that can adjust later")

`max_active_continuation_threads: u32`, default **3** — a new key in `AutoPromptConfig`
(`crates/auto_prompt/src/config.rs`, loaded from `~/.config/zed/auto_prompt.json` + env override),
documented beside `max_iterations` / `max_context_tokens`. Named const in code, config-adjustable
without a rebuild.

## Gate placement — every turn-start source, not just the fork

1. **Overflow fork** (`crates/auto_prompt/src/overflow.rs` Phase 2): before creating the successor,
   read the census. At/over cap → STILL create the successor thread (it is over the overflow
   threshold; refusing would strand the handoff) but with auto prompt OFF on it + a loud banner
   `continuation blocked: N armed ≥ cap M — boss re-queue required`. Never drop the Summary
   (i117/i118 lineage: the Summary is the continuation contract).
2. **Boss re-fire dispatch** (`crates/agent_mail/src/boss.rs`): same census before dispatching a
   queued re-fire; over cap → skip + log (defer, not cancel — the queue row survives for the next
   under-cap window).
3. **Scheduled wake gate**: the wake gate (ee1cf3e47c) already parks on open work in the Summary;
   add the over-cap park reason `fleet at continuation cap` beside it.

Race note: two simultaneous decisions can both see cap−1 and overshoot to cap+1. Accepted ±1 in v1 —
do NOT serialize on a lock; the boss sweep (below) is the convergence act.

## Boss sweep (owner ask: "if boss sees it's over it should toggle auto prompt off")

The boss open-work scan (i123) gains a thread-census row. Over cap → toggle auto prompt OFF on the
over-cap armed threads (the panel toggle exists; a programmatic path is needed), log which threads
were toggled and why. Re-enable happens after the drain — and a re-enable must itself re-check the
census, never blind-flip everything back on.

## Agent-side stand-down (owner ask: the handed-off agent must respect the cap)

- The handoff provenance line gains the census at handoff time: `threads: N armed / cap M` —
  the successor can verify against its own fresh view (drift is expected; it re-checks live).
- `~/.config/zed/AGENTS.md` gains a rule: a woken or handed-off thread that reads census > cap must
  NOT start work — it emits its five-part `## Summary` with section (3) parking the remaining work
  under the blocked class (`fleet at continuation cap — re-queued to boss`), ends with `<stop>`
  (the remaining-work section legitimately declares everything blocked/waiting), and cancels or
  transfers any pending wake of its own so it cannot re-fire later. Prose like "standing by" does
  not stop the chain (AGENTS.md "Ending an auto-prompt chain") — the stand-down must use the
  machine-decidable contract.
- Census gap for agents: `list_threads` exposes kind/status only — no auto-prompt-armed flag, no
  pending-wake info. The census function must expose armed-ness so the agent-side rule is decidable,
  not vibes.

## Tasks

- [ ] `AutoPromptConfig.max_active_continuation_threads` (default 3) + env override + docs
- [ ] census function: armed-thread count over sidebar_threads/session records (generating ∨
      auto-prompt armed ∨ pending wake ∨ awaited job ∨ queued fork), exposed to auto_prompt
      decisions, the boss scan and the provenance line
- [ ] gate at overflow Phase-2 fork: successor created with auto prompt OFF + banner at/over cap
- [ ] gate at boss re-fire dispatch: skip + log at/over cap
- [ ] wake-gate park reason `fleet at continuation cap`
- [ ] boss census row + programmatic auto-prompt toggle + re-enable re-checks census
- [ ] provenance line: append `threads: N armed / cap M` at handoff
- [ ] `~/.config/zed/AGENTS.md`: the stand-down rule above
- [ ] gate journal: one durable log line per gate decision (time, thread, census, verdict) — the
      morning post-mortem grep (`agent-mail rig log` purges completed logs; this needs a durable file)
- [ ] tests: cap fires at 3; unarmed-idle threads not counted; cap+1 race disclosed in the log;
      toggled-off successor never self-continues; constant respected from config + env

## Open questions (owner)

- **Cap scope: per-box or fleet?** The 5-hour window is account-wide across m3/amo/bmo/4090 —
  three boxes each at cap 3 = 9 armed streams fleet-wide, which may still overdraw. If fleet-wide,
  the census needs the board/`peer_states` input and the boss (which sees all rigs) is the counter
  of record; the per-box gate stays as a local backstop.
- **Do subagent streams count?** Same account quota, but batch lanes (i274: ~30 subagents in one
  parent) would wall. Proposal: the cap counts top-level lanes only; subagent fan-out stays governed
  per-parent (the i122 shape). Confirm or amend.
- Should unarmed idle threads auto-archive after N idle days so the census stays honest?

## Non-goals

- A usage-ring-aware time-budget governor: `session_limit.rs` already schedules continuations AT
  the rate-limit reset (after the burn); this issue is the gate BEFORE the burn. File separately if
  thread counts keep missing.
- No change to the five-part Summary format beyond the one census line in the provenance header.

## Related

i122 (per-lane fan-out — the direct predecessor), i121 (awaited jobs / `WaitingForBackground` —
part of the census), i117/i118 (the Summary contract the successor must still carry), i120
(mail-turn/yield interplay at stop), i123 (boss open-work scan — the sweep this extends),
the issue-018 bounded override (the escalation that releases queued forks in bulk — over-cap bulk
release is exactly the overnight amplifier), `session_limit.rs` (the after-the-burn retry
scheduler), plan 023 (the summarize→fork flow this gates).
