# 127 — continuation cap false block: fork refused at "3 armed / cap 3" with ~1 thread actually generating; dormant waiters priced as armed; per-window census races a shared snapshot; sweep limit-cycles; no boss recovery for blocked forks

**Status:** OPEN (incident filed 2026-12-11, amo, owner-reported; fix not implemented in this filing)

## Incident (2026-12-11 ~04:47Z)

An overflow fork carried a context-overflow handoff to its successor; the fork gate refused it at `threads: 3 armed / cap 3` (journal `04:47:53Z fork blocked … a44f4c1d`). Owner observation: only ~1 thread was actually spinning — this window shows one; the second active thread (`32e3db3b`, riir-infer lane) lives in ANOTHER project window. The remaining "armed" rows were dormant waiters: `84089d0c` (Landing 727 T1 self-anchor cell driver: `pending_wake` + `awaited_job`, a bmo rig job ~167 min out) and `a8e6f055` (Seal-sprints BATCH.md git sync: `awaited_job`). The blocked successor was created with auto prompt OFF and **sat unsubmitted ~1 h** — its banner says "boss re-queue required" but nothing notifies the boss. When the owner manually sent it, the first turn died **incomplete** (truncated mid-turn: no Summary, no `<stop>`, zero tool calls) and no re-prompt fired; the thread idled until a second manual nudge.

## Evidence

Journal `~/.agent-mail/continuation_census.log` (ONE file, interleaved writers):

```
04:42:56Z stop admitted 0 armed d53813e8    <- one writer's gate sees 0
04:47:44Z sweep switched-off 4 armed a8e6f055
04:47:53Z fork blocked 3 armed a44f4c1d     <- the handoff fork refused
04:48:26Z sweep re-enabled 1 armed a8e6f055
04:50:45Z sweep switched-off 4 armed 84089d0c
04:51:27Z sweep re-enabled 1 armed 84089d0c
04:52:45Z sweep switched-off 4 armed 32e3db3b
```

Snapshot at 04:52:45Z (`continuation_census.json`): 4 armed — 2 generating (`fd1e531e` = the manually-sent successor; `32e3db3b` = the other window's thread), 2 dormant (`84089d0c`, `a8e6f055`). `0 armed` and `4 armed` rows seconds apart, plus the `switched-off -> re-enabled -> switched-off` cycle every ~80-160 s, are the shape of TWO ZED WINDOWS racing one snapshot/journal with different partial views — not of signal churn. Which rows belong to which window is left to the fix lane (session-window assignment is not journaled today; that is fix item 5).

## Root causes

1. **Dormant waiters priced at full weight.** `ArmSignals::is_armed` (`crates/agent_mail/src/census.rs:42-48`) ORs `pending_wake` and `awaited_job` into armed; `arm_signals` (`crates/agent_ui/src/auto_prompt/continuation_cap.rs:40-64`) fills them. A thread parked on a rig job or a future wake burns no stream/token budget but occupies a cap slot for the whole wait (hours) — the cap then refuses forks that fit the real load. Issue 124's census definition lists all five signals; the admission POLICY misprices them.
2. **Per-window census, fleet-shared artifacts.** `census_tick` iterates only `panel.conversation_views()` and `others_armed` reads one panel (`continuation_cap.rs:84-91, 287-322`) — cross-window threads are invisible to the gate, so two windows each admit under the same cap 3 while the box carries the sum. Meanwhile `publish_census` (`crates/auto_prompt/src/auto_prompt.rs:505-516`) writes `~/.agent-mail/continuation_census.json` — the file the boss and every handoff provenance block read — and the windows overwrite each other: "the fleet census" is whichever window ticked last.
3. **The sweep limit-cycles instead of converging.** `plan_sweep` (`continuation_cap.rs:225-269`) disables auto-prompt on pending-continuation threads over cap and re-enables one per tick under cap — but dormant-only armed threads are untoggleable (they have no auto-prompt signal to clear), so when they occupy a cap slot every re-enable pushes the count back to/over cap and the next tick disables again. The module doc's "the tick's sweep is the convergence act" (`continuation_cap.rs:8-13`) is contradicted by the journal. Each disable also parks a live continuation into a boss re-queue (`note_cap_parked_stop`) — churn, not convergence.
4. **Blocked forks have no recovery act.** `fork_admission` (`continuation_cap.rs:180-206`) creates the successor with auto prompt OFF and a banner naming the boss re-queue — but only parked STOPS reach the boss (`note_cap_parked_stop`, `auto_prompt.rs:520`); there is no `note_cap_blocked_fork` and no wake is armed on the successor. Related prior family (noted, not re-filed): a manually-sent successor whose turn dies incomplete has no re-prompt — the i117/i118 class.

## Fix direction

- [ ] admission prices active signals only — `generating || chain_pending || fork_queued`; keep `pending_wake`/`awaited_job` in the published census for boss visibility, out of `at_or_over_cap`; amend the AGENTS.md issue-124 census definition in the same change
- [ ] make the census fleet-wide — a session-keyed merge of per-window views (or one shared count) so two windows cannot each admit under one cap, and cannot overwrite each other's snapshot
- [ ] sweep convergence — exclude dormant-only threads from enable/disable pools; hold re-enables while dormant-only armed alone keeps the census at/over cap; journal a `hold-dormant` verdict so the no-op is auditable
- [ ] blocked-fork recovery — mirror `note_cap_parked_stop` with `note_cap_blocked_fork(session, cwd, summary)` so "boss re-queue required" is an act, not prose; or arm a delayed wake on the successor at block time
- [ ] journal the per-gate census breakdown — per-thread reasons, not just counts, plus the owning window — so a "3 armed" refusal is auditable from the journal alone
