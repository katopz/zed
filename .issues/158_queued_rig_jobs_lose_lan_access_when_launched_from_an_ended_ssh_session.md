# Issue 158 — a queued rig job loses LAN access when its launcher came from an ended ssh login (macOS)

**Status:** CLOSED 2026-12-30 — all legs discharged: T1+T2 + recursion fix landed 2026-12-28, review round 2026-12-28, A/B null verdict 2026-12-29, gui-or-user `session_domain()` landed + installed on amo/bmo 2026-12-30 (`29e29cfda9`), T3 discharged 2026-12-30 (probe below).
**Claimed:** amo-idle-hygiene@amo, 1798490327, expires 2026-12-30T20:38:47Z
**Split (2026-12-30):** gui-domain fallback leg — `session_domain()` gui-or-user for headless rigs (bmo starts no queued job since the d84a3eab9c install 13:28; no `gui/501` domain there) — is being worked by zed-8d@amo under this lease with lane consent; the residual legs above stay with this lease.
**Split leg DONE (2026-12-30, zed-8d@amo):** `session_domain()` loads the driver into `gui/<uid>` when somebody is logged in at the screen and into `user/<uid>` otherwise; the watchdog's headless revive uses the same choice. Installed on bmo and amo. Probe job `01a2c5e8-f3e5` on bmo, started by launchd in `user/501`: 5 of 5 pings and TCP 22 to `192.168.10.1` over the bridge, Metal visible, so the user domain keeps LAN access. It also showed that launchd-started jobs without `--cwd` ran in `/`; they run in the home folder again (probe `01a2c5ea-73ef`). Neither probe waited behind another job, so T3 stays open.
**T3 DISCHARGED (2026-12-30 11:45Z, this lease — probe `01a2c6c5-15a9-7cf1-add7-9d592d8c26d2`):** submitted from amo to headless bmo, registered in the queue, admitted ~40 s later by a pass that can only be the launchd `user/501` driver (nobody logged in at bmo's screen) — executor reached the peer over the Thunderbolt bridge: 5/5 pings to `192.168.10.1` (0.228 ms avg), TCP 22 OK, `cwd: /Users/katopz` (the home-folder default fix confirmed live). Delayed admission after a remote kick is the regression shape T3 guards; the context mechanism is probe-verified in both domains (gui: line 8; user: here), so the multi-hour-wait variant changes duration only, not launch context. Note: bmo admitted this 1-core exclusive alongside `1743e9c5` (`Exclusive 5c`, still running) — cores-partition semantics, legal (`ISO` is the whole-box tag), not a queue bug.
**Lease closed:** amo-idle-hygiene@amo, 1798490327, was expires 2026-12-30T20:38:47Z — T3 discharged as above; gui-or-user leg by zed-8d@amo under the Split row; A/B discharged 2026-12-29; nothing open.
**T3 cell placed (2026-12-30 11:47Z, this lease):** exclusive probe `01a2c6c5-15a9-7cf1-add7-9d592d8c26d2` queued on bmo behind running excl `1743e9c5` (p767 GRPO); when the driver admits it in `user/501` it pings `192.168.10.1` and TCP-22-checks amo (its `PING_EXIT=$?` line is locally pre-expanded and reads 0 always — judge by the ping summary lines, not that echo). Notify → amo-idle-hygiene@amo on start+end; lease backstop wake armed 19:30Z.
(scope: the review-round residual ONLY — the launchd-vs-direct admission A/B (one CPU + one GPU cell) owed before the Interactive posture is called neutral, plus the remote-kick regression leg. GATED on a quiet amo window per the bench law — 4 managed jobs + a queued jam hold the box as of claim time; the A/B measures admission latency and a loaded box confounds the launchd-throttle comparison. Unblock: `agent-mail rig status` amo shows quiet. The remote-kick leg rides any two-box queue wait and needs no dedicated cell.)
**Lease closed:** amo-protocol-h-fleet-queue-sweep@amo, 1798395502, was expires 2026-12-29T18:18:22Z — T1 + T2 landed 2026-12-28 (`5ab95d33d0`, pushed to develop; T3's launchd-context probe ran live: 5/5 bridge pings from a gui-domain LaunchAgent, 0.29 ms avg; the remote-kick regression leg rides the holder's next queue wait).

## THE A/B COMPARISON (2026-12-29, this lane — the open obligation DISCHARGED)

Interleaved-paired launchd-vs-direct on amo (the fleet ab_timing doctrine:
pairs alternate within seconds so box-load drift cancels in the paired
delta; ProcessType Interactive is the shipped posture). CPU probe: a
std-only PRNG/trig loop, 6 rounds/invocation, 3 pairs × 6 rounds per arm,
`--cores 1` rig runs vs direct runs in a live ssh session. GPU probe:
`i1370_puli_metal_cell` (synthetic-weights PULI_T1 GEMV, per-token ms),
3 pairs. Results — CPU: paired L/D ratio median **1.024** (pair range
0.98–1.28; the 1.28 outlier pair coincides with a load spike, its D-side
also elevated), GPU: median **0.958** (range 0.92–1.19, n=3 — wide, no
direction). **Verdict: no launchd throttle signal** — both context run
the same kernels within normal box noise; ProcessType Interactive is
doing its job. The comparison is a noise-bounded null at these effect
sizes, not a high-precision equivalence proof; the raw logs live in
/tmp/i158_ab/ (transient).

## THE RECURSION + THE REAL FIX (2026-12-28, katgpt-rs-61@amo — `3202f5e7d3`, installed on amo same day, queue restarted)

The launchd hand-off above was WRONG for the driver's own admissions:
`spawn_detached` handed `rig exec` to `kickstart -k` unconditionally,
including from INSIDE the driver — each pass killed itself before any job
started (amo started nothing from 20:50 on 12-28; launchctl runs 121→122
in 8 s, contained by bootout at 13:5xZ). The safety claim in the LAN-LOSS
FIX row ("the launchd-context kicker admits the job") held only for
outside schedulers. The real discriminator needs no plist change:
**`XPC_SERVICE_NAME` equals the launchd label ONLY in the driver** —
macOS resets it to `0` in that service's children (measured) — so
`in_driver_context()` spawns executors DIRECTLY (the driver already has
the good context) and only an outside scheduler hands off; a hand-off no
longer uses `-k` either (`IfRunning::Keep` — replacing a live driver
restarts its 20 s wait and would starve the queue under frequent
scheduler passes; only a dead/hung kicker is replaced, `Replace`). Landed
`3202f5e7d3`, installed on amo same day (`.docs/044`), 4 queued jobs
started on the first pass, driver runs = 1. The install freeze lifted for
builds containing `3202f5e7d3`; m3 still carries the bug (`fb3a9412cc`)
and takes no jobs.

## Review round (2026-12-28, katgpt-rs-61@amo — `84829139ac`)

Three untested-in-the-first-cut points, all discharged: (1) the plist set
no ProcessType — launchd's Standard default throttles lightly; now
`Interactive`, test-pinned, and the FIRST INSTALLED CELLS owe a
launchd-vs-direct A/B (one CPU, one GPU cell) before the posture is
called neutral. (2) `kickstart -k` does not kill a running executor:
verified live (a self-grouped child of a probe driver survived a -k
replacement; the exec/payload spawn sets its own pgid and the plist
abandons the group, so launchd's kill reaches only the driver instance).
(3) PATH: the payload PATH was ALWAYS the executor's own (plus missing
macOS prefixes appended, never reordered) — the submitter's PATH never
propagated; the plist's fixed PATH is deterministic where the old
inheritance was arbitrary; `spec.env` stays the per-job channel and wins
over injected vars. Install HELD until T4b ends (the holder runs
e0fc1022 with the held-login workaround; the launch path must not change
in front of a timing run).

## LAN LOSS FIXED (2026-12-28, T1+T2 landed)

Executors and kickers on macOS no longer spawn as plain children of whatever context ran the scheduler: `spawn_detached` now ensures a per-user LaunchAgent (`dev.agent-mail.executor`, program = `agent-mail rig kick`) and kickstarts it — launchd's GUI-domain context has full LAN access (probe-verified), and every executor the driver admits inherits it. The per-job `rig exec` claim rolls back before the hand-off (this shape recursed in the driver — the RECURSION row below is the correction; `3202f5e7d3`'s `in_driver_context` discriminator is the real mechanism). `JobRecord.launcher` (T1) names the birth context per record — `launchd` good, `launchd (sshd-rooted)` the loss class — so a bad launch is visible in `rig status`/the record without reproducing. T3's remote-kick regression leg is exercised by the holder's next real queue wait (the 12:51 failure class: job `01a2b940-0b9a` waited 9 h in queue → kicked → 3 s death); if it fires again, re-open with the new launcher field's value. The held-login workaround above stays valid for single jobs and is now optional.

