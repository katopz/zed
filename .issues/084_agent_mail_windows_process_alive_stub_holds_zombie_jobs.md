# Issue 084: agent-mail Windows `process_alive` is a `true` stub — dead-executor reaping, cancel service, and the child-group hold are dead code; a reboot-dead executor holds the exclusive slot until manual state surgery

**Status:** Open — filed 2026-11-30 (zed-f638da43@4090, the i1254 continuation lane). Filing the code gap found during the 1a6a9194 zombie arc (riir-infer `.issues/1254_platos_key_cross_model_transfer_cell.md`, supervision notes at 46af6a9/f047ede). Root cause pinned to source; fix sketch + test sketch below. Windows-only blast radius; unix paths are correct.

**Claimed:** zed-b15f7b38@4090, 1796005965, expires 2026-12-02T12:00Z

- [x] T1 — real Windows liveness for `process_alive` (crates/agent_mail/src/agent_mail.rs:1676): the `#[cfg(not(unix))]` stub returns `true` for EVERY pid. Replace with a real check — `OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION)` + `GetExitCodeProcess` (`STILL_ACTIVE`) via `windows-sys` (new dep; the crate is otherwise std-only, see the dep note below) or a dep-free fallback (`tasklist /FI "PID eq N" /FO CSV /NH` parse — slow, spawn-per-call, acceptable at reaper cadence). Honest false-positive direction REQUIRED: unknown stays alive (hold the reservation) is the safe default; "always alive" is the current bug, not a safe default.
- [x] T2 — same fix serves `group_alive` (jobs.rs:426, the non-unix arm delegates to the same stub): the sprint!087 F1 child-group hold branch (jobs.rs:866-880) is unreachable on Windows, so an executor that died with its child's process group still running holds the slot forever there too (the group check always reads alive; the cancel service inside that branch never runs).
- [x] T3 — kicker liveness rides the same stub (ensure_kicker, jobs.rs:941): a stale kicker.pid always reads alive on Windows, blocking new kickers until the stale pid is recycled by chance. Fixed free by T1.
- [x] T4 — unit tests on the Windows lane: spawn a child, await exit, assert process_alive(child_pid) == false; assert a known-dead pid flips the reap branch in a Mailroom fixture (the reap_only_sweep_never_takes_the_queue test shape); assert the cancel-marker branch fires for a dead-executor job whose .cancel file exists (the exact 1a6a9194 repro, fixture-sized).
- [ ] T5 — rebuild + reinstall the global binary (~/.cargo/bin/agent-mail.exe, fleet load-bearing): issue 081's 4090-rebuild lane owns the cadence; do NOT hot-swap the binary mid-queue on any rig. Post-install smoke: plant a dead-executor running job + cancel marker in a scratch HOME, run rig status/reap, assert the job finishes executor-died/cancelled.

## Evidence — the 1a6a9194 arc (2026-11-30, shikuwa/4090)

- The i1254 combined-cell driver job 01a22913-...-a6a9194 (exclusive) had its executor killed by a box OOM+reboot at 00:26:57Z (capture log silent from 00:18:26Z; executor/child pids provably absent post-boot).
- FOUR cancel passes over ~35 min — short-form + marker-rewrite from one session, 2x short-form + 1x full-id from the notify-authority session — all rc=0, none reaped: cancel_job writes the marker, but the reaper that services it sits behind the process_alive gate that always says alive.
- The zombie held the exclusive slot ~3.5 h; queued work (75882d07, 78d42af3) could not dispatch. Resolved by manual state surgery (verified no open writer, moved the running json + 3 cancel markers to jobs/running/_reaped_zombie_backup/, preserved; slot freed, queue flowed within minutes — a shared job dispatched, a new exclusive job queued). The backup dir is the evidence record; do not delete until T5's regression test replaces it.
- The wedge survived the reboot because it is a CODE gap, not in-memory state — there is no agent-mail daemon on this box; every read is a stateless CLI pass over ~/.agent-mail (which is why rig status also still rendered the zombie RUNNING from its rig-side cache after surgery — cosmetic second finding, minor, same family).

## Root cause (source-pinned)

crates/agent_mail/src/agent_mail.rs:1676:

    #[cfg(not(unix))]
    pub(crate) fn process_alive(_pid: u32) -> bool {
        true
    }

