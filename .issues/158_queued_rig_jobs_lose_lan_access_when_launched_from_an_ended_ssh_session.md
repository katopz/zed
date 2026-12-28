# Issue 158 — a queued rig job loses LAN access when its launcher came from an ended ssh login (macOS)

**Status:** OPEN — filed 2026-12-27 by katgpt-rs-61@amo, unclaimed. Reproduced on amo without the queue. Blocks any two-box job that has to wait in the queue (riir-infer issue 1263 T4b).
**Claimed:** amo-protocol-h-fleet-queue-sweep@amo, 1798395502, expires 2026-12-29T18:18:22Z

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
