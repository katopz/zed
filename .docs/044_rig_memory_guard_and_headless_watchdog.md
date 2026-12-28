# 044 — Rig memory guard and headless watchdog
**Status:** landed 2026-12-27 (amo). Deploys are listed at the end.

## What happened (bmo, 2026-12-27, GMT+7)

- 03:16 and 04:26: kernel panic, `watchdog timeout: no checkins from watchdogd`. In both reports the largest process was `i1243_trace_harvest`, 85.9 GB and 76.1 GB resident on a 96 GB rig. The first panic also killed jobs `21f0bbee` and `f15dca20`.
- macOS reported `memoryPressure: false` both times and still held about 18 GB of inactive pages, which `memory_free_gb` counts as free. Free memory is not a usable trigger.
- After each reboot nobody was logged in, so the LaunchAgent watchdog never loaded: no ticks for 65 minutes and no outbox flush for 14 hours, and no incident, because the heartbeat alarm covered the designated orchestrator only.

## What changed

- **Memory guard** (`memory_kill_limit_gb`, macOS/Linux): the executor reads its job's process tree every 2 s and kills it past 75% of the rig's memory. `--mem` above that raises the limit, up to 90%. The job ends `failed` with a `# class: memory guard` line in its log and end mail. `--mem` was, and still is, the admission figure.
- **Alarm**: a job-taking rig whose watchdog has ticked before and stopped raises `boss:heartbeat:<rig>`.
- **Self-heal** (`revive_headless_watchdog`): any probe of a macOS rig that has ticked before and has no GUI session checks the job is loaded (about 5 ms) and, if not, bootstraps the plist into `user/<uid>`. The plist needs `LimitLoadToSessionType` to include `Background`; `rig watch --install` now writes it.

## Limits

- `Background` alone does NOT load the agent at boot: measured on bmo after the 04:26 reboot. The rig stays dark until the first peer probe reaches it, which the acting boss sends every tick (about 10 minutes). Loading at boot needs a root LaunchDaemon or auto-login, and both need the owner's password.
- The guard has no Windows arm: the process table there costs about 300 ms a read.
- The guard was exercised end to end with a lowered limit (killed in 3 s, no leftover child, a normal job unaffected), not with a real 72 GB allocation.

## Deploys

- **amo, bmo** 2026-12-27 04:32: `1b776c5057`; previous binary kept as `agent-mail.prev-044`. Self-heal proven on bmo: watchdog unloaded by hand and heartbeat aged 60 min, one `rig status bmo` from amo loaded it again and it ticked at 04:34.
- **amo, bmo, m3** 2026-12-27 ~05:00: `c0944f7f8f` (adds the Claude wake ack, issue 152); previous binary kept as `agent-mail.prev-152`. m3's launchd domain is `gui/502`: use `gui/$(id -u)`, never a literal 501, which unloads the job and cannot load it back.
- **amo, bmo, m3** 2026-12-27 14:3x–14:4x: `582dd2fbd2` (adds the recv ack, issue 152); previous binaries kept as `agent-mail.prev-152recv`. amo gui/501 (fleet-web untouched — runs its own binary; watch + zed-wake kickstarted), m3 gui/502 (fleet-web-publish, watch, zed-wake), bmo user/501 (watch). The 4090 is still older.
- **amo, bmo** 2026-12-28 01:2x: `7cf7ef9d63` (issue 156: every watch tick delivers parked outbox mail, and `agentless:<rig>` reports `*@rig` mail on a job rig with no live agent); previous binary kept as `agent-mail.prev-i156`.
- **amo, bmo, m3** 2026-12-28 01:3x: `e6a9eb1d51` (issue 159: titled Claude sessions keep their own mail name, and status and alerts use it); previous binary kept as `agent-mail.prev-i159`. On m3 `/opt/homebrew/bin/agent-mail` is a symlink to the same file.
- **amo, bmo, m3** 2026-12-28 02:0x: `fdf5eeb6c4` (the boss wakes only a quiet rig with a live agent; probes carry `live_agent`); previous binary kept as `agent-mail.prev-i156b`.
- **4090** 2026-12-28 09:53: `4c666f2a7e` (same `agent_mail` code as `fdf5eeb6c4`; from `4e16cca96c`), rig job `01a2ba8e-3f81`: `cargo +1.98.1 build --release -p agent_mail -j 2 --target-dir E:/zed-target-agentmail`, cwd `E:/git/zed`, 2m28s. Previous binary kept as `agent-mail.prev-4e16cca96c.exe`. Swapped by renaming the running exe, so there is no need to wait for a job to end: both running jobs carried on, and the 09:59:56 scheduled tick exited 0. The memory guard still has no Windows arm.
- **amo** 2026-12-28 10:03: `5f5981d6ed` (idle `git fsmonitor--daemon` watchers no longer count as an orphaned git pile; 26 of them had held amo's queue at 0 running and 8 queued). Signed ad hoc outside `~/.cargo/bin` before the move; watch and zed-wake reloaded, both exit 0. Previous binary kept as `agent-mail.prev-gitpile`. bmo, m3 and the 4090 stay on the older build until the next refresh: bmo holds no agent sessions and m3 runs no jobs.
- **amo** 2026-12-28 22:36: `3202f5e7d3` (issue 158: the launchd executor driver starts jobs itself). The earlier builds with `5ab95d33d0` made the driver restart itself on every pass, so amo started nothing from about 20:50 with 10 jobs queued; four started on the first pass after this install and the driver stayed at one run. Previous binary (`fb3a9412cc`) kept as `agent-mail.prev-i158`: do not restore it, it stalls the queue. After installing a build with this driver, check that a queued job really starts: `whoami`, `watch` and `zed-wake` were all healthy during the stall.

**Reload launchd after every binary swap.** launchd pins the signature of the binary a job was loaded with. After the swap on amo, `zed-wake` stopped spawning (`last exit reason = OS_REASON_CODESIGNING`, `launchctl list` shows `-9`) while the CLI itself ran fine, so a version check does not catch it. For each `dev.agent-mail.*` job that runs `agent-mail`: `launchctl bootout <domain>/<label>`, wait until `launchctl print` fails, then `launchctl bootstrap <domain> <plist>`, and read `last exit code = 0` after one run.

**Then run the installed path itself (`~/.cargo/bin/agent-mail whoami; echo $?`), and again a few minutes later.** On amo 2026-12-27 the `582dd2fbd2` CLI installed at 14:35 was SIGKILLed on every start (crash reports from 14:37, `CODESIGNING / Taskgated Invalid Signature`), taking the hooks, `watch` and `zed-wake` down until 15:06. `codesign -v` passed, the bytes matched `target/release/agent-mail`, and that copy ran, so neither check catches it; a copy placed in `~/.cargo/bin` was killed too. Cause not established. What restored it: `codesign -f -s -` on a copy outside `~/.cargo/bin`, move it over the installed path, then the launchd reload above. Backup: `agent-mail.prev-resign-1227`.
