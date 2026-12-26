# 044 — Rig memory guard and headless watchdog
**Status:** landed 2026-12-27 (amo). Deploy state per rig is in the table below.

## What happened (bmo, 2026-12-27, GMT+7)

- 03:16 and 04:26: kernel panic, `watchdog timeout: no checkins from watchdogd`. In both reports the largest process was `i1243_trace_harvest`, 85.9 GB and 76.1 GB resident on a 96 GB rig. The first panic also killed jobs `21f0bbee` and `f15dca20`.
- macOS reported `memoryPressure: false` both times and still held about 18 GB of inactive pages, which `memory_free_gb` counts as free. Free memory is not a usable trigger.
- After each reboot nobody was logged in, so the LaunchAgent watchdog never loaded: no ticks and no outbox flush for 65 minutes, and no incident, because the heartbeat alarm covered the designated orchestrator only.

## What changed

- **Memory guard** (`memory_kill_limit_gb`, macOS/Linux): the executor reads its job's process tree every 2 s and kills it past 75% of the rig's memory. `--mem` above that raises the limit, up to 90%. The job ends `failed` with a `# class: memory guard` line in its log and end mail. `--mem` was, and still is, the admission figure.
- **Alarm**: a job-taking rig whose watchdog has ticked before and stopped raises `boss:heartbeat:<rig>`.
- **Self-heal** (`revive_headless_watchdog`): a probe of a macOS rig with a stale heartbeat and no GUI session bootstraps the plist into `user/<uid>`. The plist needs `LimitLoadToSessionType` to include `Background`; `rig watch --install` now writes it.

## Limits

- `Background` alone does NOT load the agent at boot: measured on bmo after the 04:26 reboot. The rig stays dark until its heartbeat goes stale and a peer probes it. Loading at boot needs a root LaunchDaemon or auto-login, and both need the owner's password.
- The guard has no Windows arm: the process table there costs about 300 ms a read.
- The guard was exercised end to end with a lowered limit (killed in 3 s, no leftover child, a normal job unaffected), not with a real 72 GB allocation.
