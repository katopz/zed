# 148 — `rig sync` fetches `origin` with no connect bound. With bmo's Tailscale down, every run uses its full 900 s timeout, so bmo is never "empty" and the idle-rig rule (085) never fires for it

**Status:** IN PROGRESS — T1–T6 implemented in worktree `~/git/zed-i148` (uncommitted), clippy+test queued as amo job `01a2984a` (behind the s546 isolated seat); lands on green. Filed 2026-12-21 18:05 GMT+7 (amo, katgpt-rs-37). Related: 085 (idle-rig rule), 086 (rig sync), 109 (managed-idle starvation).
**Claimed:** katgpt-rs-37@amo, 1797851370, expires 2026-12-23T11:09:30Z

## Symptoms (2026-12-21, measured from amo over the TB bridge)

- The owner reported that bmo gets no work while amo's queue is jammed. amo was running an isolated Exclusive 24c seat (`2001725c`, s546 A/B, poisoned ×3) with 4 jobs queued behind it. At the same time bmo sat at load 1.4/30 with 25+ cores free.
- bmo's `jobs/done` shows `rig sync (issue 086)` (est 120 s, timeout 900 s) finishing in about 17 s through 09:17Z. **Every run from 09:27Z onward ends `timeout`** with an empty log: `17f9a6e1`, `8979e3cc`, `b3b2047d`, `85b01f8a`, `c626ba22`. Each one holds a slot for 15 min, and a new one starts a few minutes after the last ends.
- A live sample of the running sync (`71f0b664`) showed a single `git fetch --prune --quiet origin` in `~/git/riir-auth` still running at 44 s and counting.

## Root cause

1. bmo's clones point `origin` at amo's **Tailscale** address (`katopz@100.111.186.76:git/<repo>`). bmo's tailscaled is effectively down: bmo lists itself `offline`, and amo shows `relay "sin", rx 0`. A `git ls-remote origin` from bmo takes **75 s** and fails with `connect … Operation timed out`. The TB bridge (`katopz@192.168.10.1`) answers immediately, and every clone already has `bridge` and `lan` remotes that point at it.
2. `sync.rs::sync_clone_inner` runs `git fetch --prune --quiet origin` with no `ConnectTimeout`, no `BatchMode`, no reachability probe and no fallback remote. 33 clones × 75 s is about 41 min, far past the 900 s job timeout, so the job is killed before it prints its report and the log stays empty.
3. Knock-on effect (the owner's symptom): the idle-rig incident in `watch.rs` (issue 085) only fires for a rig with `running.is_empty() && queued.is_empty() && quiet`. A perpetually running 1-core housekeeping job keeps bmo non-empty and not quiet, so the watchdog never even reports bmo as idle. The rule is blind for as long as the sync keeps timing out.

Not a bug, recorded so nobody chases it: all 4 jobs queued on amo are `movable: false` and tied to amo (seal-remake source builds/gates, `~/.agent-mail/s574-*` artifacts). The hard rule against putting source on bmo means they could not re-home even if 085 fired. bmo also has one real job running (`146a54cb`, riir-rethink i074 harness, 5c).

## Fix

- [ ] T1 — Bound every fetch in `sync.rs` (and the test-clone helpers in it), following the fleet ssh law: `GIT_SSH_COMMAND="ssh -o BatchMode=yes -o ConnectTimeout=5 -o ServerAliveInterval=15 -o ServerAliveCountMax=3"` (append to an existing `GIT_SSH_COMMAND` / `core.sshCommand` rather than overwrite it).
- [ ] T2 — Probe the origin host once per run: when the first fetch against host H fails at connect, skip the other clones on H with one `fetch-failed: origin host unreachable` verdict each, instead of paying the timeout 33 times.
- [ ] T3 — Fallback remote: when `origin` cannot be reached and the clone has a `bridge` (then `lan`) remote with the same repo path, fetch from it. Then update `refs/remotes/origin/*` from it (or compare against `bridge/<default>`) so the freshness verdicts stay true. The report names the remote it used.
- [ ] T4 — Flush partial output: print each clone's line as it finishes, so a job killed at timeout still leaves a log showing where it stopped.
- [ ] T5 — Make 085 tolerant of housekeeping: when deciding whether a rig is "empty", ignore jobs flagged as housekeeping (`rig sync`), or switch the predicate to a free-cores fit (the fit check already computes `free`), so one 1-core job cannot blind the rule.
- [ ] T6 — Test: a fake origin that hangs on connect (for example a listening socket that never answers) must leave `rig sync` well under its timeout, with `bridge` fallback verdicts.

## Mitigation until fixed

Restarting Tailscale on bmo needs the GUI or sudo on bmo; that is the owner's call. Without it, every bmo `rig sync` will keep timing out.
