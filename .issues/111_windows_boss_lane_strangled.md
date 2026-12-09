# Issue 111 — Windows boss lane strangled: orphaned refresh_origins fetches accumulate, tick.lock corpse loop, watch task never completes
**Status:** OPEN — filed 2026-12-09 from the live 4090 incident (amo probe session zed-6d585400@amo); fleet-hardening, unclaimed; complements the i109 follow-up lane (6020a23848, 3461b1a5ef) which fixed task residue but not this class.

## Measured basis (4090 `SHIKUWA`, 2026-12-09 00:34–01:35Z probes)

- The 4090's boss panel has said STALE for days: `5 tick(s) total`, `last tick` fixed at 2026-12-08 22:17:01Z across every probe, `state.json` mtime frozen at 7:34:04 local (00:34Z, an sshd-spawned manual tick) — the scheduled 5-min watch (`\agent-mail-rig-watch`, bat → `agent-mail rig watch --once`, start 15:37 Dec 8) has completed ~no ticks since wiring.
- **99 orphaned `git.exe` processes** on the box (probe 01:35Z), grouped by command line: `git -C E:\git\riir-train fetch origin develop` (the [`refresh_origins`] fetch line verbatim, cmd-wrapper double shape), `fetch origin` variants; oldest processes started **2026-12-01 14:44** and **2026-12-02 10:35** with orphaned parent chains (their spawning agent-mail is long dead).
- `tick.lock` corpses recur at on-grid mtimes (7:37:01, 8:02:01, 8:27:01 local): a scheduled instance acquires, hangs in the fetch phase, dies hard (no `Drop`) → the corpse blocks the next acquires until mtime-age > `TICK_LOCK_STALE` (10 min) → cleared-and-refilled; manual `rig watch --once` under sshd exits 0 **silently** (default report) while a young lock stands, or hangs and dies with the sshd session.
- Corollary on the same box: a `git gc` pid has held the gc lock for days (a sibling `riir-refine git gc` job failed with `fatal: gc is already running on machine 'shikuwa' pid 61936`) — `git fetch` chains that trip `gc --auto` block on it, which is the likely hang mechanism feeding the orphan pile.

## Gap (three defects, one visible symptom)

- [ ] **T1 — refresh_origins leaks its fetch children.** The 10 s `recv_timeout` bound abandons the receiver but the spawned `git fetch` runs on unbounded; over days the pile hits three digits. Kill-on-timeout (pid handle + kill on the receiver path, or `wait_timeout` + kill-on-drop) — the `is_ok_and(status.success())` result for an abandoned child must also be `false`, not silently skipped.
- [ ] **T2 — a hard-killed tick's tick.lock corpse needs a liveness check, not just mtime.** Write pid + timestamp into the lock; on acquire, treat stale when mtime-age exceeds `TICK_LOCK_STALE` **or** the recorded pid is provably dead (Windows: `OpenProcess`/`GetExitCodeProcess` or `tasklist` probe). Today a corpse below 10 min silently bounces every manual tick (the silent `exit 0` default report reads as "nothing to do" — indistinguishable from healthy).
- [ ] **T3 — the silent bounce must say why.** When `TickLock::acquire` returns `None`, `rig watch --once` should print one stderr line (`tick skipped: lock held by pid X, age Ys`) so a human or agent probing the lane does not re-run blind.
- [ ] **T4 — Windows watch posture.** The task is Interactive-only (runs only while someone is logged in; scheduler refusals `0x800710E0` when headless) — the fleet's heavy rig spends most of its life with no boss/watchdog lane. Options need an owner credential decision (stored-password task vs S4U — S4U tokens cannot reach the network, so `git fetch` would fail again); until then the bat should at least set `AGENT_MAIL_BOSS_SKIP_FETCH=1`-style degrade (skip the fetch phase, scan local state — T12's pre-fetch behavior) so ticks complete cheaply instead of hanging.
- [ ] **T5 — janitor + visibility.** One bounded cleanup for the current 99-process pile (kill fetch children whose parent is dead), and a probe-side guard: `rig probe`'s heavy-process census should surface a runaway `git.exe` count as a not-quiet contender class so the next pile is visible within a day, not discovered by a failed `git gc`.

## Records

- Fix lane context: i109 follow-ups (6020a23848 task residue, 3461b1a5ef 30-min exec trigger window) — same box, sibling lane, disjoint defect class (those fix job-task residue; this is the boss/watch fetch phase).
- Probe evidence: `C:\Users\katop\probe_git.ps1` on the 4090 (git census by command line + pid/ppid/creation); watch dir listing (`tick.lock` mtimes 7:37:01 / 8:02:01 / 8:27:01 local; `state.json` mtime 7:34:04, `last_tick_ms` frozen).
- 4090-side route: the standing-slot lane (riir-infer i1276 route line) should claim the box-side wiring (T4 bat degrade + task posture); agent_mail code (T1–T3, T5) is zed-side.
