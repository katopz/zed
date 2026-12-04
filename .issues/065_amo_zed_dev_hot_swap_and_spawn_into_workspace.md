# 065 — amo: one-command zed dev hot-swap (census → rebuild → snapshot → kill → swap → relaunch → resume native+claude+boss) + spawn threads into a chosen workspace

Status: open (2026-12-04) — first `--execute` hot-swap DONE 2026-12-04 06:12 +07 (owner-requested `--force` past 2 generators, job adc8567c exit 0): pid 30097 → 34650, new process maps the installed `eb75f975f2` binary (inode 187686369); 21/50 threads resumed, 29 parked behind `mail_spawn_thread_cap: 32` (by design, resume as slots free). Remaining: the acceptance round-trip — probe mail sits in `i065-accept` (sent 06:14 +07, `workspace: /Users/katopz/git/katgpt-rs`), cap-gated until a mail-thread slot frees. 063 closed by this run.
**Lease closed:** zed-amo-i065-hotswap, 1796156514, was expires 2026-12-03T20:21:54+00:00 — lane 1 (the hot-swap tooling) LANDED same session. Session: zed-amo-i065-hotswap@amo.
**Lease closed:** zed-amo-i065-lanes23@amo, 1796158312, was expires 2026-12-03T20:51:52+00:00 — lanes 2+3 LANDED same session (780f89f248); what remains is the first --execute run + the acceptance round-trip, both quiet-window fresh-context lanes (below). Session: zed-amo-i065-lanes23@amo.

**The relation to 063:** this is the unlock 063 is parked on. 063's fix is an owner-timed restart precisely because the manual restart "kills 14 live fleet threads" — with the automated census → snapshot → resume cycle below, that objection dissolves: restart becomes a routine command that carries every live thread across. **The relation to 064:** the census half extends the same live-registry view. **Context from the seal fleet (cross-repo, not a dependency):** the workspace-scope routing failure (three consecutive yields on seal-sprints sprint!047 — a zed-scoped lane spawned a carrier, the carrier inherited zed scope, riir-ai work needs riir-ai scope) is the concrete instance of what spawn-into-workspace fixes.

