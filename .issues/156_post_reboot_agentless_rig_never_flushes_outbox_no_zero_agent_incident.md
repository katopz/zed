# Issue 156 — a post-reboot agentless headless rig never flushes its outbox and raises no zero-agent incident (bmo, 14 h measured)

**Status:** FIXED `7cf7ef9d63`, installed on amo and bmo 2026-12-28 01:2x (GMT+7); open only for the live check that `agentless:bmo` fires after three ticks
**Claimed:** zed-b2@amo, 1798395745, expires 2026-12-28T18:22:25Z
Scope: all of this issue (crates/agent_mail).

## Symptom

bmo rebooted 04:26:38 (kernel panic #2 of the day, `.docs/044`) with zero users logged in. Fourteen hours later (18:5x) the rig looks healthy from the fleet's seat — probe green, watchdog ticking, boss lane "on", watch log clean — and is contributing nothing:

- jobs **0 run · 0 qd**; **0 live agent sessions** (`pgrep -fl zed` empty — no Zed, no zed-agentd; no `~/Library/Logs/Zed`, no `~/Library/Application Support/Zed`, no `~/.local/share/zed`).
- **Two outbound messages stuck** in `~/.agent-mail/outbox`:
  - → `zed-edbca277@4090`, `sent_at 2026-12-26T21:26:48.014Z` (= **04:26:48 local**, the boot minute): `job c6b469e2 EXECUTOR-DIED on bmo: bash riir-bench/i1243_reharvest_bmo.sh` — stuck **~14.4 h**. The i1243 lane never learned its job died in the panic.
  - → `katgpt-rs-61@amo`, `sent_at 2026-12-27T07:58:29.399Z` (= **14:58 local**): `job e4d2ae54 DONE on bmo (exit 0): i1263 T4a one-box width curve pp32k` — stuck ~4 h at observation.
- **The transport is NOT the network**: at 18:50 `nc -z` to `100.111.186.76:22` (amo) and `100.85.179.44:22` (4090) both succeed; `tailscale status` shows every peer active. The mail is parked because nothing on bmo ever flushes the outbox (RC1).
- **Mail for bmo agents piles up with no wakeable candidate**: `_any` = **84 parked messages** (head of queue oldest seen 2026-12-20), `boss@bmo` inbox = **44**. The parked dispatches include "wake a free agent on bmo" instructions (orchestrator@4090, 2026-12-22) that can never land on a rig with zero sessions.

`.docs/044`'s "no ticks and no outbox flush for 65 minutes" understates the flush half: the WATCHDOG dark window was ~65 min (self-heal ticked 04:34), but the OUTBOX flush gap ran **14+ hours** — the watchdog came back and still nothing flushes, because the flusher population has no member on an agentless rig (RC1).

## Root cause 1 — the outbox flusher set has no member on a stood-down, agentless rig

`flush_outbox` callers (crates/agent_mail/src, at `f44c93be1aa`):

- `agent_mail.rs:2366` — a background flusher thread (`OUTBOX_FLUSH_EVERY` = 60 s, `agent_mail.rs:80`) spawned per **live idle session's waiter**. Dead on bmo since the reboot killed every session; nothing relaunches sessions on a headless box (no GUI login, no LaunchAgent for agents).
- `main.rs:452` — the one-shot `agent-mail rig status` CLI flushes before probing. Nobody runs it on the rig routinely: m3/amo run `rig status` LOCALLY on themselves (that flushes the CALLER's outbox, not bmo's), and the cross-rig path is the probe below.
- `main.rs:878` — `agent-mail rig flush`, manual only.

The paths that DO run automatically on bmo deliberately don't flush:

- The watch tick (`watch.rs:885 tick`) calls `rig::status()` **library-direct** (`watch.rs:916`) — the library fn has no flush (the flush lives in the CLI wrapper). When the rig loses the boss election the tick writes state and **returns early** (`watch.rs:930-953`, "[watch] stood down: the boss lane runs on amo") — no flush, no send. bmo has stood down every ~10-min tick since boot (`watch/launchd.log` through 18:46, all stood-down lines).
- The acting boss's cross-rig probe runs `agent-mail rig probe` on the target (`rig.rs:1814 probe_remote`) → `main.rs:398` → `cached_probe(&room)` → print JSON, exit — **no flush**. So amo's ~10-min probes revive bmo's watchdog (`rig.rs:998 revive_headless_watchdog`) and read its state, and never deliver its mail.

Net: on a headless rig, the moment the last session dies (reboot, logout, crash), the outbox goes permanently silent until a human or agent happens to run `rig status`/`rig flush` ON that rig. Measured 14.4 h today.

## Root cause 2 — "rig has zero live agents" is not an incident, and the existing remedy is unfulfillable there

The probe carries `agents` (0 on bmo since 04:26 — the 15:03 digest recorded `bmo ... 0 agent(s)`) and the watch already generates an outbox incident (`watch.rs:1722`, fingerprint `outbox:{rig}->{target}`) — but there is **no incident class for "a jobs-accepting rig has had zero agent sessions for N ticks"**. The digest remedy template is "Resolve these incidents by mailing the agents involved" — on an agentless rig that mail parks in `_any` with "no-wakeable-candidate" (84 there now), so the incident self-perpetuates while the actual condition — silently lost rig capacity — escalates to nobody. The heartbeat alarm (`.docs/044`) covers "a job-taking rig whose watchdog ticked before and stopped"; it does not cover "watchdog fine, agents all dead".

(The 15:03 digest's "amo: offline" line is explained by `.docs/044`'s amo codesign-kill window 14:37–15:06 — accurate at the time, not part of this issue.)

## Fix direction

- [x] RC1 — **DONE in the watch tick only**, before the election. Not in the probe: a dead route takes up to 20 s, the probe's own SSH timeout, so the rig would read as offline. A dead watchdog is already revived by the probe. Original: flush the outbox in `cached_probe` (`main.rs:398`) — the boss probes every rig every ~10 min, which gives every rig a 10-min flush floor regardless of boss election and regardless of sessions. Also/alternatively flush on the stood-down watch tick (after `rig::status()` at `watch.rs:916` the tick already holds the mailroom; flush before the early return — a rig that wakes up delivers what it owes). Either alone closes the class; both is belt-and-braces and cheap.
- [x] RC1-ops — bmo's outbox was already empty when read on 2026-12-28 01:1x; who flushed it is not known. Original: deliver the two stuck messages — `agent-mail rig flush` on bmo delivers immediately today (TCP green). Do this when picking the issue up so the i1243 EXECUTOR-DIED and i1263 job-done notifications finally reach their lanes.
- [x] RC2 — **DONE, narrower than asked:** `agentless:{rig}` fires only when `*@rig` mail is waiting there with no live agent. bmo is meant to run without agents, so zero agents alone would alarm forever. The detail names a staffed rig and says not to mail the agentless one. Original: a zero-agent incident — fingerprint `agents:{rig}`, fires when a probe reports `agents: 0` on a rig with `accepts_jobs: true`, `min_ticks ≥ 3` (~30 min at the 10-min tick); remedy routed to a rig that HAS live agents (or the owner lane), **never** to `*@<the agentless rig>` (that parks forever).
- [x] Tests — three added, `agent_mail` 425 passed; the tick test fails without the flush. Test (b) covers the rule from probe data, not a live fleet. Original: (a) queue a message to an unreachable peer, run the watch tick on a zero-session non-leader rig AND run `cached_probe`, assert `flush_outbox` ran (or its delivery attempted); (b) a probe fixture with `agents: 0` across `min_ticks` raises the incident with a deliverable remedy target; (c) the stood-down tick still records its heartbeat and the leader-tick behavior is unchanged.
- [ ] Live check: the first probe after the install read 45 unclaimable messages on bmo; confirm the incident reaches a live agent, then remove this file.

Relaunching agent capacity on bmo (a remote/editor session or whatever relaunch mechanism the owner prefers) is an ops act, not this repo's code fix — but until RC2 exists, a rig can sit agentless and silent forever and the fleet only notices by absence.

## Evidence appendix (paths on bmo, 2026-12-27)

- `kern.boottime`: Sun Dec 27 04:26:38 2026; `uptime` 18:52 up 14:25, **0 users**.
- Outbox files: `~/.agent-mail/outbox/4090/1798320438027_0_01a2b43f-….json`, `~/.agent-mail/outbox/amo/1798358339576_0_01a2b682-….json`.
- `~/.agent-mail/watch/launchd.log`: "[watch] stood down: the boss lane runs on amo" every ~10 min through 18:46.
- Digest 15:03 (`~/.agent-mail/watch/last_digest.md`, head-truncated capture): "amo: offline", "1 message(s) on bmo waiting for unreachable 4090", bmo 0 agent(s), 4090 0 agent(s), m3 22 agent(s).
- Inbox counts 18:5x: `_any` 84, `boss` 44 (peek, non-consuming).
- `pgrep`: no zed/agentd processes; `~/Library/Logs/Zed`, `~/Library/Application Support/Zed`, `~/.local/share/zed` all absent.
- `agent-mail rig status` 18:51 (from m3): bmo jobs 0 run · 0 qd, outbox 1 waiting for amo + 1 for 4090, boss lane on last tick 7 min; amo meanwhile saturated (GLM threads 2/2 cap, 72 stale inboxes, 31 orphaned git processes) — the idle runner was needed and unreachable by mail.
- Prior art: `.docs/044` (today's panics + headless-watchdog self-heal + the amo codesign incident), the post-reboot LAN/Tailscale isolation class (AGENTS.md 2026-12-17 note), issues 147/150/152 (wake-ack lane, already deployed).
