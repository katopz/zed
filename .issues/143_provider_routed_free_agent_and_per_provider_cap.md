# 143 — Boss `*@rig` work burns GLM; route Codex → Claude → GLM by usage, cap each provider separately
**Status:** FIX LANDED dae699f489 · SUCCESSOR ROUTE LANDED 349dbcbeae · LIVE CHECK PASSING ON THE RUNNING 12-13 BUNDLE · 2026-12-19 · agent_mail + agent + agent_ui · follows 124, 127, 138, 142
**Lease closed:** zed-9d@amo (zed-9d148698@amo), epoch 1797660000, was expires 2026-12-19T06:00:00Z — discharged 2026-12-19 by the amo housekeeping lane: the live check below PASSES on the running 12-13 bundle; only the owner-relaunch verification remains (owner act, not a lane act).

## Problem (owner report 2026-12-18)

1. Every boss/watchdog re-fire (`*@rig` free-agent mail) lands on a Zed-native GLM thread.
   Root cause: only the native mail bridge writes liveness entries
   (`agent_mail_bridge.rs` → `Mailroom::write_live_entry`), and `Mailroom::live_agents`
   ranks by idle/busy only — Codex and Claude threads hosted in Zed are never candidates.
   GLM usage burns while Codex/Claude subscription windows sit unused.
2. The continuation cap is one shared `3` across the box. Since issue 138/142 only
   GLM is priced, so Codex/Claude threads run uncapped while GLM is walled at 3.
   Owner wants 3 + 3 + 3 (one cap per provider), subagents never capped for any provider.

## Decision (owner, 2026-12-18)

Free-agent routing preference:
1. Codex, when its usage (max over its rate-limit windows) is known and < 60 %, and its lane is under the cap.
2. Claude, same rule.
3. GLM.
Unknown usage = not eligible (no reading means no login / no turn yet on this box; GLM always works).
Exhausted providers stay deliverable as a last resort, after GLM.

## Tasks

- [x] `census.rs`: `Provider { Codex, Claude, Glm }`; `PriceClass` gains `Codex`/`Claude` lanes (legacy `priced` = GLM); per-provider active counts; `blocks_continuation` checks the applicant's lane; `all_lanes_at_cap` for the boss; provenance line shows each lane.
- [x] agent_ui census: classify threads by connection (native → GLM, `CODEX_ID` → Codex, `CLAUDE_AGENT_ID` → Claude, other ACP → External unpriced, any subagent → Subagent); sweep runs per lane.
- [x] Provider usage snapshot `~/.agent-mail/provider_usage.json` published by agent_ui from `CodexUsageStore`/`ClaudeUsageStore`.
- [x] `LiveAgent.provider`; Zed-hosted Codex threads publish liveness; `live_agents` ranks by provider preference (usage < 60 % and lane under cap) before idle/busy.
- [x] Boss gate (`watch.rs`) blocks only when every lane is at cap; native mail-resume admission checks the GLM lane.
- [x] Tests for routing order, per-lane caps, legacy snapshot compatibility.
- [x] Idle Claude Code sessions advertise themselves in the Claude lane from their `claude-hook --wait` waiter (entry withdrawn when the waiter wakes); `zed_wake` no longer reads a Claude waiter entry as "Zed is running".
- [x] agent-mail swapped on amo (`~/.cargo/bin/agent-mail`, previous kept as `agent-mail.prev-i143`); `rig status` reads `cap 3 per provider`.
- [x] Zed Dev bundle on amo: rig job `01a28778-7b58-7173-a0cf-bf60f3c7d27a` built at `cc6cd15854` (contains dae699f489), installed to `/Applications/Zed Dev.app` 2026-12-18 12:13 local (binary carries `provider_usage.json` + `per provider`; exit 1 = the known cosmetic `mv … dmg/` line). Not relaunched — owner relaunches. bmo/m3/4090 agent-mail + Zed redeploy to follow.
- [x] Live check after the next Zed + agent-mail rebuild on amo — **PASSING 2026-12-19** (amo housekeeping lane, verified from source): `~/.agent-mail/provider_usage.json` written fresh (codex 0.77 / claude 0.07, mtime 16:05 local — the running census leader publishes it); `agent-mail rig status` shows `cap 3 per provider [codex · claude · glm]` on both boss lanes; the running Zed IS the rebuilt bundle (`Zed Dev.app` binary mtime Dec 19 00:04, post-dating `f8d71bf7`, process live since the owner's relaunch); automatic successor routing landed `349dbcbeae` with the overflow-handoff successor verified in-flight (the owner report's zed-90316909 case). Owner-relaunch re-verification after any future rebuild stays an owner act (relaunch kills live sessions — never agent-initiated).
- [x] Overflow handoff successors follow the same route (owner report 2026-12-18: GLM thread `zed-90316909@amo` handed off to GLM at Codex 52 % / Claude 59 %). Cause: `dispatch_action` always reused the source agent, so the route only ever touched `*@rig` mail. Now an automatic successor runs on `RouteInputs::successor` (best-ranked installed provider; manual forks and subagents keep their agent) and is admitted against that lane. Also: the amo Zed running at the time was the 09:30 `cf2b089341` bundle, so `provider_usage.json` did not exist and Codex/Claude were ineligible anyway. Landed `349dbcbeae`; the first amo bundle of it silently shipped the stale 12:11 `target/` binary because `script/bundle-mac` ignored `CARGO_TARGET_DIR` (fixed `5b046e11c3`); rebuilt (job `f8d71bf7`, binary verified to carry the routing log line) and hot-swapped.
- [-] Spawn a fresh Codex/Claude thread when `*@rig` mail finds no live thread of the preferred provider (today it falls to the best live entry). Follow-up — needs an agent_ui spawner global like `MailWorkspaceOpener`.

## Notes

- Verification at fix time: `cargo test -p agent_mail --lib` 366 passed (new: `provider_route::*`, `census::tests::each_provider_has_its_own_cap_of_three`, `subagents_of_every_provider_are_never_capped`, `any_delivery_prefers_codex_then_claude_under_sixty_percent_then_glm`, `a_claude_waiter_entry_does_not_read_as_a_running_zed`); agent_ui `auto_prompt`/`fork`/`codex` filter 106 passed incl. `test_continuation_census_prices_codex_in_its_own_lane`; `auto_prompt` 539 and `rig_panel` 11 passed.
- Known edge: the Zed-hidden Claude verdict reviewer also runs the Stop-hook waiter, so an idle reviewer session can be offered `*@rig` work. Accepted — it already claimed `_any` before this change.
- The usage stores are now started by the census leader tick, so Claude's usage poller (keychain + `/usage` endpoint) runs on every box with a Zed agent panel, not only after a Claude thread opens.