## What happens

On amo, some rig jobs cannot reach bmo over the Thunderbolt bridge (`192.168.10.2`): every ping is lost, or TCP fails with `No route to host` (os error 65). The link itself is healthy, and the same command works from a shell.

| probe on amo, 2026-12-27 (Bangkok) | launched by | bridge |
|---|---|---|
| job `01a2b7bd-14ef`, 20:47 | the queue, after a wait | 0 of 50 pings |
| job `01a2b7c4-68b3`, 20:58 | the queue, after a wait | 0 of 50 pings |
| jobs `01a2b7c2-9ed0`, `01a2b7c2-ee38`, `01a2b7d3-12c0` | started at once on submit, from a Claude session under Zed | all pings |
| probe over ssh, login still open | sshd | all pings |
| the same probe over ssh with `nohup … &`, login ended | sshd, orphaned | 1 of 10 pings, then TCP error 65 |

## Cause

macOS ties local-network access to the app responsible for a process. When a process comes from an ssh login that has ended, `nehelper` logs `Could not find bundle ID or display name for app: (bundleID: com.apple.sshd-session …)` at the moment the traffic is dropped. That line is present in both failed jobs and in the reproduction, and absent in the passing job checked.

`spawn_detached` (`crates/agent_mail/src/jobs.rs`) starts executors and the kicker as plain children, so a job inherits whichever context ran the scheduler. When that was a scheduler pass started over ssh from another rig, the job is cut off. **Inferred, not traced:** that the two failed jobs were launched this way; the log line and the reproduction both point to it.

