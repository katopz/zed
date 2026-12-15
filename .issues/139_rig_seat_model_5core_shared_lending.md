# Issue 139 — rig seat model: 5-core shared seats, reserved exclusive headroom, load-invariant lending

**Status:** OPEN — design adjudicated by 3-round Claude verdict (R1 REVISE → R2 AGREE on the base → R3 REVISE on the owner amendment; cap reached, every R3 reason resolved in-file with source citations, session `77550a08-546a-4b82-9ede-9c80e43723d8`); implementation tracked below
**Claimed:** zed-8763b365@amo, 1797320653, expires 2026-12-17T09:30:00+00:00

Owner ask (2026-12-15, after the i705 incident): "always lock to 5 cores for each so we can run the tasks in parallel… cap 5+5+5 for 3 exclusives and 5+5+5=15 for any shared", refined to: "the minimum exclusive is 5 core (1 slot) always reserve, and when only 1 exclusive running the remaining 2 exclusive slot can adapt temporary to shared use and leave when exclusive task coming."

## Net vs the owner's wording (state plainly — two points depart)

- "always 5 cores" → ADOPTED: `--cores` default 1.0 → **5.0** for every new booking.
- "3 concurrent exclusives" → REFUSED: the exclusive lane stays concurrency-1 for ANY kind. Exclusivity is a timing contract (box empty so latency cells measure clean), not a core budget; concurrent exclusives are the seal-sprints-240 poison class (×447).
- "remaining exclusive slots lend to shared" → ADOPTED for **load-invariant** exclusives only (they keep the seat + poison defense, drop the quiet requirement); plain exclusives keep the full-drain contract.
- "leave when exclusive task coming" → ADOPTED as the bounded drain rule (T5).
- "15 for shared" → NOT a fixed pool: fits()-driven packing with 5-core asks; per-rig shared-seat cap (default 5) + a 5-core Shared-only reserve bounds it at 25 cores on bmo.

## Source facts this design rests on (verified 2026-12-15, crates/agent_mail)

- `admit_with` (jobs.rs:1136) already packs Shared via `fits()` accumulation; default ask `cores: 1.0` (main.rs:918). The observed 1-at-a-time was the **Exclusive drain branch**: any running Exclusive returns zero admissions; an Exclusive starts only on `running.is_empty() && start.is_empty() && quiet && cooled`, then `break`s.
- `Lane` is a 2-variant lowercase serde enum, no catch-all (jobs.rs:139) → **no new variant**; the new semantics ride `#[serde(default)]` JobSpec fields (old binaries decode them absent).
- The scheduler's quiet read is `rig::contention(&[], &[])` (jobs.rs:1559), which excludes ONLY the scheduler's own tree — **running managed jobs' trees count as contenders** there. Lending therefore must pass the running jobs' roots as `exclude_trees` for the load-invariant start read; the plain-exclusive read keeps today's semantics (`running.is_empty()` makes managed exclusion moot for it).
- Contender classification already names foreign sources (sshd attribution, rig.rs:631); the poison auto-cancel keys on foreign/unmanaged processes (all five i705 kills were foreign: mediaanalysisd ×2, m3 bare-ssh cargo, amo rsync, amo bytepatch-train — i705 renewals 15–22), so managed Shared co-tenancy is compatible with the poison defense.
- Sibling arithmetic to mirror: `pick_rig` free-cores (jobs.rs:565), `blocking_axis` (jobs.rs:928), the move gate (jobs.rs:2725).

## Design v4 (resolves every round-3 blocking point + binding amendment)

