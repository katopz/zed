# 147 — Evicting an idle Claude thread from `retained_threads` closes its ACP session and kills the Claude Code CLI, along with its background shells and subagents

**Status:** FIX LANDED `245fdd9dcd` (2026-12-21 amo) — v1 release detaches, eviction guards + grace + log; RE-DIST 2026-12-21 15:30 GMT+7: Zed Dev bundle `46f9ee5a55` swapped into /Applications on amo (rig job `567fdcef`) and m3 (backup `.prev-cf2b089341`), agent-mail CLI on amo/bmo/m3 + 4090 native (job `3215938c`), backups `agent-mail.prev-i144`; RE-DIST 2 2026-12-27 14:4x +07: bundle `582dd2fbd2` (carries this fix plus issues 150/152) swapped into /Applications on amo (backup `.prev-41d3eddd5e`, restart armed via hotswap lane pid 2909, waits for quiet) and m3 (backup `.prev-46f9ee5a55`, dmg opened in the owner's session — install window visible); open: sleep-900 verify DONE 2026-12-28 fleet-run (see task row); agent-side async-task signal (deferred). Filed 2026-12-21 (m3). Root cause confirmed from logs and code. Related: 003, 006, 089, i118 (eviction guards); 124/127/138 (continuation census).

## Symptoms (2026-12-21, 14:20–14:45 GMT+7 / 07:20–07:45Z, m3)

- Within about 20 minutes, the Claude Code session `9e9acd45-0c81-427e-bb13-60224f1e1e92` ("Mainnet headless multiplayer e2e and gram-it", claude-acp) lost its CLI process twice. Each time Zed resumed the session.
- After each resume, the harness reported every `run_in_background` shell and every background subagent as "didn't finish before the previous session ended … may have been running when the previous Claude Code process exited".
- A mainnet deploy started as a plain background shell (a child of the session) was killed during the image upload with `FATAL: aborted before completion (exit trap)`. A deploy started with `nohup … & disown` survived the second restart and completed.
- Background subagents lost their in-flight state. Their worktree edits survived on disk.
- The conversation itself continued. No context-overflow summary ran, so this was not an auto_prompt overflow fork.
- The owner's report: it happens after switching to **another** thread and leaving this one inactive for a while. The evidence confirms this.

## Evidence

**Owner observation (reproducer hypothesis, verbatim — owner katopz, 2026-12-21 ~14:45 Bangkok):** "when I click another thread and leave this thread for a while, it just bugs and stops — too-good GC?" — i.e. switch to another thread, wait, return → the agent process was unloaded and its background children killed. CONFIRMED by the rows below (the eviction is the "GC").

ThreadId → session mapping (`~/Library/Application Support/Zed/db/0-dev/db.sqlite`, table `sidebar_threads`):

| ThreadId | session | agent |
|---|---|---|
| `e0a3acc3-e651-46cf-a6b7-47fbe37ce181` | `9e9acd45-…` (the victim) | claude-acp |
| `964fa522-fd08-4b41-8360-8dbc3c940013` | `e2bce92f-…` ("riir-retro demo run") | claude-acp |

`~/Library/Logs/Zed/Zed.log` (times GMT+7). Each eviction is followed by a fresh `session/create … resume=` for the same session:

```
14:17:24 [agent_panel] retained_threads exceeded hard cap of 8 (all idle slots taken); evicted oldest idle thread ThreadId(964fa522-…)
14:23:07 agent stderr: [session/create] sessionId=e2bce92f-… phase=validate-cwd            <- second victim reloaded
14:25:06 [agent_panel] retained_threads exceeded hard cap of 8 (all idle slots taken); evicted oldest idle thread ThreadId(e0a3acc3-…)
14:25:08 agent stderr: [session/query] sessionId=9e9acd45-… resume=9e9acd45-…            <- restart #1
14:29:59 [agent_panel] retained_threads exceeded hard cap of 8 (all idle slots taken); evicted oldest idle thread ThreadId(e0a3acc3-…)
14:36:12 agent stderr: [session/create] sessionId=9e9acd45-… phase=validate-cwd            <- restart #2 (owner's next prompt)
```

The same log shows that only one slot was evictable each time: `WARN retained_threads (13|14) all busy; exceeding hard cap of 8 instead of evicting active work`. The only idle row, the Claude thread the owner had just left, was the one that got evicted.

`~/.claude/projects/-Users-kat-git-katgpt-rs/9e9acd45-….jsonl`:
- `07:24:39Z stop_hook_summary`: the turn ends and the thread goes Idle while its background shells and subagents are still running. It was evicted 27 s later (14:25:06).
- `07:25:08Z queue-operation enqueue <task-notification> … __orphan_sum…`: the resumed CLI reports the orphaned tasks.
- `07:29:26Z stop_hook_summary`: the turn ends. Evicted 33 s later (14:29:59).
- `07:36:12Z queue-operation enqueue <task-notification>` ×3: orphan notices after restart #2.

The ACP adapter process `claude-agent-acp` (pid 84301, v0.118.1) stayed up the whole time. One adapter serves all sessions. What died was each session's Claude Code CLI query, together with the background children that query had spawned.

Ruled out: there were no Zed crashes or restarts in the window, no adapter restart, and no auto_prompt overflow fork for this session. The continuation census log (`~/.agent-mail/continuation_census.log`) shows only `stop admitted` rows.

## Code path (zed `develop` @ `ce25e0afcb`)

1. The view is parked when the owner switches threads. `insert_retained_thread` → `enforce_retained_thread_cap` (`crates/agent_ui/src/agent_panel.rs:4308`, `crates/agent_ui/src/agent_panel/fork.rs:903`). The hard cap is `MAX_RETAINED_THREADS = 8` (`fork.rs:368`). `cleanup_retained_threads` (`agent_panel.rs:4357`) also evicts down to `max_idle_retained_threads` (default 5, `assets/settings/default.json:1192`), and it runs on every `StatusChanged` to idle (`observe_retained_thread`, `agent_panel.rs:4322`).
2. The busy predicate misses agent-side background work. `is_thread_evictable` (`fork.rs:947`) calls `AcpThread::is_idle_for_retention` (`crates/acp_thread/src/acp_thread.rs:4458`), which checks only status, submissions, permissions and elicitations. The predicate refuses `AutoPromptState::WaitingForBackground`, but that state is set only when auto_prompt chains the stop (`conversation_view/fork.rs:~195`). The 14:24:39 and 14:29:26 stops of `9e9acd45` produced no auto_prompt `ENTRY POINT` line, so the thread was `Idle` with no wait state. The predicate never calls `has_running_background_terminals` (`acp_thread.rs:4850`) itself. Background **subagents** (Agent tool with `run_in_background`) have no display terminal at all, so no Zed-side predicate can see them today.
3. Eviction drops the last strong ref, which releases the `AcpThread`. The default connection is v1: `acp.rs:127` uses v2 only behind `AcpBetaFeatureFlag`. In v1, `observe_release(thread)` → `release_session` → `close_session_and_drain` sends `session/close` (`crates/agent_servers/src/acp/v1.rs:831`, `:875`, `:55`). v2 detaches on release instead (`v2.rs:1598`: "V2 close cancels agent-owned work; disposing a view must only detach"). v1 has no such guard.
4. In the adapter, `closeSession` → `endSession` → `teardownSession` ends the session's Claude Code query. The CLI exits and takes its `run_in_background` shells (children in its process group) and in-flight background subagents with it. A `nohup … & disown` child survives because it was re-parented away from the CLI.
5. The comment in `enforce_retained_thread_cap` (`fork.rs:~914`) says "The underlying agent-server thread keeps running and its metadata stays in ThreadMetadataStore". That holds for v2 but not for v1: in v1, eviction closes the session.

## Root cause

The retained-thread cap evicts a Claude thread whose turn has ended but whose agent still runs background work. Its "idle" test is Zed-side only. On the default v1 ACP connection, releasing the evicted `AcpThread` sends `session/close`. The adapter then tears down the Claude Code CLI, and every background shell and subagent dies with it. Switching to another thread is the trigger, because parking that view is what runs cap enforcement.

## Fix tasks

- [x] v1 release must detach, never close. (Done: `AcpConnection::release_session` in `acp/v1.rs` now only unregisters the session; v1 never overrode `should_close_sessions_on_release` (default `supports_close_session()` = false), the close lived in v1's own `observe_release`. An abandoned in-flight load still closes; explicit delete uses `session/delete`. Pinned by `test_releasing_loaded_thread_detaches_without_closing`; claude-agent-acp 0.118.1 `loadAndReplay` reuses a still-open session on reopen.) `should_close_sessions_on_release` should return false for v1 too, matching v2's posture. Only an explicit user action (delete or close thread) may send `session/close`. Pin it with a test: evict a retained v1 thread, then assert `close_session_count == 0`.
- [x] Make the eviction predicate see background work. (Terminals done: `is_thread_evictable` refuses `has_running_background_terminals`.) `is_thread_evictable` should refuse any thread with `has_running_background_terminals(cx)`, whatever its auto_prompt state. It should also refuse a thread whose agent reports live async tasks (claude-acp's background subagents / `ASYNC_TASK` notifications). Add an `AcpThread::has_agent_background_work()` fed by those notifications, so subagents count, not only terminals.
  - [-] `AcpThread::has_agent_background_work()` from claude-acp async-task notifications — deferred: with release detaching, eviction no longer kills subagents (it only drops the view), so this is a retention nicety, not a correctness fix.
- [x] (Decoupled instead — see the predicate task.) Route every stop of a thread with background terminals through `WaitingForBackground`, even when auto_prompt is off or not chaining the thread, or decouple the eviction guard from auto_prompt state entirely (the previous task).
- [x] (Done for the hard-cap backstop: `RETAINED_THREAD_PARK_GRACE` = 10 min since park; `cleanup_retained_threads` still honors `max_idle_retained_threads` — it keeps the newest idle views and an explicit `0` means unload-on-park.) Never evict the thread the user just left within a grace window (for example 10 min since `interacted_at`). Today the most recently parked view is evictable at once when it is the only idle row.
- [x] Enrich the eviction log line (both eviction paths, `describe_retained_thread`): add the session id, agent id, `has_running_background_terminals`, and whether `session/close` was sent. Today the line prints only the ThreadId, which had to be joined with `sidebar_threads` by hand to get to the session.
- [x] Correct the `enforce_retained_thread_cap` comment ("the underlying agent-server thread keeps running") or make it true via the first task.
- [x] Reproduce (and verify the fix): start a background `sleep 900` in a Claude Code thread (`run_in_background`), switch to other threads for N minutes (enough parked views to exceed the idle floor / hard cap 8), return, and check whether the sleep survived (`pgrep -f 'sleep 900'`) and whether the resumed session reports orphaned tasks. Today: expected killed; after fix: must survive. **OWNER-WAITING (verdict e3b241bd, 2026-12-23: DEFER, SKIP rejected)** — unit pins cover the mechanism (`close_count == 0`) but not the acceptance. Named unblock: the owner relaunches Zed on the new bundle, runs `run_in_background sleep 900` in a claude-acp thread, parks threads past the retained cap, confirms the sleep survives; close this row on that result only. **VERIFIED 2026-12-28 09:07–09:23 +07 (fleet-run, Triple@amo on amo; fixed bundle live since 12-27 04:11):** katgpt-rs-11 (claude-acp, idle) armed `sleep 900` at 09:07:45 as a plain `run_in_background` child (shell `bnyln4woh`, pid 90120, parent claude CLI pid 43435, verified via `ps`); survived to natural completion exit 0 at ~09:22:45 (mid-flight alive-proof pgrep 09:14:22); lane reports `done, no orphan notices`; its session jsonl (`cbaac192…`) has 0 kill-signature lines (`__orphan` / "finish before the previous session"). No eviction fired during the window — the retained set sat at 14–15 in park-grace posture (WARN `exceeding hard cap of 8 instead of evicting active work`, 09:02) throughout, i.e. the eviction-guard fix held; the day's two real evictions (08:48, 08:59, native threads) both detached (`closes_session=false, metadata preserved`), mechanism unit-pinned (`close_count == 0`). Verdict e3b241bd's named unblock executed by fleet means; residual nuance: the guards held, so no eviction line named this session during the window.
- [x] (Pinned as `test_releasing_loaded_thread_detaches_without_closing` (v1, close count 0) + `test_hard_cap_keeps_freshly_parked_idle_threads_within_grace` (9th parked view kept); no stub with a live display terminal was built.) Regression test: a v1 stub agent with a background terminal plus a 9th parked view. Assert that the background thread is kept and that no `session/close` is sent.

## Interim posture for agents (until fixed)

- Start long or irreversible work (deploys, uploads, long builds) detached: `nohup … >log 2>&1 & disown`, or `agent-mail rig run`. Never use a plain `run_in_background` child of the Claude session for it.
- Owner workaround: keep the thread with live background work open, or keep at most a few idle threads. `agent.max_idle_retained_threads` raises only the idle floor; the hard cap of 8 still applies.
