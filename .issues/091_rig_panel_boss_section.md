# Issue 091 — rig panel has no Boss section: the fleet boss lane's liveness and actions are invisible

**Status:** OPEN — filed 2026-12-03 by the owner's m3 lane; unclaimed. Owner report: "we never know boss is active or not … need a new section in rig panel that shows boss [state] and what it's doing/done to ensure it really working."

## Problem

The boss lane (plan 056) runs inside `agent-mail rig watch` ticks — `crates/agent_mail/src/watch.rs` (`config.boss`): `boss::scan_open_work` + `recent_thread_ends` + `stale_mail` → `boss::detect` incidents → cooldown-gated wakes/escalations/moves. None of this is visible in any UI:

- Whether the watch loop is alive at all (a dead watch = the boss silently stops re-firing queues; the terminal-scope law and the fleet boss's hourly re-fire both depend on it).
- Which incidents it currently tracks (fingerprint, first_seen, ticks persisted, rounds fired, next action).
- What it has done recently (wakes sent, escalations, `rig move` re-homes, mails fired — the TickReport counters exist but are never surfaced).
- Where the boss lane even lives this week (it is per-rig config; amo runs the orchestrator watchdog today, but nothing shows that).

The only ways to check today are CLI spelunking (`watch.json` on the boss's rig, `rig status` output reading) — the owner never does this from the panel, so "is the boss working" is unanswered.

## Where the section goes

`crates/rig_panel/src/rig_panel.rs` already has the section pattern: `render_rig` / `render_job` / `render_log` / `render_mail` over a polled mailroom (`installed()` → `fetch` loop). A `render_boss` section slots alongside. Data sources to reconcile during implementation:

- Local `watch.json` (`WatchState`: incident map with first_seen/rounds, last tick timestamps) + the last `TickReport` — authoritative when the boss lane runs on this rig.
- For a remote boss rig: the probe/status payload (`rig.rs` ~L1405 already annotates boss-lane-on for worker context) — the panel should show which rig owns the boss lane and its last beat, not just local state.

## Work

- [ ] Boss heartbeat: watch-loop alive (last tick time, ticks ran, boss enabled on this rig or not) with a loud stale-heartbeat state when the loop stopped.
- [ ] Tracked incidents table: fingerprint, first_seen, ticks persisted / rounds fired, next gated action (Wait/Wake/Escalate) — from `WatchState.incidents`.
- [ ] Recent actions feed: what the boss actually did (wakes, escalations, moves, re-fire mails) with timestamps — extend TickReport or the state file if the history is not persisted today.
- [ ] Open-work snapshot: the counts the boss sees (`scan_open_work` / `actionable_issue_counts` / stale-mail count) so "the queue is empty" claims are checkable from the panel.
- [ ] Fleet view: name the rig that owns the boss lane; when it is another rig, render its last beat from the probe payload instead of claiming local emptiness.
- [ ] Bonus (natural pair): a stale boss heartbeat is itself an incident — consider emitting it from `watch.rs::detect` on a peer rig so the boss's own death page someone.

Related: 085 (watchdog auto-move, one of the actions to surface), 088 (quota/fairness, same lane's family).
