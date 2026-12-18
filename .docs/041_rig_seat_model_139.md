# 041 — rig seat model: 5-core shared seats, reserved exclusive headroom, load-invariant lending

**Status:** CLOSED 2026-12-15 — implementation + live acceptance + close-out (eb895516fd); issue 139 fixed and its file removed (full record at d259639054: `git show d259639054:.issues/139_rig_seat_model_5core_shared_lending.md`). The archived issue cites the pre-rebase hash b32fef7b43, which is eb895516fd on develop.

## Addendum — the isolation flip (owner decree 2026-12-17)

The live amo panel ran one plain-exclusive bench (5c) on a 30-core box at
load 5.5/30 for its whole 2h30m cell with 6 jobs queued, and the queued
plain exclusives behind it would have re-frozen the box one-5-core-job-
at-a-time for ~8h. Verdict-called (REVISE r1 → revisions applied): the
default flipped — **utilization is the default, isolation is the opt-out**.

- `JobSpec.isolated: Option<bool>` (+ `--isolated` on `rig run` and the
  `rig set`/`set-local` reclass): `Some(true)` = the verbatim old plain
  contract (full-box drain while it runs or waits, empty+quiet start,
  never thread-capped). `Some(false)` = the lending seat (old LI behavior:
  lane serialization + foreign-poison defense, shared admits beside it,
  thread-capped).
- `None` = pre-flip record, grandfathered BY POSITION: RUNNING `None`
  decodes isolated (a cell that started under the old contract keeps its
  silence regardless of swap timing), QUEUED `None` decodes lending (the
  flip applies to already-queued jobs). New submits always write an
  explicit value. `--load-invariant` stays parsed as a deprecated alias.
- Drain/starvation narrow to isolated-only (`drain_reason`,
  `starves_while_not_quiet(job, isolated_ahead)` — the walk-state param
  mirrors `admit_with`).
- (Superseded the same evening — lending seats now fill `max_exclusive_seats`, default 3; see the next addendum.) Lane serialization stays concurrency-1 for all exclusive kinds, and the
  admit walk now sets `lane_held` when it admits an exclusive (two queued
  lending exclusives no longer co-start — a pre-existing staleness bug the
  flip made common-path; pinned by test).
- Evidence markers (the verdict's silent-fidelity-loss fix): a lending
  exclusive samples its managed Shared co-tenants each poison probe into
  `JobRecord.co_tenants_peak`, and the end mail carries `LENT: lending
  seat — up to N co-tenant(s) ... timing NOT guaranteed`. The poison probe
  excludes managed trees by design, so co-tenant contamination is NOT
  flagged as poison — the marker is the disclosure.
- Timing cells MUST book `--isolated` going forward. Correctness-class
  exclusives (destructive/cache-wiping work that needs the box untouched,
  e.g. `git worktree remove` cleanups) also book `--isolated`. Caller
  sweep flagged: calibration-gate + optimize-game skills (katgpt-rs) book
  `--exclusive` timing cells → update to `--isolated`; leftover-sweep
  sweeps are utilization-tolerant → default lending fine.
- **Incident, first 16 s of the flip (zed-7f6ce1b5@amo, 04:08Z):** the
  i1327 bmo seat `2a8b256a` started post-swap through the execute_job
  stamp → LENDING, and an unmanaged bytepatch-train+cargo storm (the r17
  poison class, riir-ai i1329) struck ×3 **16 s after seat start** —
  before the owner's reclass could land (their fallback assumed a pre-swap
  start = grandfathered quiet; a post-swap start is stamped lending).
  Owner cancelled at 04:08:53Z and rebooked ISO (`01a28231-635c`).
  Lessons, both recorded in the end-mail marker design: (1) bench-class
  seats must be ISO FROM BOOKING — a queued timing cell left as None is a
  live trap until its owner reclasses/rebooks, and the swap-landing mail
  to each lane is the forcing function; (2) lending seats disclose, not
  shield — foreign poison still flags (managed co-tenants never do), and
  the LENT line plus `co_tenants_peak` tell the adjudicator the numbers
  are not timing-grade.
- Deploy: bin-only atomic swap, amo first (running cells grandfathered —
  swap timing no longer matters), then bmo; 4090/m3 at next sync (old
  binary rewrites of a record DROP the unknown field → an isolated job
  reclassed cross-rig against an old binary silently downgrades to
  lending: keep the window short). Verdict session b18b314f.

## Addendum — exclusive seats + drain-horizon backfill (owner, 2026-12-17 evening)

Live amo panel: one urgent 1h Shared job running, an isolated 8m exclusive
at the head, a 15m Shared job queued behind it — 25 cores idle. Two defects:

- **Isolated head `break`** — with the lane free, an isolated exclusive that
  could not start (box not empty) `break`-ed the walk, so even short Shared
  jobs never backfilled, while `drain_reason` claimed "≤30m still backfill".
  Fix = EASY backfill: `AdmitPolicy.drain_horizon_secs` = max over running
  jobs of `est − elapsed` (placeholder when un-estimated, saturating 0).
  Behind a waiting isolated exclusive, a job with a DECLARED estimate ≤ the
  horizon starts (it ends before the drain does, so the isolated start is
  never delayed); long/un-estimated jobs hold. No horizon → old `break`.
