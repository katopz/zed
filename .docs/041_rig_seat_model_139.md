# 041 — rig seat model: 5-core shared seats, reserved exclusive headroom, load-invariant lending

**Status:** CLOSED 2026-12-15 — implementation + live acceptance + close-out (eb895516fd); issue 139 fixed and its file removed (full record at d259639054: `git show d259639054:.issues/139_rig_seat_model_5core_shared_lending.md`). The archived issue cites the pre-rebase hash b32fef7b43, which is eb895516fd on develop.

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