1. **JobSpec fields** (all `#[serde(default)]`, no Lane change): `load_invariant: bool` (meaningful ONLY on `Lane::Exclusive`), `gpu_serial: bool` (requires explicit `needs.gpu_mem_gb > 0` at submit), `no_cap: bool` (thread-cap opt-out). One meaning for `--load-invariant`, stated: an Exclusive booking that KEEPS the seat (lane serialization + foreign-poison auto-cancel defense) and DROPS the quiet requirement (admits managed Shared co-tenants). Supersedes round-2's "refuse Exclusive + suggest Shared" — the i705 evidence (poison defense is a real reason to hold the seat) plus the owner's v3 directive.
2. **Per-rig reserve, Shared-only**: `reserve = min(5.0, cores * 0.2)` (bmo 5.0; 12-core 2.4; scales down on small rigs — no starvation), applied ONLY when no Exclusive runs (lane free). Arithmetic stated exactly, no double-count:
   - Lane free: Shared may use `cores − reserve − max(load1, reserved)`; an Exclusive (either kind) may use `cores − max(load1, reserved)` (it consumes the reserve — instant start, no drain wait).
   - Lane held by an Exclusive: reserve is NOT re-applied (concurrency-1 means no second Exclusive can start, so holding 5 cores idle would be the double-count). Shared then uses `cores − max(load1, reserved)` where `reserved` includes the running Exclusive's ask → bmo with a 5-core LI exclusive: Shared gets 25, never 20.
3. **admit_with v4 walk**:
   - Plain Exclusive running → return (full drain, unchanged).
   - LI Exclusive running → continue the walk; Shared admit via fits (lending ✓).
   - Queued Exclusive, lane held: serialized-waiting. If it (or any earlier queued Exclusive) is plain → **drain mode**: long Shared (est > `BACKFILL_MAX_EST_SECS`) stop starting; the existing short-estimate backfill wave is KEPT (round-3 amendment — deleting it would idle the box whenever foreign quiet never arrives, the 705 problem inverted). If the queued Exclusive is LI and no plain Exclusive is queued ahead → no drain; continue the walk so Shared behind it still admit (round-3 blocking point: the old `break` stalled lending).
   - Queued Exclusive, lane free: plain starts iff `running.is_empty() && start.is_empty() && quiet && cooled` (UNCHANGED); LI starts iff `quiet && cooled && needs.cores ≤ cores − max(load1, reserved)` — foreign quiet only, managed Shared allowed (this is the relaxed start condition round-3 required). Both CONTINUE the walk (LI) / break (plain, as today).
   - Shared-seat cap: per-rig `max_shared_seats` (default 5, rigs.json field `#[serde(default)]`): running + this-pass Shared count. bmo cap 5 × 5 cores = 25 = 30 − 5 reserve (the two bounds coincide).
4. **quiet re-read**: the scheduler computes ONE foreign quiet — `contention(&running_job_roots, &[]).quiet()` — where `running_job_roots` are the recorded roots of running managed jobs (the data exists on every JobRecord). Plain Exclusive still requires `running.is_empty()`, so its semantics are unchanged; LI Exclusive uses the foreign-only quiet beside Shared.
5. **Thread caps (T3), lane-scoped**: injected at spawn ONLY for Shared and LI-Exclusive bookings (NEVER plain Exclusive — a timing cell must keep its default thread environment, round-3 blocking point); NEVER override a var the submitter set (injection lands BEFORE `command.envs(&spec.env)`, and argv `NAME=VALUE` env forms win over everything — documented); opt-out `--no-cap`. Vars (each = `floor(needs.cores).max(1)`, only when absent): `CARGO_BUILD_JOBS`, `RAYON_NUM_THREADS`, `OMP_NUM_THREADS`, `MAKEFLAGS` (`-jN`), `VECLIB_MAXIMUM_THREADS`, `OPENBLAS_NUM_THREADS`, `MKL_NUM_THREADS` (round-3: Accelerate ignores OMP; without the extra vars the cap misses the native/accelerate class). Honest disclosure, carried in help + the job log header + `RunEnvironment` (new `#[serde(default)] thread_caps` field): a job whose libraries ignore these vars is NOT capped; thread count can change float reduction order — a job that needs its own order sets its own vars explicitly and wins.
6. **Servability refusals at submit** (mirror `ensure_gpu_ask_servable`): Shared or LI booking with `needs.cores > rig.cores − reserve(rig)` → refuse naming both numbers; `--gpu-serial` without `--gpu-mem > 0` → refuse (explicit GPU declaration only — round-3: a Metal job that omits the ask must not pile onto the GPU).
7. **GpuSerial**: serialized among gpu_serial jobs (one at a time), admits beside Shared (CPU-shared), never a Lane variant; GPU timing cells still book Exclusive.
8. **Grandfather + migration** (round-3): queued specs keep their recorded needs (serde defaults); per-rig defaults (not bmo-only); CLI usage doc synced in the same commit.
9. **Deploy law** (round-3): atomic-rename swaps (never in-place overwrite — the old inode must live while running jobs hold it); confirm running jobs survive the swap; serde-default fields keep un-swapped rigs decoding new specs.