- **Lending lane concurrency-1** — the owner wants 5+5+5 cores of
  exclusives beside 5+5+5 of shared. Lending exclusives are co-tenant
  tolerant by contract, so they now lend to each other: `max_exclusive_seats`
  (rigs.json, default `DEFAULT_MAX_EXCLUSIVE_SEATS = 3`) replaces the
  `!lane_held` gate. Isolated seats keep the empty-box start; a running
  isolated seat still freezes the box. `max_exclusive_seats: 1` restores the
  old lane.

Tests: `utilization_lending_exclusives_fill_their_seats`,
`drain_horizon_backfills_jobs_that_finish_before_the_running_set` (+3
re-pinned lane-serialization asserts). 356/356 lib.

Deploy (2026-12-17 23:3xZ, zed-53@amo): agent-mail rebuilt and swapped on
all four rigs — amo/bmo/m3 one arm64 build at `8a3b094432` (5669656 B,
atomic `.new`+`mv`; m3 previous kept as `agent-mail.prev-r3`); 4090 native
build at `bfdea38548` via rig job `858ef6ae` (`cargo +1.98.1 build --release
--target-dir E:/zed-target-agentmail`, 6227456 B), swapped by renaming the
running exe to `agent-mail.prev-r3.exe` (Windows allows renaming a running
image, so supervising runners/hooks kept running). Trap: the pre-fix 4090
binary spawned a `NAME=VALUE` argv prefix as the program (os error 123) — use
cargo flags, not env prefixes, for 4090 jobs. The stale 04:34Z
`agent-mail.new.exe` stage there predates dd101689ec: never swap it in.
Zed Dev app: r1 `f6af52a6` died on a develop build break (`c99c2fe957` made `JobAction::Cancel` a struct variant; rig_panel fixed in `6dfa27145d`); r2 `490e1fe8` built + installed the bundle from `cf2b089341` (carries the seat wording and `OVER EST (real …)`; its exit 1 is the known cosmetic `mv … dmg/` line, which skipped the chained swap); hot-swap job `c2dc6` relaunched Zed Dev 2026-12-18 09:30 local (pid 6919), 3/3 recent threads resumed, 18 resume on their next mail (issue 099). Chain the swap with `;` or a separate job, never `&&` after `bundle-mac -i`.

4090 Desktop zed.exe (2026-12-18 04:5xZ, zed-9d@amo, handoff from zed-5d): rig job `dd7f3d59` built `zed.exe` release at the develop tip of `faa4e23a5f` (74m40s, exit 0; carries the seat wording, `OVER EST (real …)` and the rig_panel fix); the running image was renamed to `Desktop\zed.prev.exe` (377102336 B, 2026-11-24 build) and the new one copied to `Desktop\zed.exe` (379834368 B, marker verified); running Zed pid 14876 left untouched — the owner relaunches; `E:\zed-target-zedexe` removed (E: 223 GB free). Does not yet carry issue 143 (`dae699f489`).

## Addendum — overrun reads the honest estimate; boss:overrun (2026-12-18)

bmo incident: isolated seat `3c79b598` (riir-infer i1327 r4) held the box
4h53m at load 1.1 with two jobs queued behind it. Every local leg failed in
its first two minutes (listeners killed by memory pressure from a co-booked
~68 GB drain), and Stage X waited on an amo client that was never booked —
the owner's book-amo wake keyed on a START mail, which is fyi-class (no
wake). The low-priority demote had rewritten the estimate to 3d (real 4h),
so no "over est" showed, and the boss had no overrun rule. Cancelled by
zed-53@amo with evidence mailed; the owner's fixes are riir-infer
`85d8a1ca` and both r5 seats are now booked together.

Fix `da5817d86f`: `JobLine::honest_est_secs`/`overran` (base estimate
wins); `rig status` running rows carry `OVER EST (real …)`, the panel shows
`est 3d (real 4h)`; new `boss:overrun:<rig>` incident for a running ISOLATED
seat past its honest estimate with work queued behind — the woken agent
cancels only on dead-run evidence. Lesson for choreographies: never gate a
peer booking on a START mail (fyi, no wake); book every seat of a
multi-rig cell together.

## What shipped

`crates/agent_mail` admission + spawn + CLI (commits `c4d2d44a31` impl, `4bcc98988f`/`74e13ecc8d`/`a338b4965c` records; binaries swapped bin-only atomic-rename on amo + bmo, 2026-12-15):

