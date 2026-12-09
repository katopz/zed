# Issue 111 — Windows boss lane strangled: orphaned refresh_origins fetches accumulate, tick.lock corpse loop, watch task never completes
**Status:** PARTIAL — T1/T2/T3 + T5 probe guard landed 60b374761f (zed-17@amo, 2026-12-09); T5 janitor resolved by time (the session-0 pile is gone; git.exe census 0 at 03:05Z) and T4 in progress: gitsync gc pass + S4U fetch experiment running (zed-c5bf681b@amo).
**Status tail:** Duplicate-numbered sibling `111_watch_tick_git_children_unbounded.md` folded in and closed (same fix).
**Claimed:** zed-c5bf681b@amo, 1796786328, expires 2026-12-11T03:30:00Z

## Measured basis (4090 `SHIKUWA`, 2026-12-09 00:34–01:35Z probes)

- The 4090's boss panel has said STALE for days: `5 tick(s) total`, `last tick` fixed at 2026-12-08 22:17:01Z across every probe, `state.json` mtime frozen at 7:34:04 local (00:34Z, an sshd-spawned manual tick) — the scheduled 5-min watch (`\agent-mail-rig-watch`, bat → `agent-mail rig watch --once`, start 15:37 Dec 8) has completed ~no ticks since wiring.
- **99 orphaned `git.exe` processes** on the box (probe 01:35Z), grouped by command line: `git -C E:\git\riir-train fetch origin develop` (the [`refresh_origins`] fetch line verbatim, cmd-wrapper double shape), `fetch origin` variants; oldest processes started **2026-12-01 14:44** and **2026-12-02 10:35** with orphaned parent chains (their spawning agent-mail is long dead).
- `tick.lock` corpses recur at on-grid mtimes (7:37:01, 8:02:01, 8:27:01 local): a scheduled instance acquires, hangs in the fetch phase, dies hard (no `Drop`) → the corpse blocks the next acquires until mtime-age > `TICK_LOCK_STALE` (10 min) → cleared-and-refilled; manual `rig watch --once` under sshd exits 0 **silently** (default report) while a young lock stands, or hangs and dies with the sshd session.
- Corollary on the same box: a `git gc` pid has held the gc lock for days (a sibling `riir-refine git gc` job failed with `fatal: gc is already running on machine 'shikuwa' pid 61936`) — `git fetch` chains that trip `gc --auto` block on it, which is the likely hang mechanism feeding the orphan pile.

## Gap (three defects, one visible symptom)

- [x] **T1 — refresh_origins leaks its fetch children.** The 10 s `recv_timeout` bound abandons the receiver but the spawned `git fetch` runs on unbounded; over days the pile hits three digits. Kill-on-timeout (pid handle + kill on the receiver path, or `wait_timeout` + kill-on-drop) — the `is_ok_and(status.success())` result for an abandoned child must also be `false`, not silently skipped.
- [x] **T2 — a hard-killed tick's tick.lock corpse needs a liveness check, not just mtime.** Write pid + timestamp into the lock; on acquire, treat stale when mtime-age exceeds `TICK_LOCK_STALE` **or** the recorded pid is provably dead (Windows: `OpenProcess`/`GetExitCodeProcess` or `tasklist` probe). Today a corpse below 10 min silently bounces every manual tick (the silent `exit 0` default report reads as "nothing to do" — indistinguishable from healthy).
- [x] **T3 — the silent bounce must say why.** When `TickLock::acquire` returns `None`, `rig watch --once` should print one stderr line (`tick skipped: lock held by pid X, age Ys`) so a human or agent probing the lane does not re-run blind.
- [ ] **T4 — Windows watch posture.** The task is Interactive-only (runs only while someone is logged in; scheduler refusals `0x800710E0` when headless) — the fleet's heavy rig spends most of its life with no boss/watchdog lane. Options need an owner credential decision (stored-password task vs S4U — S4U tokens cannot reach the network, so `git fetch` would fail again); until then the bat should at least set `AGENT_MAIL_BOSS_SKIP_FETCH=1`-style degrade (skip the fetch phase, scan local state — T12's pre-fetch behavior) so ticks complete cheaply instead of hanging.
- [-] **T5 — janitor + visibility.** One bounded cleanup for the current 99-process pile (kill fetch children whose parent is dead), and a probe-side guard: `rig probe`'s heavy-process census should surface a runaway `git.exe` count as a not-quiet contender class so the next pile is visible within a day, not discovered by a failed `git gc`.

## Landed (60b374761f)

- T1: `bounded::output` runs a child in its own process group (unix) / `taskkill /T /F` (windows) and kills the tree at the deadline; `refresh_origins` fetches are bounded at 30 s (killed, not abandoned), `origin_or_local_text` reads at 5 s (a slow repo then reads the working tree for the 10-min refresh window — the 1,647-pack 18 s-per-read crawl), sync/branch_upkeep git steps at 10 min (one shared `bounded::git`).
- T2: `tick.lock` carries its holder's pid; a dead holder is reclaimed at once, a pid-less (older build) lock still waits out the 10-min mtime bound.
- T3: a skipped tick prints `[watch] tick skipped: lock held by pid X, age Ys` on stderr.
- T5: the probe's not-quiet reasons carry `N git processes (likely orphaned)` at ≥24 `git` processes outside the job trees.

- T5 janitor NOT done: janitor jobs 01a25888-a4d1 and 01a25889-28f7 on the 4090 (2026-12-09 ~09:01 local) found 96 `git.exe`, 33 orphan roots (dead parent, >30 min), and every `Stop-Process`/`taskkill` returned **Access is denied** — the roots are session-0 processes with an unreadable owner, created 07:47:07 local, i.e. an ELEVATED/SYSTEM spawner (likely the `gitsync` scheduled task), not the user-level watch tick. The job account (`SHIKUWA\katop`, session 1, non-elevated) cannot reap them; needs an elevated kill (admin PowerShell on the box, or a reboot) and a bounded fetch in the gitsync script itself.

## Records

- Fix lane context: i109 follow-ups (6020a23848 task residue, 3461b1a5ef 30-min exec trigger window) — same box, sibling lane, disjoint defect class (those fix job-task residue; this is the boss/watch fetch phase).
- Probe evidence: `C:\Users\katop\probe_git.ps1` on the 4090 (git census by command line + pid/ppid/creation); watch dir listing (`tick.lock` mtimes 7:37:01 / 8:02:01 / 8:27:01 local; `state.json` mtime 7:34:04, `last_tick_ms` frozen).
- 4090-side route: the standing-slot lane (riir-infer i1276 route line) should claim the box-side wiring (T4 bat degrade + task posture); agent_mail code (T1–T3, T5) is zed-side.