## Tasks

- [x] T1 — source discovery (recorded above; no re-done work): packing exists, default ask 1.0, drain branch located, quiet probe semantics traced, Lane serde shape confirmed.
- [ ] T2 — `--cores` default 5.0; per-rig `max_shared_seats` (default 5) + reserve arithmetic in `fits`/`blocking_axis`/`pick_rig`/move-gate; capacity render shows reserved/seats.
- [ ] T3 — thread-cap injection (vars per §5) + `--no-cap` + log/provenance record.
- [ ] T4 — `gpu_serial` field + submit refusals + serialization gate.
- [ ] T5 — drain-before-plain-exclusive (head + next-admissible trigger, long-Shared skip, short backfill KEPT, wait bounded by running jobs' `--timeout`, starvation render names it).
- [ ] T6 — `rig set` reclass for QUEUED jobs: `--cores/--mem/--lane/--load-invariant/--gpu-serial`; running-job reclass (observed-usage seat ask, disclosed uncapped) is a FOLLOW-UP task, not this landing.
- [ ] T7 — `--load-invariant` CLI on rig run; per-rig default `--mem` handling unchanged (`--mem` still defaults 1.0 but the render shows reservations; a required-mem flag-day is deliberately NOT in this landing — round-3 grandfather rule).
- [ ] T8 — mis-classification hint (low CPU >1h on an Exclusive; GPU-util axis best-effort investigation, CPU-only disclosure if macOS yields no sudo-free probe) — FOLLOW-UP lane.
- [ ] T9 — measured acceptance on bmo (NOT compile-only): (a) ≥2 Shared jobs packed with visible thread caps + the reserve respected under load; (b) an LI exclusive admits Shared beside it and a queued plain exclusive triggers bounded drain; (c) reclass round trip on a queued job; plus the i1332 arm core-scaling cell (does a 10M arm at `--cores 8` lose <10% vs 30 cores? pre-register the bar before the run) before any of the six 2d4h arms re-books Shared.

## Verdict record

- R1 REVISE: packing premise must be source-verified (done — T1); 3 concurrent exclusives refused; GPU seat dimension demanded; admission policy demanded; taskpolicy caps nothing → env injection; reclass verb demanded; "705 was mis-classified" withdrawn (it was poison defense, i705 renewal-25); T4 hint must be GPU-aware; the 6 × 2d4h arms are IN scope; `--mem` per seat; boss acceptance = measured on bmo.
- R2 AGREE (base): spot-checked main.rs 918 / fits / admit_with; binding: seat cap 5 default (not optional) or CPU_HEADROOM; T5 trigger = head + next-admissible; T5 bounds = timeouts; env list + Accelerate vars; GpuSerial explicit declaration; reclass merges --force-shared into --load-invariant; grandfather + per-rig defaults + docs sync; refusal rests on the timing contract alone; 705 was booked Exclusive as poison defense — both stated.
- R3 REVISE (owner amendment) — cap reached; every reason resolved in §Design v4: reserve arithmetic (no double-count, lane-free-only), LI start condition relaxed (the old condition made the reserve worthless), queued-LI break stall fixed, one meaning for --load-invariant, env injection lane-scoped + no-override + opt-out + provenance, serde-default fields instead of a Lane variant (plus same-wave swaps), quiet probe traced (managed trees counted — the exclude-trees fix), reserve per-rig/Shared-only/servability, short backfill kept, drain bound = timeouts, atomic-rename swaps.
