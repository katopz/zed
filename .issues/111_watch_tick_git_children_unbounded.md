# 111 — watch tick wedges on unbounded git children (4090: 17+ min tick, ~120 orphaned git.exe)

**Status:** OPEN — evidence measured 2026-12-09, amo session zed-6d585400, agent-mail 0.1.0 @ 3461b1a5ef on the 4090.

## What was measured

The `agent-mail-rig-watch` scheduled task (every 5 min, `rig watch --once`) produced
processes alive 6-30+ min instead of seconds. Full chain:

1. **The trigger**: `riir-refine` on the 4090 carries **1,647 pack files (4.4 GB)**
   in `.git/objects/pack` (every other `E:\git` repo is under 50 packs). A single
   `git -C E:/git/riir-refine show origin/develop:<file>` took **18 s** (measured;
   `git --version` 19 ms, a healthy repo's show 1 s — the cost is pack-walk).
2. **The tick runs dozens of git reads** (drift/residue/branch-check sweeps across
   sibling repos). At ~18 s each, one tick crawled for **17+ minutes** holding
   `watch/tick.lock`, spawning new git children as it went (observed: children at
   +17 min into the tick). `state.json` did not move; the boss lane read
   `STALE: last watchdog tick 147 min ago`.
3. **Orphan accumulation**: the 5-min cadence starts a new tick process while the
   previous one still crawls; each new tick skips on the live TickLock and exits —
   but ticks that ARE running when a session kills their parent (operator cleanup,
   the wedge-era kills) leave their git children running. One dead watch (pid
   49928, killed at ~08:10) left **~60 orphaned `git.exe` children** alive for 45+
   minutes; the machine held ~120 stray `git.exe` total, some **days old** (Dec 1,
   Dec 3, Dec 7 parents all dead).
4. Every orphan holds pack-file handles, which on Windows blocks `git gc`'s
   old-pack deletion — the fragmentation self-perpetuates.

## Root cause (two halves)

- **No timeout on the tick's git children.** The tick's probes/ssh are bounded
  (`ConnectTimeout=10`, 20 s marker deadline, `child.kill()`), but the git
  commands the tick spawns (residue sweep, branch-check) run unbounded. One slow
  repo wedges the whole fleet's boss lane.
- **No kill-tree on abandonment.** When a tick's parent dies (or is killed), its
  git children live on forever. `jobs/shell.rs::kill_tree` exists for job
  payloads; the watch tick's own children have no equivalent.

## Fix shape

1. Bound every git invocation the tick makes: `wait_timeout` (a per-command
   deadline, 60 s is generous) + `child.kill()` + kill the child tree on timeout
   (Windows: `taskkill /T /F /PID`; the `kill_tree` helper already speaks both
   platforms). A repo that cannot answer in 60 s is DOWN for the tick's purposes
   — record it as residue evidence, never block the lane on it.
2. Apply the same bound where the tick shells out for job enqueue paths that read
   repos (sync_job_spec / branch-check spec building).
3. Optional hardening: track and reap the tick's child pids in the TickLock's
   Drop so a killed tick takes its children with it (the tick.lock's stale
   sweep is the natural reap point — 10 min after a wedged tick's lock goes
   stale, sweep its recorded children).

## Operator note (this box, 2026-12-09)

`riir-refine` was consolidated by a manual `git gc` (job 01a25883 on the 4090)
and the stray `git.exe` orphans were swept by hand; the boss tick was then
measured completing in seconds. The fragmentation's origin is the twice-daily
gitsync creating packs faster than `git gc --auto` consolidates on Windows —
`gc.autoPackLimit` (default 50) should have fired long ago; on Windows the
detached auto-gc is known to die silently under concurrent invocations. Worth
watching: after the gc, re-check pack counts after a few gitsync cycles; if they
climb again, the gitsync lane needs an explicit `git gc --auto` (or a periodic
gc job) per repo.