- **5-core default ask** — `rig run --cores` default 1.0 → 5.0 (grandfather: queued specs keep their recorded needs via serde defaults).
- **Shared-only reserve** — `fits()` refuses the last `min(5.0, cores*20%)` cores while the exclusive lane is FREE; an Exclusive consumes the reserve (instant start, no drain wait). No double-count: while an exclusive RUNS the reserve releases to Shared (bmo lends 25, never 20). Mirrored in `blocking_axis`, `pick_rig`, the move gate.
- **Load-invariant lending** — `--exclusive --load-invariant` keeps the seat (lane serialization + foreign-poison auto-cancel) and DROPS the quiet requirement: managed Shared jobs admit beside it; it starts into the reserve beside them. Plain Exclusive = full drain, verbatim timing contract. Serde-default fields, never a `Lane` variant (old binaries decode absent).
- **Drain-before-plain-exclusive** — a plain exclusive at the queue head stops LONG Shared starts; short backfill (T7c) stays; running jobs finish, never killed; wait bounded by `--timeout`s.
- **Thread caps** — spawn injects `CARGO_BUILD_JOBS/RAYON/OMP/VECLIB/OPENBLAS/MKL = floor(--cores)`, `MAKEFLAGS=-jN`, on Shared + LI bookings only (never plain Exclusive); submitter-set vars win; `--no-cap` opts out; caps logged (`# thread-caps:` header) + recorded in `RunEnvironment.thread_caps`.
- **GpuSerial** — one gpu-serial seat at a time beside Shared CPU flow; requires explicit `--gpu-mem > 0`.
- **Reclass** — `rig set-local --cores/--mem/--shared|--exclusive/--load-invariant/--gpu-serial` on QUEUED jobs (cross-box `rig set` wire stays seats=false for old-binary compat; JobAction::Set widening = the known small follow-up).

## Live acceptance (T9, measured on bmo 2026-12-15)

- 5-job pack: LI seat + 4 Shared concurrent (grandfathered press, i705 chunk3 at the shared/3-core posture, two probes); thread-caps headers + `environment.thread_caps` recorded; `quiet_at_start: false` on the LI seat.
- LI seat took POISONED ×1 (unattributed local cargo wave, argv captured per sprint!509), decide-window KEPT, kept lending while struck.
- Reclass round trip on a live queued spec (5.0→3.0→5.0); wrong-lane reclass refused typed.
- Downstream: the i1332 lane measured its scaling knee (c\*=8) THROUGH the seat model and re-booked its six 2d4h arms `--shared --cores 8 --est 12h` — ≈264 box-hours returned to multiplexing.

## Close-out (eb895516fd)

- Remote seat reclass — `JobAction::Set { seats: SeatReclass }`: `rig set` forwards seat flags only when set (estimate-only sets unchanged for pre-139 targets; seat flags against one refuse loud). Reclass re-checks reserve servability.
- T8 mis-classification hint — Exclusive/GPU-serial ≥ 1 h at mean job-tree CPU < 50% → one-shot log line + record field + FYI mail + `HINT low-cpu` render. CPU-only, disclosed (no sudo-free macOS GPU probe).
- Drain arms at the next-admissible plain exclusive (not only the head); `drain_reason` + seat columns in `rig status`.
- Still deferred: running-job reclass (observed-usage seat ask); 4090/m3 binary swaps at next sync.

## Addendum — foreign contention stops idling the box (owner 2026-12-18)

amo panel: 1 managed 1-core job running at load 3.6/30, 14 queued (5
exclusives), none starting. Two causes, both scheduler-side:

- **A 1-core foreign process vetoed every exclusive.** `plan494_t4ab_cell`
  (unmanaged, riir-train) made the box not quiet; lending seats required
  foreign quiet, and a running lending seat was poisoned (auto-cancel after
  the decide window) by any foreign process. Fixed: a lending seat starts
  beside foreign work when its ask fits `cores - max(load1, reserve)`, and
  foreign processes beside a running lending seat land in
  `poison_tolerated` (disclosed, never mailed or cancelled). Isolated
  seats keep the full foreign-poison contract.
- **An isolated head drained a queue it could not start behind.** While
  foreign contention lasts the isolated seat cannot start, so draining
  managed work only idled cores. It now lets the queue flow for
  `ISOLATED_FOREIGN_GRACE_SECS` (1h) from submission, then the drain arms
  as before (no starvation under constant foreign churn). `rig status`
  says so instead of "drain".
- **An overrun running job zeroed the drain horizon**, freezing every
  backfill behind a 45 s job 4 min over. Past its estimate a job now
  counts `DRAIN_OVERRUN_HORIZON_SECS` (15m) remaining.

Noise answer: the core cap and the injected thread caps
(`CARGO_BUILD_JOBS`/`RAYON_NUM_THREADS`/`OMP_NUM_THREADS`) already keep a
lending seat's cores to itself; the residue is shared memory bandwidth,
cache and thermals, a few percent at most. Isolation is for cells whose
pass margin is inside that (i289: 8% measured against a 10% ceiling,
batched into one drain, `739bf7cf`); everything else books lending.

Deploy `a5de400344`: amo, bmo, m3 via atomic `.new` + `mv`; 4090 built by
rig job `f7a0c82e` (first try `816281ec` lost the GitHub pipe mid-pull),
rename-swapped (old kept as `agent-mail.prev-r5.exe`), build dir removed.