**Restart 429 storm (issue 097, closed):** the first restart onto `eb75f975f2` resumed one due inbox per freed slot into a rate-limited GLM pool (peak 42 × 429/min, 25 turn starts/min, 495 due inboxes). Fixed by the bridge admission backoff `3c42bfd164` (a rate-limited mail turn closes resume/spawn for max(hint, 30 s·2^(n−1)) ≤ 10 min, jittered; a success reopens it). Verified 2026-12-04 07:17 swap (job b18eacfd) with the cap back at 32: 9 × 429 in 07:18–07:19, `[admission]` windows 30 s → 66 s → 128 s, then 0 × 429 and 2 starts/min. Stale-dead-session mail expiry was deferred (the backoff bounds load regardless; deleting due mail risks a live peer's wake).

**Mail-thread load (issues 098/099, closed):** `88ce8168c9` reserves a spawn share so new names are not starved by a resume backlog; `558ec6ed88` hard-caps mail-driven threads at 3 (setting clamps, default 3), resumes the most recently active saved threads first, and this script now re-wakes only the 3 most recent (priority names first) — the rest stay saved and resume on their next mail or a click. Verified 2026-12-04 10:55 forced swap (job 6b2251b2): 3/48 woken, 0 × 429 and ~1 prompt/min over the next 5 min (vs 25–42 × 429/min and 50–70 prompts/min on the uncapped 10:28 restart). Also `e7e046be7f`: sidebar "Search threads" finds a thread by its agent-mail address.
**Acceptance status (2026-12-04 10:28):** the `workspace:` probe spawned `[M] i065-accept` in `/Users/katopz/git/zed` — lane 3 falls back when no open project covers the target (`has no open project to host`). The remaining gap: open/create a covering workspace without a human.

## The operator loop today (manual)

When the zed-scoped lanes on amo modify the zed editor code, a human does it by hand:

1. rebuild the zed dev dmg;
2. work out which agents are running (native agent threads, Claude sessions, the boss agent);
3. kill the zed dev process;
4. replace the dmg;
5. reopen zed dev;
6. resume the previously running sessions — native and claude agents, and the boss agent.

This is the same loop 063 needs (restart at a quiet window) and the same loop every "the running binary is stale" moment needs (063's root cause: the running process predates the on-disk build — see 063's inode evidence).

## Required

1. **Agent census.** Know what is running BEFORE touching anything: zed dev instances (pid + mapped binary inode, the 063 verification shape), every native agent thread (workspace + thread id + title), every Claude session, the boss lane. `agent-mail rig status amo` + `~/.agent-mail/live/` are the existing partial censuses — extend, don't duplicate. The snapshot lands on disk before anything is killed (the snapshot IS the recovery artifact).
2. **One-command hot-swap.** Rebuild dev dmg → snapshot roster → kill zed dev → swap dmg → relaunch → resume every snapshotted session: native threads through zed's session resume, Claude sessions through their resume path, the boss lane back with its mail inbox (`boss@amo`) intact.
3. **Post-resume liveness verdict.** Each resumed thread answers a probe (the 063 self-executing probe-mail pattern is the precedent); the run prints the resumed-roster verdict and names anything that did not come back.
4. **Spawn-into-workspace (zed editor mod).** zed should allow spawning an agent thread into a CHOSEN workspace — native and claude — instead of every thread inheriting the spawning session's workspace. The plan-053 machinery (`agent_mail_spawn_threads`, 063) already spawns from mail; the mod adds a target-workspace parameter to the spawn path (settings/env/mail-body field — implementer's choice per the repo's conventions) so the boss and any lane can get "a thread scoped to `<repo>`" without a human opening the right window.

## Why it matters (owner's words, 2026-11-14)

- The scope routing failure recurs across the fleet (the sprint!047 class): lanes keep landing with the wrong workspace and yielding.
- Carriers die of context exhaustion mid-coordination (one answered at >320k this session) — **resume is the normal path, not a recovery**, and hot-swap must never lose a live thread.
- The swap loop is manual today; it should be one command.

## Constraints

- Never kill before the roster snapshot is on disk.
- Executing lanes for THIS work are fresh-context spawns — never the near-limit lanes.
- The boss inbox (`boss@amo`) must survive the swap: it is the fleet's router of record.
- The automation lives beside the fleet tooling (`agent-mail` family), not inside seal-* repos.

## Acceptance

1. One command on amo performs the full cycle — census → rebuild → snapshot → kill → swap → relaunch → resume — with zero manual steps, and prints the resumed-roster verdict.
2. A boss-spawned thread lands in a NAMED workspace (riir-ai as the working example; katgpt-rs as the owner's cited example) and can act in that workspace without a human opening a window — proven by a round-trip on a scratch item.
3. When both land: fire 063's pending restart through the new command (its probe mail verifies the plan-053 spawn on the fresh binary), then remove 063 per its own instruction.


## Lane 1 LANDED 2026-12-02 (zed-amo-i065-hotswap@amo, fab21a0613) — the macOS hot-swap tooling

- `script/dev-rebuild-macos.sh` — the `dev-rebuild-windows.ps1` twin: pull (dirty-tree abort) -> `script/bundle-mac` build -> `ZED_COMMIT_SHA` stamp verify (the sha embeds in the binary as the `<40hex><semver>` concatenation; a bare 40-hex grep catches unrelated constants — measured) -> swap `/Applications/Zed Dev.app` with a HEAD-stamped rollback backup (keep 2). Never kills: a running Zed keeps its inode across the rename-aside swap. Deliberately NOT `bundle-mac -i` (upstream bare `rm -rf`, no backup).
- `script/zed-hotswap-mac.sh` — the restart lane: census (pid + mapped inode, the 063 verification shape + the deployed build stamp + the live-thread roster) -> snapshot JSON (`~/.agent-mail/hotswap-snapshot-<ts>.json`, written BEFORE anything dies) -> generating-thread refusal (5 live when landed; `--force` overrides) -> graceful quit (osascript -> SIGTERM -> SIGKILL) -> relaunch -> inbox re-wake in waves of the fork's mail-thread cap (priority names first) -> liveness verdict (`--verdict-only` re-prints; replies + live-registry count as "back").
- Resume is the fork's OWN machinery (verified in-source): mail to a saved thread's inbox resumes it (bridge resumes saved threads before spawns); the donor project re-picks at cold start (issue 082's `home_project`). The script carries nothing of that.
- **Measured macOS trap encoded (2026-12-02, amo):** `pgrep`/`pkill` CANNOT see the Zed Dev process — a LaunchServices-detached session leader invisible to pgrep's enumeration (~half of ps's process count; zed never among them), while `ps -axo args=` sees it and `kill(pid)` reaches it. Lookups ps-based, signals PID-directed.
- **SIGPIPE discipline:** under `set -o pipefail`, `head`/`grep -m1`/awk-`exit` early-exiting upstream of a big writer (lsof on zed: thousands of lines; `strings` on a 178 MB binary) SIGPIPEs the script (rc 141 kills it mid-census — measured). All first-line picks read to EOF (`awk 'NR==1'` / non-exiting awk one-match). macOS bash 3.2 clean (no mapfile).

## Lane 2 LANDED 2026-12-02 (zed-amo-i065-lanes23@amo, 780f89f248) — the cap is a setting + the nested-spelling fix

`MAX_MAIL_SPAWNED_THREADS` is a const 8 (`crates/agent/src/agent_mail_bridge.rs:22`) counting `pinned_threads` — and a mail-resumed thread's pin survives for the process lifetime (the poller's `retain` prunes only once the session is gone; a panel click does not drop it). On a box carrying 17-18 threads, ONE wave of 8 resumes and the other ~10 stay parked until threads are closed. The lane: make the cap a setting (`agent.mail_spawn_thread_cap`, default 8 unchanged — upstream behavior byte-identical), set it >= roster size on amo, rebuild, re-run the hot-swap end-to-end. Needs a zed build (cold deps on amo; the 58G target tree carries the dep half) — a quiet-window lane, not merged with lane 1's shell-only landing.

## Lane 3 LANDED 2026-12-02 (zed-amo-i065-lanes23@amo, 780f89f248) — spawn-into-workspace (the second half of this issue's title)

The plan-053 spawn path (`route_orphan_targets` -> spawn) inherits the spawning session's workspace (the `home_project`/donor borrow). The mod: a target-workspace parameter (mail-body field `workspace:` preferred over settings — per-spawn not per-box), threaded from the envelope through the bridge's spawn task so the spawned thread's project resolves to the NAMED workspace's project (the `project_covers` donor machinery already exists to borrow from). The sprint!047-class scope-routing failure is the concrete consumer. Also a zed-build lane; pair with lane 2's rebuild to amortize the compile.

## Lanes 2+3 landing record (2026-12-02, zed-amo-i065-lanes23@amo, 780f89f248)

- [x] Lane 2: `agent.mail_spawn_thread_cap` (default 8 — the pre-setting const, clamped ≥ 1 so a typo'd 0 parks mail instead of silently disabling it). The poller's shared spawn+resume budget reads it per tick; `script/zed-hotswap-mac.sh` reads the same key from settings.json (JSONC-tolerant) so its wave plan matches the app. Live check on amo: census printed `1 wave(s) of <= 32` for the 17-thread roster (was 3 waves of ≤ 8).
- [x] Lane 2 rider — **the nested spelling was silently inert (found live)**: `agent.fork.{...}` rode `#[serde(flatten)]` as unknown keys — dropped WITHOUT an error — so amo's `agent_mail_spawn_threads: true` never reached the poller; every `[M]` thread alive today is a resumed saved thread (resumes are not gated by the spawn setting), which is why it went unnoticed. Fix: `ForkAgentSettingsContent` loads through a transparent compat wrapper accepting BOTH spellings — flat keys under `agent` + the nested `fork` object, flat wins on conflict, nested fills unset. Flat-key users byte-identical; schema unchanged (transparent); per-field fallible recovery preserved. This also makes `call-glm`'s documented `agent.fork.agent_mail_spawn_threads` line true (it taught the inert spelling). 6 new tests incl. the full-`SettingsContent` flatten-in-flatten shape that reproduced the inert read.
- [x] Lane 3: the mail-body `workspace: <path>` directive (line-anchored; first absolute target in the claimed batch wins; `~/` expands) — the spawned `[M]` thread resolves its host through the existing donor machinery (`mail_host_for_workspace`: a live session's project covering the target, else the cold-start home project covering it) and starts with `work_dirs` = the target. No covering project → one loud warning naming the remedy, incumbent host. Every directive line stripped from the delivered bodies. 4 parser unit tests; host pick reuses the tested `project_covers`/`donor_for_work_dirs` machinery.
- [x] amo settings: `mail_spawn_thread_cap: 32` set in the (now honored) nested `fork` block; settings file verified still JSONC-clean after the edit.
- [x] **Deployed** (2026-12-02): `/Applications/Zed Dev.app` swapped to build `cedc1dbfd4` (was `dae531f79f` — the stale binary 063 documented). Deploy path itself caught two more script defects, both fixed in the landing: (a) bundle-mac release (no `-i`) MOVES the app into `target/<triple>/release/dmg/` — the script looked at cargo-bundle's `bundle/osx/` which ends up EMPTY (job 482b1b23's build had SUCCEEDED, the stamped app sat at dmg/); (b) the stamp verify compared HEAD-at-swap-time against the bundle's embed, which refuses a legitimate `--skip-build` swap whenever newer commits landed after the build — it now reads the sha OUT of the bundle and verifies it names a commit of this repo (a foreign/bogus stamp still refuses). Post-swap census: build `cedc1dbfd4`, running pid keeps the old inode (159205415) as designed; the third defect (pgrep's invisible-process message in the swap path) fixed for message accuracy. Commits: `cedc1dbfd4` (settings_ui ripple), `aaf91b1f8e` (dmg path), the stamp-check + pgrep fixes ride the next push.
- [x] **First `--execute` hot-swap** — DONE 2026-12-04 (job adc8567c; see Status). — the acceptance gate. Run DETACHED so the app kill cannot kill the runner: `agent-mail rig run amo --shared --est 30m --timeout 1h -- /Users/katopz/git/zed/script/zed-hotswap-mac.sh --execute` — and only when the census reads `generating: 0` (the refusal protects sibling agents' in-flight turns; never --force past live generators). Fresh-context lane per the issue's own constraint. After it: the acceptance round-trip below, then 063's restart item.
- [ ] **Acceptance round-trip**: on the fresh binary, mail a scratch name with a `workspace:` directive (`agent-mail send --to <scratch-name>@amo "workspace: /Users/katopz/git/katgpt-rs\n<probe>"`) and verify the `[M]` thread lands in a katgpt-rs-covering project without a human opening a window.