crates/agent_mail/src/jobs.rs:860 gates the entire reap branch on it:

    if crate::process_alive(record.executor_pid) {
        running.push(record.spec);
        continue;   // <- every Windows job takes this arm, forever
    }

Downstream branches that never execute on Windows: finish(record, "executor-died", ...) (the reap), the .cancel service inside the child-group hold (jobs.rs:866-880, via group_alive -> same stub at jobs.rs:426), and the stale-kicker recovery (jobs.rs:941).

## Dep note

The crate is std-only by design (its own docs; windows_task shells out to schtasks rather than linking the Task Scheduler API). The windows-sys route adds a dependency — if that is unwanted, the dep-free tasklist fallback is acceptable (reaper cadence is minutes, one spawn per dead-candidate pass). Either is fine; the stub is not.

## Prior art

069 (the schtask-residue family — same crate, Windows-path gaps; its T3 elevated sweep is still open and will see MORE residue if one-shots keep firing while jobs wedge), 072 (removed issue, git history — the i635-wakes stopgap 069's T3 cites), 081 (the 4090 agent-mail rebuild lane — owns the T5 cadence), 082 (mail wake cold start — same Windows-lane family).

## Landed (T1-T4, 2026-11-30, zed-e84c80d8@4090)

- T1 landed via the THIRD route the dep note did not list: `sysinfo` was ALREADY a crate dep (rig status enumerates with it), so `process_alive` on Windows reads the same process table — an unreadable-ACL process still reads ALIVE (the honest false-positive direction), a per-call `System` is fine at reaper cadence. No new dep; the windows-sys/tasklist sketch is superseded. The always-true stub survives only on truly unknown platforms (`not(any(unix, windows))`).
- T2: the non-unix `group_alive` arm delegates to the real `process_alive` (sysinfo has no process-group column on Windows — the hold degrades to child-pid liveness; the record's child_pid is what the runner writes). Windows twin test added for the unix group-hold test.
- BONUS beyond the sketch, both platforms: the reap sweep now SERVES an orphaned cancel marker (dead executor + dead group) as `cancelled` instead of orphaning it beside `executor-died` — the exact 1a6a9194 four-unconsumed-markers shape. Live-executor cancels were already served in the runner loop; this is the dead-executor tail. Behavior-additive (no unix test pairs marker+dead executor).
- T3: fixed free by T1 (ensure_kicker rides `process_alive`).
- T4: three Windows tests (dead-child reaps executor-died; orphan child holds then reaps; dead-executor cancel marker served as cancelled) + the exited-pid poll helper (a pid can linger in the kernel table while handles close — the hold direction is alive, so tests poll up to 5 s for the dead read). Unix-only helpers (`stranded_claim`, `backdate`) cfg-gated; `parse_lstart` cfg-gated non-Windows (dead code on Windows, found by the clippy lane).
- Gates: `cargo test -p agent_mail --lib` 110/110 green WITH the box's `AGENT_MAIL_WAKE_COMMAND` set (the posture that surfaced issue 085) and 110/110 with it cleared; `cargo clippy -p agent_mail --all-targets -- -D warnings` clean. Isolated target dir `E:/tmp/zed-i084-target` (E: at 83 GB free — above this build's needs, below the 100 GB tripwire; disclosed).
- Found en route: issue 085 (zed_wake test spawned the box's REAL configured wake command from inside `cargo test` and env-false-red) — filed and fixed same session.
- T5 build+smoke DONE: release binary built at cb6ab7b0a4 into `E:/tmp/zed-i084-target/release/agent-mail.exe` (isolated target dir; `rig status`/`probe`/`send`/`recv` exercised against a scratch `AGENT_MAIL_HOME`). The scratch-HOME dead-executor smoke PASSED — the exact 1a6a9194 repro: planted zombie (pid 999999) + cancel marker reaped `cancelled` with the marker CONSUMED; planted zombie without a marker reaped `executor-died`; `running/` empty after one probe pass (reap-on-touch). Live-pid control HELD (no false reap). Smoke fixture note: a HAND-WRITTEN record missing required `submitted_at` is silently skipped by `read_json` — plant from a real record's shape when reproducing. INSTALL pending the quiet window: the rig is back-to-back exclusive (17d807bf ~150m + two queued 150m exclusives) — no mid-queue swap per this issue's own rule and the 081 cadence; binary + target dir kept until the install lands, timed wake scheduled.
