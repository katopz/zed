# 124 — fleet continuation-thread admission cap: per-lane fan-out is fixed (i122), the fleet-level gate is missing, so N armed chains burn the 5-hour window overnight

**Status:** IMPLEMENTED e801960a8e + i127 72fc1a6db9 + a7172d114a; LIVE 2026-12-15 on amo: admission fires (36 `[admission]` lines), but the journal still read 5–6 active against cap 3 (17 of 151 entries), partly Claude Code sessions priced as GLM — closes after i138 deploys and the journal holds ≤ cap + 1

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

- [x] `AutoPromptConfig.max_active_continuation_threads` (default 3 = `agent_mail::census::DEFAULT_MAX_ACTIVE_CONTINUATION_THREADS`, 0 = unlimited) + env `ZED_AUTO_PROMPT_MAX_ACTIVE_CONTINUATION_THREADS` (wins over the file too, for the hurry case) + docs
- [x] census: `agent_mail::census::ArmSignals` (generating ∨ chain-pending ∨ wake ∨ awaited-job ∨ fork-queued) per thread view (`AgentPanel::continuation_census`); awaited jobs refreshed off-thread each census tick; snapshot `~/.agent-mail/continuation_census.json` (~1 min, stale after 5 min)
- [x] gate at the overflow fork (`dispatch_action` new-thread path, after the stream cap): over cap → successor still created, auto prompt OFF, NOT submitted, banner `continuation blocked: N armed ≥ cap M — boss re-queue required`; manual forks bypass
- [x] gate at boss re-fire (`watch::defer_refires_over_cap`): `*@rig` re-fires skipped + logged + journaled while the local snapshot is at cap; starved-queue notices ungated; no fresh snapshot admits
- [x] stop-time park (the wake-gate neighbour, covers wakes/mail/awaited-job turns at their END): at cap an automatic stop parks before decide, tagged `fleet-at-continuation-cap` (a false-stop class → boss re-fires once under cap); overflowing threads (MaxTokens or past the fork gate) exempt so the Summary/fork still happen
- [x] boss census row (`rig status` boss line: `threads: N armed / cap M`) + Zed-side sweep: over cap → auto prompt OFF on the excess (pending continuations first, then generating); under cap → re-enable ONE sweep-toggled thread per tick (fresh census each time); a human toggle removes the thread from the sweep's set
- [x] provenance line: `> **Fleet census:** threads: N armed / cap M at handoff` inside the provenance block (stripped with it on the next hop)
- [x] `~/.config/zed/AGENTS.md` stand-down rule (amo + m3)
- [x] gate journal `~/.agent-mail/continuation_census.log` (tab-separated: time, gate, verdict, census, thread, note; rotates at 4 MiB)
- [x] tests: cap fires at 3; idle unarmed not counted; zero = unlimited; snapshot roundtrip + staleness; journal lines; sweep order / no re-disable / one-at-a-time re-enable; provenance line placement + strip; config default/override
- [x] wake DELIVERY admission (gate before a woken turn starts, not at its end). Triggered: the amo journal (2026-12-11 → 12-14) logged active counts of 4–6 against cap 3 in 235 entries. The mail bridge now reads the census snapshot every 5 s; at or over the cap, mail-driven resumes of view-less threads (`mail_budget`) close with the reason `the box is at its continuation-thread cap`. Their mail stays parked in its inbox and resumes once the cap clears, and stall diagnostics name the reason. A missing or stale snapshot admits. Not gated: waking mail for a LIVE idle thread still starts its turn, because claimed mail has no retry drain on that path.

## Live check 2026-12-15 (zed-56@amo, build from 5cc4acebb2 installed 12-15 00:45 local)

- [x] `Zed.log`: 36 `[admission] continuation cap reached — mail-driven resumes wait in their inboxes` lines (13:35–15:00 local)
- [ ] journal ≤ cap + 1: 151 entries on 12-15 — active 0/1/2/3/4/5/6 = 2/19/64/24/25/15/2. The sweep reacts to every overshoot (32 switched-off / 32 re-enabled), but 5–6 still occurs. The 6-active rows (02:05Z) include Claude Code sessions `56a72bc8` and `8c5d7ecb` (`~/.claude/projects/*/<id>.jsonl`), so external agents were priced against the GLM cap — the i138 class. Re-measure after i138 deploys; whatever overshoot remains comes from paths that are not gated by design (user-started turns, mail to a live idle thread)

## Follow-up

- i127 (fixed 72fc1a6db9): admission now prices ACTIVE threads only (dormant wake/job waiters listed, never priced), the census spans every window with one leader publishing + sweeping, and blocked successors are resubmitted automatically under the cap. The "Armed" definitions below are superseded by active/dormant.

## Decisions (Claude verdict, 2026-12-11, amo zed lane)

- **Armed ≠ auto-prompt-enabled.** The panel default is ON for every thread, so "auto prompt enabled" alone would count all 76 idle threads and wall everything. Armed = generating, or the chain holds a pending continuation (Processing / Scheduled / WaitingForBackground with auto prompt on), or a queued fork, an armed future wake, or an awaited job.
- **Blocked successor is not submitted.** Created with the full handoff (Summary intact) + banner, but `auto_submit: false`: submitting would burn the very turn the gate exists to prevent. Sending it (or re-enabling) is the re-admission.
- **Sweep lives in Zed, not the boss.** Only Zed holds the toggle; the boss reads the snapshot, shows the row and gates its re-fires. The two converge on the same census file.
- **Race:** ±1 overshoot accepted (no lock); the sweep converges.
- **Open questions answered for v1:** cap scope = per-box (the boss gate uses its own box's snapshot as the fleet proxy; fleet-wide summing via `RigProbe` is follow-up); subagent streams are NOT counted (only top-level conversation views, i122 governs per-parent fan-out) — since i138 this is the producer-enforced price predicate (`PriceClass` in `agent_mail::census`), and external agents (Claude Code reviewers, custom ACP) are excluded too; idle auto-archive = not in this issue (idle threads cost nothing in the census now).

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
