# Issue 085: agent-mail never re-homes a queued job to an idle rig — plan 048's "Idle" rule is specified but unimplemented, and a job's rig is fixed at submit

**Status:** LANDED 2026-11-30 (this commit) — all four rows; `rig move` + `--movable/--pin` + the idle-rig incident + watchdog auto-move live in crates/agent_mail at this tip. BINARY NOTE: the fleet installs agent-mail from its own clones — the usual rebuild + ship step rides the orchestrator lane (`cargo build --release -p agent_mail`, amo first, then bmo/4090 per the binary route) before any rig actually moves a job.
**Claimed:** zed-6addfb44@amo, 1796181500, expires 2026-12-02T10:00:00+00:00
Claim scope: all four work rows — the idle-rig watchdog incident, `rig move` for queued jobs (atomic, never half-moved), the `--movable`/`--pin` submit flag, then watchdog auto-move for movable jobs — plus the tests each row names.

## The incident (2026-11-30 ~08:40Z)

- bmo ran `c8d6f9de`, an exclusive 932-guard job about 40 min in. Queued behind it: `9dfa8680`, the s109 revert gate, est 3h, a Shared job. That revert gate blocked seal-remake develop and so blocked every seal-remake gate in the fleet. The owner estimated the wait at about 8h.
- At the same moment amo was idle: 0 jobs running, 0 queued, no contender.
- Nothing in the fleet moved the job. The watchdog and boss raised no incident. It moved only after an m3 lane read `rig status`, mailed the owner of the job, and that lane ran `rig cancel bmo 9dfa8680` and resubmitted on amo by hand (now `b6ba280d`). That cost about 2 minutes of agent time; without the human prompt it would have cost hours.

## Root cause (read at origin/develop 358a55b9f2)

1. **The rule was never built.** `.plans/048_amo_orchestrator_watchdog.md` (Status DONE) specifies **"Idle: a QUIET rig while another rig has queued work it could take (resource fit, role; m3 excluded)"**. But `watch.rs::detect()` emits only `offline`, `blind`, `no-jobs-rig-busy`, `outbox`, `stalled`, `duplicate`, `drift` and `handoff` incidents. No incident compares one rig's queue against another rig's idleness. Plan 048 was closed DONE with one of its five rules missing.
2. **A job's rig is fixed at submit.** `jobs::pick_rig` is called only from `main.rs` (`rig run auto`) at submission time. A queued job is never re-evaluated. `rig set` changes the estimate tier only (the 2026-11-12 tiered-queue decree), and there is no `rig move`. So even a watchdog that noticed could do no more than mail a human-paced lane.
3. **The boss (plan 056) re-routes MAIL, not jobs.** `boss.rs` handles stuck or unanswered mail and re-fires unclaimed work. The job queue is outside its scope.

## Design constraints (why this is not just "auto-move")

- **Portability is not universal.** A job can depend on its rig. `--needs cuda` and `rig.caps` are machine-checkable. Others are not visible in the job record: the bmo binaries-only rule (no source copied to bmo), a bmo-built `/tmp` work dir, Windows PowerShell paths on the 4090, or a `--worktree` built in the rig's mirror layout. A move must be explicit-safe.
- **Exclusive jobs measure the box.** Moving a benchmark across rigs changes the measurement. Exclusive-lane jobs are never auto-moved; they are reported only.
- **Never kill a running job** (the "forward-only" compute law). Only QUEUED jobs move.
- **Same `--key` jobs** share one run, refereed by amo. A move must carry the key and not duplicate it.

## Work

- [x] **Watchdog incident `idle-rig:<quiet>:<job>`** in `watch.rs::detect()` — fires on the QUIET+empty+accepts_jobs rig vs a fitting queued Shared job whose wait-ahead (running ests + queued ests ahead; un-estimated = the 1h placeholder) exceeds `IDLE_RIG_WAIT_SECS` (30 min). Fit = pick_rig's semantics (caps ⊆ quiet rig, free cores ≥ needs.cores). Movable jobs all fire; the earliest over-threshold PINNED job fires once per pair (mail-only — ten mails for one jam is noise). Detail carries the ready-to-run `rig move` line + notify. Tests: fires once (movable, fitting); silent below threshold / cap mismatch / exclusive; pinned-once.
- [x] **`agent-mail rig move <rig> <id> <target|auto> [--force-exclusive]`** — `move_job_local` on the source rig: rename out of admission (`queue/<id>.moving`, no scheduler anywhere can admit it) → enqueue on the target (SSH `rig enqueue`, the `rig run` path) → the key's referee record re-pointed (`rig key-move`, subscribers survive; a stale-rig failure is reported, never rolled back) → drop the marker. A failed enqueue renames the job back byte-identically; a hard kill mid-move leaves visible `.moving` debris (never a double-run). Refuses: not-queued (running = forward-only), target == source, Exclusive/verify without `--force-exclusive`, unknown rig, caps mismatch, unreachable target, free-cores shortfall, `--worktree repo@sha` the target cannot resolve (asked ON the target over SSH). Tests: happy path (id/key/notify/est/movable kept; referee record follows; no debris), failed-enqueue restore, the refusal matrix byte-identical, key-move foreign-id refusal.
- [x] **A `--movable` / `--pin` submit flag** — `JobSpec.movable` (serde default false: pre-085 specs decode pinned, nothing auto-moves without opt-in). Default via `jobs::default_movable`: verify runs always pin; rig-specific markers (`/Users/`, `C:\`, `E:/`, `E:\`, `/tmp/`, a rig named in the command or cwd) pin; otherwise `auto` or Shared → movable, Exclusive-named → pin. Explicit flag wins. `JobLine` carries needs (cores/caps) + movable (serde-defaulted — older probes decode mail-only). Test: the default table.
- [x] **Auto-move** — in the watchdog's `RoundGate::Wake` arm (the same min_ticks + cooldown gates as any wake; the incident persists before anything moves): parse `idle-rig:<quiet>:<job>`, check the queued line is `movable` (from the probe snapshot), run `job_on_rig(<busy>, <id>, Move{target: quiet})`. Success: `report.moved` + a log line, and the incident self-clears on the next probe (no LLM wake — zero tokens). Refused: falls through to the ordinary wake → escalation ladder. The move is logged in the job record (`JobSpec.moved_from`) and the target's START mail carries "re-homed from <rig>" to the notify address. Exclusive jobs are NEVER auto-moved (`force: false` — reported only, per the measurement constraint).
- [x] **Re-mark plan 048:** its Status line claims DONE with the Idle rule unbuilt. Mark it "DONE except Idle (zed 085)" until the first item lands.

## Evidence

- Incident jobs: bmo `c8d6f9de` (exclusive, running); `9dfa8680` (cancelled on bmo) → amo `b6ba280d` (resubmitted by hand). Mail thread katgpt-rs-05@m3 ↔ zed-0e9c0316@m3, 2026-11-30 08:40Z.
- Code: `crates/agent_mail/src/watch.rs` (`detect()`, incident fingerprints at lines 719–860), `crates/agent_mail/src/jobs.rs:279` (`pick_rig`, its only caller is `main.rs:655`), `crates/agent_mail/src/boss.rs` (mail re-route scope).