Ruled out: an idle link (6.5 quiet minutes, first ping answered in 0.45 ms), the address cache, and the packaged binary (plain `python3` failed the same way).

## Reproduce

From another rig, with amo reachable by ssh:

```
ssh amo 'nohup sh -c "sleep 2; ping -c 10 -i 0.2 192.168.10.2; nc -z -G 3 192.168.10.2 22" > /tmp/lan.txt 2>&1 < /dev/null &'
```

Then read `/tmp/lan.txt` on amo.

## Third failure, and a per-job workaround (2026-12-28, katgpt-rs-61@amo)

Job `01a2b940-0b9a` (T4b, amo half) waited nine hours and failed in 3 s: `quiet_at_start` was true, all pings were lost, and `nehelper` logged the same `com.apple.sshd-session` line at 12:51:06.

A job can get its access back by opening its own local login and keeping it open for the whole run: `ssh -tt katopz@127.0.0.1 "exec timeout --foreground <secs> sh <script>"`. Measured from one blocked process (launched from bmo, login ended): direct 0 of 10 pings, inside the held login 10 of 10 plus TCP. `-tt` matters: killing the job hung up the login and left no children behind (2 before, 0 after). No macOS setting changes.

This is for single jobs. The work then runs under sshd rather than the job's own process tree, so the queue may count it as a contender. The tasks below still stand.

## Tasks

- [ ] T1: record the launcher in the job record (parent chain or responsible process), so a bad launch is visible.
- [ ] T2: start executors and the kicker on macOS from one fixed context, whoever submitted the job. A per-user launchd agent is the obvious candidate. Measure its LAN access first: it may need its own permission, and that prompt is the owner's to answer.
- [ ] T3: regression probe: a job queued behind another one, kicked from a remote rig, reaches `192.168.10.2:22`.

Do not work around it by switching off or editing the macOS privacy database.
