# 127 — continuation cap false block: fork refused at "3 armed / cap 3" with ~1 thread actually generating; dormant waiters priced as armed; per-window census races a shared snapshot; sweep limit-cycles; no boss recovery for blocked forks

**Status:** FIX IN PROGRESS — amo zed lane, owner asked asap + swap amo and m3 (2026-12-11)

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

- [x] admission prices active signals only — `ArmSignals::is_active` (generating ∨ chain_pending ∨ fork_queued) / `is_dormant` (only wake/awaited-job); `Census::at_or_over_cap` and every gate use the active count; snapshot carries `active`/`dormant`; provenance line `threads: N active (+K dormant) / cap M`; AGENTS.md rule amended (amo + m3): stand down only on `active`, keep real wakes
- [x] census spans every window — `continuation_cap::CensusPanels` registry (panel + window handle); gates read all panels; one leader panel (first live) publishes the snapshot and sweeps, so windows no longer overwrite each other
- [x] sweep convergence — candidates and the over/under test use active threads only, so dormant waiters can neither be toggled nor keep the count up; a steady hold journals `hold-dormant` once (on change), not per tick
- [x] blocked-fork recovery — Verdict: recover in Zed, not via the boss (a boss `*@rig` re-fire would duplicate the successor's work). Under the cap the leader sweep finds the oldest never-sent successor whose editor holds the blocked banner, strips the banner, turns auto prompt on and sends it (one per tick; journal `fork resubmitted`). Also picks up successors blocked by the i124 build (same banner prefix)
- [x] journal breakdown — every gate/sweep line's note is `session8[reasons]@w<window>` per armed thread; manual forks journal as `admitted-manual` (the 10:23:45Z "admitted 11/3" row was the intended manual bypass, now labelled)

## Reproduction 2 (2026-12-11 10:24Z, m3 — overflow-handoff woken thread, 10 dormant / 1 active)

Second, independent occurrence at ~4x the incident scale, on the WOKEN-THREAD side of the gate rather than the fork side. An auto-prompt overflow continuation (`zed-d71e5b54`, riir-chain i191 lane) read the live census and stood down per the issue-124 AGENTS.md rule ("census >= cap excluding self -> must NOT start work"), parking owner-directed work on the false count until the owner manually challenged the stop.

Census `continuation_census.json` at 10:24:14Z: **11 armed / cap 3 — 1 generating (the reader itself), 10 dormant wake/job waiters, zero spinning**. Every non-self entry verified against `agent-mail scheduled --as <inbox>` — all 10 hold real, future-dated wakes:

| waiter | next wake (UTC) | signals |
|---|---|---|
| zed-6dec84a7 | 12-11 11:44Z | pending_wake + awaited_job |
| zed-c178a209 | 12-11 14:15Z + 20:45Z | pending_wake |
| zed-281e9bc5 | 12-11 14:30Z | pending_wake |
| zed-8aa3ff09 | 12-11 14:30Z | pending_wake |
| zed-6c995437 | 12-11 14:35Z | pending_wake |
| zed-c3de0ded | 12-11 20:30Z | pending_wake + awaited_job |
| zed-d7d88620 | 12-11 20:35Z | pending_wake |
| zed-a7855352 | 12-11 20:45Z + 21:00Z | pending_wake |
| zed-26a1411f | 12-12 08:30Z | pending_wake |
| zed-be087680 | 12-12 09:00Z | pending_wake |

Gate journal rows (m3):

```
10:23:45Z fork admitted 11 armed / cap 3 f99dd406 (manual)   <- a fork ADMITTED at 11/3
10:23:52Z sweep switched-off 11 armed / cap 3 d71e5b54
10:24:14Z live census read: 11 armed / cap 3 -> woken thread stands down
```

A `fork admitted` at 11/3 seven seconds before a `switched-off` at the same count is one more admission/journal inconsistency for the per-window-race and journal-breakdown fix items — "manual" admissions appear to bypass the cap entirely while the sweep is simultaneously switching off at the same count.

**Cascade consequence (the woken-thread class is worse than a refused fork):** under the current pricing, every waiter that FIRES while census-excluding-self >= cap must stand down and cancel its downstream wakes. Concretely at risk on this box: `zed-c178a209`'s 14:15Z wake is the sprint!436 N=100 primary adjudication and `zed-c3de0ded`'s 20:30Z wake is the i493 verdict-collection window — a false census converts them into silent stand-downs and cancels their amendment backstops, orphaning real scheduled work until a manual/boss nudge. Waiters carrying REAL adjudication triggers are the strongest case for fix item 1: the census must distinguish "sleeping with a work trigger armed" (no budget burn) from "burning budget", and the stand-down rule needs the same distinction.
