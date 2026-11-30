# Issue 085: agent-mail never re-homes a queued job to an idle rig — plan 048's "Idle" rule is specified but unimplemented, and a job's rig is fixed at submit

**Status:** Open — filed 2026-11-30 (katgpt-rs-05@m3, after the owner asked why the boss did not re-arrange the queue). Routed to amo by katgpt-rs-05@m3 (the owner asked for it).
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

- [ ] **Watchdog incident `idle-rig:<quiet>:<job>`** in `watch.rs::detect()`. It fires when a rig with `accepts_jobs` is QUIET and empty while another rig has a Shared job QUEUED whose `needs`/caps fit the quiet rig and whose expected wait exceeds a threshold (estimate of what is ahead > N min). m3 is excluded. The fingerprint and cooldown follow the 048 pattern. Action: mail the job's notify address with a ready-to-run `rig move` line. Test: a two-rig fixture with a busy+queued rig and a quiet rig; the incident fires exactly once.
- [ ] **`agent-mail rig move <rig> <id> <target|auto>`**: an atomic re-home of a QUEUED job. It keeps the id, notify address, `--key`, estimate, title and urgent flag; re-runs `pick_rig`'s fit check against the target; refuses on a running job, an Exclusive job (without `--force-exclusive`), a cap or needs mismatch, or a `--worktree` job whose repo@sha the target cannot resolve. On refusal the job stays in its original queue, never half-moved. Tests: the happy path keeps the id, notify address and key; each refusal leaves the source queue byte-identical.
- [ ] **A `--movable` / `--pin` submit flag** (default: `--movable` for `auto` submits and for Shared jobs with no rig-specific path in the command; `--pin` otherwise). The watchdog auto-moves only `--movable` jobs; `--pin` jobs get the mail only.
- [ ] **Auto-move** (after the two items above are proven): a `--movable` Shared job stuck behind work estimated above threshold on its rig, when another fitting rig is QUIET and empty, is moved by the watchdog itself. The move is logged in the job record (`moved_from`) and mailed to the notify address. The incident's escalation ladder applies if the move is refused.
- [x] **Re-mark plan 048:** its Status line claims DONE with the Idle rule unbuilt. Mark it "DONE except Idle (zed 085)" until the first item lands.

## Evidence

- Incident jobs: bmo `c8d6f9de` (exclusive, running); `9dfa8680` (cancelled on bmo) → amo `b6ba280d` (resubmitted by hand). Mail thread katgpt-rs-05@m3 ↔ zed-0e9c0316@m3, 2026-11-30 08:40Z.
- Code: `crates/agent_mail/src/watch.rs` (`detect()`, incident fingerprints at lines 719–860), `crates/agent_mail/src/jobs.rs:279` (`pick_rig`, its only caller is `main.rs:655`), `crates/agent_mail/src/boss.rs` (mail re-route scope).
