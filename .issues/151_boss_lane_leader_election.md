# 151 — Boss lane runs on every rig: N watchdogs double-fire the fleet

Status: IN PROGRESS — election designed, implementing

## Symptom

The rig panel's Boss header on amo warns three times:

```
4090 also runs the boss lane — two bosses double-fire the fleet
bmo also runs the boss lane — two bosses double-fire the fleet
m3 also runs the boss lane — two bosses double-fire the fleet
last tick 0 min ago · 174 open items in 12 repos · 89 stale inboxes
```

All four rigs run `agent-mail rig watch` (launchd/schtasks), and every one of
them wakes agents, queues rig syncs, escalates to `owner@m3` and runs the
boss lane rules for the same incidents — the fleet pays 4× the wakes and the
owner gets 4× the mail for one problem.

## Root cause

`watch.json`'s `boss` key defaults **on** (`default_true`), and the watchdog
is installed fleet-wide, so every rig that ticks acts as a full boss. The
panel even says the second runner is "by mistake" — the design gap was known
(issue 091 added the beat so a second runner is *detectable*) but nothing
*enforces* a single boss, and nothing fails over when the designated
orchestrator is down.

Verdict: **yes, 3 bosses is a bug** — N watchdogs = N bosses by default.

## Decision: deterministic election, not round-robin, not raft

- **Raft** solves replication of a log; the boss has none (incidents are
  re-derived each tick from probes, state is per-rig bookkeeping). A full
  consensus protocol over ssh-probes is overkill for 4 rigs at a 10 min
  cadence.
- **Round-robin** rotates leadership even when all boxes are up, scattering
  actions across state files (the panel's "incidents and actions are kept on
  amo" breaks) and it still needs the exact same liveness detection to skip
  offline boxes. Buys nothing.
- **Election** (priority + heartbeat freshness) fits: the probes the fleet
  already exchanges every tick carry each rig's boss beat (`enabled` +
  `Heartbeat::Alive`), so the leader is a pure function of shared facts —
  every rig converges on the same leader with no vote and no extra
  round-trips. All up → amo leads. amo dies → its beat goes `Stale` after
  3 intervals (~30 min) → the next rank takes over within one tick. amo
  returns → it outranks the stand-in and reclaims. One actor in every
  scenario; a network partition elects one leader per partition, bounded by
  the same cooldowns as today.

Rank (from existing rigs.json substrate — `orchestrator`, `role`,
`accepts_jobs`): designated orchestrator → `role: "runner"` rigs → other
job rigs → rigs that take no jobs, each group alphabetical. Real fleet:
amo → bmo → 4090 → m3 (the owner's laptop leads only when nothing else
is alive). `boss: false` in a rig's watch.json stays the manual demotion
knob: a disabled rig is never a candidate.

## Fix

- [ ] `watch::elect_leader` — pure election over the probed beats
- [ ] `tick` gate — only the elected rig acts; stood-down ticks keep the
      heartbeat fresh (write `last_tick_ms`, skip all fleet actions) and
      record who they saw as leader
- [ ] `WatchState`/`BossStatus`/`BossBeat` carry `leader` (serde-defaulted,
      absent on old probes) so every rig's belief is visible and the panel
      can *verify* convergence instead of guessing
- [ ] panel: silent when exactly one beat self-claims; loud on a split
      election (Error), on legacy runners that cannot report a leader
      (Warning — the migration signal), and when nobody acts (Error);
      header names the acting rig on failover
- [ ] tests: election rank + failover, beat decode compat, panel alerts
- [ ] re-dist the new binary to amo, bmo, 4090, m3 (old binaries keep the
      old behavior until swapped; the panel names them meanwhile)

## Known limits (accepted)

- A rig that is alive but unprovable (probe fails while its mail still
  works) can double-act for one tick with the real leader; cooldowns bound
  it, the next tick re-converges.
- Failover digests land in the acting rig's `orchestrator` sink (no LLM
  runtime there) — boss wakes and escalations still work; `owner@m3`
  escalations are rig-independent.
- Handoff events always mail to `_watch@<orchestrator>`; a stood-down
  follower dropping its own `_watch` claim loses nothing.
- Only the *designated* orchestrator's death is an incident
  (`boss:heartbeat:*`); a dead non-designated stand-in self-heals through
  the election but has no repair signal — follow-up if it ever bites.
