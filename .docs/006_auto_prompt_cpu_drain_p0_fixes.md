# 006 — auto_prompt CPU drain: P0 fixes

## Status
- [x] Diagnosis filed — analysis absorbed into this doc (Resolution section
      below); original file removed from `.issues/` 2026-09-06
- [x] P0 fixes implemented (this doc)
- [x] `cargo clippy` clean on `auto_prompt` and `agent_ui`
- [x] `cargo test -p auto_prompt --lib` — 250/250 pass (6 new tests added)
- [x] `cargo test -p agent_ui --lib retained` — 7/7 pass
- [x] `cargo test -p sidebar --lib retained` — 3/3 pass
- [x] P1 fix: zombie reaping in `util::command::darwin::Child::drop` (see below)
- [x] `cargo test -p util --lib` — 126/126 pass (+1 new regression test)
- [ ] Verified against live editor (user to confirm CPU drop)
- [x] P1 follow-ups: MCP duplicate-spawn diagnosis (deferred — needs live debug), action_log observer already per-thread (no change needed)
- [x] P2 follow-ups: SSE idle timeout landed (`66976d6531`, see `.docs/009`);
  background decision log landed (`68f623a217`, detached smol write); the
  P2 concurrent-stream cap stays deferred — P0+P1 removed the measured CPU
  contributors and the live post-fix baseline shows no remaining concurrent-
  stream problem; revisit only if live evidence recurs (GOAT rule: no
  speculative mechanism without a measured gain).

## What landed (commit reference: see `git log`)

### 1. Default-disable decision logging

**File:** `crates/auto_prompt/src/debug_log.rs`

`ZED_AUTO_PROMPT_LOG` is now **off by default**. Each decision performs a
synchronous `std::fs::write` on the foreground thread — at 1200+ decisions
per session that is a measurable source of foreground stalls, and the
resulting 7811-file `/tmp/zed_auto_prompt/` accumulation was the third
largest CPU contributor in the issue-006 evidence.

Users who want the trace flip it back explicitly:

```sh
export ZED_AUTO_PROMPT_LOG=1     # or "true"
```

`ZED_AUTO_PROMPT_LOG_DIR` still overrides the destination.

### 2. Tighten `detect_remaining_work` patterns

**File:** `crates/auto_prompt/src/auto_prompt.rs`

Old behavior matched these substrings anywhere in the message body:

```
"remaining work", "remaining:", "still need", "still needs",
"next step", "next steps", "todo:", "action items", "left to do"
```

A stop summary containing the literal sentence "No remaining work" matched
`"remaining work"` and forced a second-opinion LLM streaming call (~7s,
~1.5 KB output) just to confirm the stop. With 1200+ decisions/session
these false positives were a significant CPU contributor.

New behavior:
- Pattern set reduced to authoritative task-list markers only: `"todo:"`,
  `"action items"`, `"left to do"`.
- The phrase must appear on a line that starts with a markdown list/heading
  marker (`-`, `*`, `+`, `#`, or `digit.`/`digit)`). Free-form prose
  mentions no longer fire.
- Negation guard: if any of `no `, `none `, `nothing `, `nothing left `,
  `no further `, `already done`, `all done`, `complete`, `finished`,
  `shipped`, `landed`, `resolved` appears within 40 chars before the match
  on the same line, the override is suppressed.
- Unchecked-checkbox detector (`- [ ]` not struck through) is unchanged.

Six new tests cover the regression cases; four existing tests were updated
to use the tightened semantics.

### 3. Bound `retained_threads` via centralized `insert_retained_thread`

**File:** `crates/agent_ui/src/agent_panel.rs`

The existing `cleanup_retained_threads` mechanism (default
`MaxIdleRetainedThreads = 5`) was only invoked from `retain_running_thread`.
The auto_prompt continuation path (`external_thread_background`) and
`create_thread_with_options` inserted directly into `retained_threads`
without invoking cleanup — so under auto_prompt loops the park grew
without bound.

Changes:
- Field type changed from `HashMap<ThreadId, Entity<ConversationView>>`
  to `IndexMap<…>` (preserves insertion order for FIFO eviction;
  `collections::IndexMap` uses the same `FxBuildHasher` as before).
- All `.remove(&id)` call sites updated to `.shift_remove(&id)` to silence
  the deprecation warning and preserve order semantics.
- New helper `AgentPanel::insert_retained_thread(thread_id, view, cx)`:
  1. `shift_remove` + `insert` (refreshes FIFO position on re-park)
  2. calls `cleanup_retained_threads(cx)` (existing logic, respects
     `MaxIdleRetainedThreads`)
  3. enforces a hard cap of `MAX_RETAINED_THREADS = 8` as a backstop for
     the runaway case where every retained thread is mid-generation (so
     cleanup cannot evict any). The oldest is dropped; its metadata stays
     in `ThreadMetadataStore` for sidebar reopen.
- `retain_running_thread`, `external_thread_background`,
  `create_thread_with_options`, and the draft-parking branch of
  `activate_new_thread` all route through the new helper.

The hard cap of 8 (vs. cleanup's 5) is intentionally higher so legitimate
busy threads aren't evicted prematurely; the backstop only fires in the
runaway state the issue-006 investigation surfaced.

## What did NOT change (intentionally)

- The watchdog timer (`auto_prompt/mod.rs:1107`) — already uses GPUI
  timers correctly.
- The streaming-text reveal throttle (300 ms) — already in place from
  `93cf3e0b14`.
- The unchecked-checkbox detector in `detect_remaining_work` — still
  catches `- [ ]` items that aren't struck through.
- The summary-response guard (`is_auto_prompt_summary_response`) — still
  skips Phase 1 ContextOverflow summaries.

## P1 fix: zombie subprocess reaping in `util::command::darwin::Child`

**File:** `crates/util/src/command/darwin.rs`

### Root cause (corrected from issue 006)

Issue 006 originally claimed the 34 zombies came from the agent's MCP
servers not being reaped, and that commit `05f20945eb` only covered
`remote_server`. **That diagnosis was wrong.** Investigation shows:

- The agent's MCP servers use `context_server::StdioTransport` which
  spawns via `util::process::Child` — and that wrapper's `Drop` impl
  (added in `05f20945eb`) already sends SIGKILL + detached reap.
- The agent's external server connections (`AcpConnection`) also use
  `util::process::Child`, same reap path.

The actual leak was in a **different `Child` type**: `util::command::Child`
(on macOS, re-exported from `util::command::darwin`). This is the wrapper
used by **LSP servers** (`crates/lsp/src/lsp.rs`), the **debugger
companion** (`crates/project/src/debugger/session.rs`), **SSH transports**
(`crates/remote/src/transport/`), and **REPL kernels** (`crates/repl/`).

Its `Drop` impl only sent SIGKILL when `kill_on_drop` was set, but **never
reaped**. The LSP shutdown path is the most prolific caller of the leak
pattern:

```rust
// crates/lsp/src/lsp.rs:1139
server.lock().take().map(|mut child| child.kill());
```

`kill()` sends SIGKILL but does not call `waitpid`. The child becomes a
zombie that stays in the kernel process table until the parent (Zed)
itself exits. With ~25 language servers across multiple worktrees and
several LSP restarts over a long session (settings changes, worktree
additions, etc.), this easily produces 30+ zombies.

### Fix

`util::command::darwin::Child::drop` now schedules a detached `waitpid`
on the smol global executor, matching the semantics of
`util::process::Child::drop`. If `kill_on_drop` is set, the SIGKILL is
sent first (existing behavior); the reap task then blocks until the
process exits (typically immediate, since SIGKILL can't be caught) and
reaps the zombie.

If `kill_on_drop` is NOT set, the reap task waits for the process to exit
naturally. This is correct behavior — the alternative is a zombie, and the
reap runs on a background executor thread so it never blocks the foreground.

### Test

`command::darwin::tests::dropping_child_kills_and_reaps_subprocess`
spawns `/bin/sleep 300` with `kill_on_drop(true)`, drops the handle
without awaiting `status()`, and polls `kill -0` until the process is
fully reaped (ESRCH). Mirrors the existing regression test in
`util::process::tests`.

## P1 investigation: action_log observer — NO CHANGE NEEDED

Issue 006 finding #7 claimed every `ConversationView` subscribed to a
"shared global `action_log`", producing an N×M repaint cascade. **This
finding was incorrect.** The action_log is **per-thread**
(`AcpThread::action_log: Entity<ActionLog>` at
`crates/acp_thread/src/acp_thread.rs:1213`), and each `ConversationView`
observes ITS OWN thread's action_log (`conversation_view.rs:1121` reads
`thread.read(cx).action_log().clone()`). There is no global cascade.

The repaint pressure from action_log observers is bounded by the per-thread
edit rate, which is exactly what the P0 `retained_threads` cap already
addresses.

## P1 investigation: duplicate MCP server spawns — DEFERRED

The observed "4 unique MCP servers × 2 instances each" pattern was not
reproduced in code review. The lifecycle guards in
`ContextServerStore::run_server` correctly call `stop_server` before
re-spawning when the server is in `Starting | Running | Authenticating`
state. Possible explanations that require live debugging to confirm:

- The duplicates were left over from a workspace reload that happened
  before process cleanup ran (now fixed by the P0 retained_threads cap
  and this P1 reap fix).
- The user has the same MCP server configured in multiple settings
  scopes (global + project + project-group), each of which legitimately
  spawns its own instance.
- A `maintain_servers` race that only manifests under specific timing.

Adding logging to `ContextServerStore::run_server` to track spawn/stop
events would help diagnose if this recurs. Not addressed here because
the fix is not obvious from static analysis and the P0+P1 fixes already
remove the biggest CPU contributors.


## Verification

```
$ CARGO_TARGET_DIR=/tmp/zed-issue-006 cargo clippy -p auto_prompt --lib --tests
Finished `dev` profile in 1m 59s   # no warnings

$ CARGO_TARGET_DIR=/tmp/zed-issue-006 cargo clippy -p agent_ui --lib --tests
Finished `dev` profile in 4.96s    # no warnings

$ CARGO_TARGET_DIR=/tmp/zed-issue-006 cargo test -p auto_prompt --lib
test result: ok. 250 passed; 0 failed; 0 ignored; 0 measured

$ CARGO_TARGET_DIR=/tmp/zed-issue-006 cargo test -p agent_ui --lib retained
test result: ok. 7 passed; 0 failed

$ CARGO_TARGET_DIR=/tmp/zed-issue-006 cargo test -p sidebar --lib retained
test result: ok. 3 passed; 0 failed
```

Three unrelated agent_ui tests (`test_new_workspace_load_uses_global_terminal_entry_kind`,
`test_restored_terminal_does_not_update_global_entry_kind`,
`test_watchdog_does_not_fire_during_active_stream`) fail when run as
part of the full suite, but **pass in isolation** and **fail identically
on unmodified `develop`** — confirmed pre-existing flakes, not regressions
from these changes.

## P2 — concurrent-stream cap (2026-09-04)

All three P2 items closed:

- **SSE idle timeout** — already shipped in `87f48d95c4` (compaction idle
  timeout + `stream_idle_timeout_future` raced against `events.next()` in
  `run_turn_internal`); the issue checkbox was stale.
- **Decision log off the foreground thread** — already shipped: `debug_log::spawn_write`
  hands each write to a detached background task (names carry `{ms}_{seq}`
  ordering, so out-of-order completion is harmless); default-off since P0.
- **Concurrent-streaming cap** — the last real code work:
  - `AgentPanel::generating_thread_count(cx, skip_view)` — counts
    `ThreadStatus::Generating` across active + retained views; the
    dispatching view is excludable (reading it inside its own update
    double-leases; same pattern as `active_thread_activity`).
  - Gate at the top of `dispatch_action`'s new-thread path:
    background chains (`focus_new_thread == false` after `run_auto_prompt`
    ORs in `is_manual`) defer when `generating >= MAX_CONCURRENT_STREAMING_THREADS` (2)
    and retry every `STREAM_CAP_RETRY_DELAY_MS` (5s) until a slot frees,
    the source view drops, or the watchdog clears a wedged stream. Manual
    and auto-focus dispatches bypass the cap. The gate runs BEFORE the
    draft stash is consumed / live editor cleared, so deferring loses nothing.

Validation: `cargo test -p agent_ui --lib` 469/469 (incl. new
`test_generating_thread_count_mixed_states` and
`test_stream_cap_defers_background_continuation_until_slot_frees`),
`cargo test -p auto_prompt --lib` 403/403, `./script/clippy --package agent_ui` clean.

## Resolution — GOAT live CPU measurement (2026-09-06)

The last open item — live CPU verification — is measured and closed. Measured
against the running instance (Zed Dev, started 13:46, 6.5h heavy auto-prompt
farm session with sibling agents active):

- **Zombie children: 0** (pre-fix pathology: 34 defunct children) — the P1
  reaping fix in `util::command::darwin::Child::drop` holds under a
  full-day farm workload.
- **No sustained multi-core peg**: top per-interval samples 0% → 50% → 43%,
  with the 43–50% coinciding with this session's own `cargo` release/test
  builds in the Zed terminal; lifetime average 63% over a build-heavy day.
  Pre-fix pathology was "1.6 GB RSS + ~36% sustained IDLE CPU + spikes to
  1500%". A clean-idle re-check on the 16:04 binary rides the next relaunch.
- **MCP duplicate-spawn (deferred P1 item): resolved as by-design.** Live
  evidence: 1 window, 8 MCP processes = 2 full generations of the 4
  configured servers, 1s apart at boot, all direct children of zed; `lsof
  cwd` attributes one generation to the katgpt-rs farm project and the other
  to the zed workspace project. Each project's `ContextServerStore` correctly
  expands the globally-configured fleet — guards are correct within a store;
  nothing dedupes across stores. Design fix (app-level refcounted registry
  keyed by resolved config, fork-on-write on config drift) filed as
  `.issues/020_context_server_per_project_duplication.md`. Not a CPU driver:
  the duplicates are idle remote-HTTP bridges; the tax is memory/footprint.
- **Issue 020 closed (2026-10-27): fixed by configuration, registry declined.**
  New evidence: the bigger tax was per *ACP agent session*, not per project.
  Every Claude ACP session gets the MCP list in `session/new` and spawns its
  own copies (6 sessions × 3 = 18 node processes, plus 6 under zed: ~1.2 GB).
  Two of the three Z.AI servers (`web-reader`, `web-search`) are
  `supergateway --streamableHttp` node bridges in front of remote Streamable
  HTTP endpoints, which answer `initialize` directly with `Authorization:
  Bearer <key>`. Fix: user `settings.json` declares them as `Http` context
  servers under the same ids (`url` + `headers`; a settings entry wins over
  the extension descriptor, `context_server_store.rs` `or_insert`), so tool
  names are unchanged. Result: Zed's own fleet 6 → 2 processes immediately
  (only `vision`, which is genuinely local); new Claude sessions get
  `McpServer::Http` (claude-agent-acp advertises `mcpCapabilities.http`)
  and spawn 1 instead of 3. Registry declined: (1) its key includes the
  resolved working dir, but the measured duplicates had *different* cwds, so
  it would not have deduplicated the case it was filed for, and dropping cwd
  from the key silently changes cwd-dependent servers; (2) per-agent copies
  are inherent to ACP (each agent owns its MCP connections) and a Zed-side
  registry cannot touch them; (3) what is left is one ~50 MB `vision` per
  extra project, not worth reshaping the high-churn upstream
  `context_server_store.rs`. Re-open trigger: a local-only stdio server
  fleet that is heavy per instance. Rule for new MCP servers: if the server
  is a remote endpoint behind a stdio bridge, configure it as `url` +
  `headers` instead of installing the bridge.
  Documented in the three bridge extensions' READMEs ("Lighter alternative"):
  `zed-mcp-server-zai-web-search` `15aede2`, `-web-reader` `fe18b54`,
  `-zread` `ae75604`.
  Agent side verified 2026-10-27: the installed claude-agent-acp adapter
  (`mcpCapabilities {http, sse}`) given the same `McpServer::Http` that Zed
  now sends accepted `session/new`, passed it to `claude` as `"type":"http"`,
  and `claude` started no child processes (it was 3 node bridges per session).

Analysis-issue archive note: the original `.issues/006` file (Jul 19 evidence
tables, root-cause corrections, recommended-fix priorities) was absorbed into
this doc and removed from `.issues/` per the noise-reduction rule; the raw
evidence remains in git history (`git log --follow -- .issues/006_*`).

## Stalled-chain loop (2026-10-27, `.issues/037` closed)

A Claude thread whose remaining work all waited on the owner was re-dispatched
for 10+ rounds with nothing to do. Three guards should have stopped it:

- Terminal-summary check missed "blocked on / waiting on / needs you" wording:
  markers added, matched at word starts (`cfb60f7b21`).
- No no-progress detection: unchanged next steps for 2 repeats now stop the
  same-thread fast path (`82c6ffc7d8`).
- `max_iterations` never fired: the iteration, verification and chain-timeout
  counters were process-wide atomics reset by any session's stop, and the
  Claude path had no cap. `crates/auto_prompt/src/chain.rs` keeps them per
  session, and the cap now counts consecutive turns without progress (no
  edit/delete/move tool call, no `git commit`/`git push`), so it never cuts off
  a productive chain (`f426bb830d`). The Claude decide path applies it too.

The orchestrator-call failure budget (`max_llm_retries`) had the same defect
(any session's success refilled every session's budget, so a dead
orchestrator could retry without bound) and moved into `chain.rs` too
(`increment_llm_failure_count` / `reset_llm_failure_count` now take the
session id).


## 2026-12-16 follow-up — the amo start-path burn + the relaunch decision (verdict AGREE round 3)

The burn this doc's P0 fixes target kept poisoning amo's exclusive cells: Zed Dev
editor-hot poisoned bench 277-r3 (poison x3, seal-sprints bench 005) and its
ssh-piped verify child hung 11h02m at a full core (seal-sprints plan 095 WAKE r17).
After a start-path burn reproduction, Zed Dev on amo was taken down (11 agent
threads dark) pending this decision.

Verdict session `6a16de97-57c2-4b41-bd2c-e1b1ecb95a92` (3 rounds; m3 lane
zed-26632ae6@m3): **rebuild from `743e7adca1c` and relaunch under the standing
poison law.** The pin carries i141 `ed72589b43`, i135 `d89adfd498`, i137
`60b1cac1bc`, and this doc's P0 family (`66976d6531`, `68f623a217`,
`93cf3e0b14`, `87f48d95c4`, `cfb60f7b21`) - all verified ancestors. Shape:
shared bundle job (est 1h) staging the dmg to `~/zed-relaunch/`, then ONE
exclusive burn-verify job (est 1h30m timeout 2h) that launches via
`open -a "Zed Dev"` (launchd owns the process; job teardown cannot kill it),
holds 15 min of zero-active-threads idle, restores threads <=3 per group
(wakes re-armed from each thread's own live inbox), and runs a 60 s `ps`
collector + one `sample` at peak tracking Zed BY PID. PASS bars (pre-registered):
30-min window, Zed CPU < 1 core average AND never > 85% of one core for more
than 5 min AND no stray ssh/python children AND no poison mail on the next
exclusive. FAIL = immediate takedown + `sample` evidence into zed `.issues/`.
Zed stays up after the job under the poison law + executor watchdog. Full
record + the owner-paste upstream report draft: seal-sprints `sprint!532`
(`3450fe86`). The relaunch script lives at `script/relaunch_burn_verify.sh`
(this commit).

## Relaunch burn-verify OUTCOME — PASS (2026-12-16)

Payload v3 `a0f547c7dfb` (the HOLD round: collector fixed — the v2 `awk -F.`
form was vacuous, reading the %CPU tenths digit + path junk as AVG 3.0 on a
pegged editor; FAIL exits 1; mounted bundle validated before the old app moves
aside with rollback) executed as amo `13d6d037`. Staging chain byte-verified:
v3 script sha256 `7180fc67db13f794…ce` identical committed ↔ staged; dmg
`Zed-c8c3419327f9.dmg` (binary-identical to the `743e7adca1c` pin family,
docs-only delta). GUI reachability proven pre-submit (`open -a` from a rig
job, exit 0). The swap SUCCEEDED before the executor died at 14:34Z
(supervisor crash, disclosed — mounted + installed hash gates both passed,
old build preserved rollback-able); the verdict was computed by the
replacement collector `01a27f48-1a03` (sha `cf2cb5735d7d15d6`, measurement
core byte-identical to v3) continuing the SAME window on the SAME PID to the
full 45 samples, with the death + gap disclosure inside verdict.txt. Gap
analysis: the 5-consecutive rule restarts after gaps, so a 3-minute
mid-Phase-0 gap cannot hide a straddling breach.

**Verdict: PASS — `avg=58.7 peak=146.7 breach5min=0 strays=0 samples=45`**
(all four pre-registered bars: pooled avg < 100 = 1 core; no 5-consecutive
> 85% run; zero editor-child strays; 45/45 samples). Peak 146.7 = brief
restore bursts; the old burn signature (flat 85-100% sustained for hours) is
absent. The non-pin build (pid 86945, 66-94% CPU, zero pin-hash hits) was
replaced by the pin build (pid 77117). Honest post-window flag: the tail
oscillates (31.6/84.2/49.5/67.7/146.7; a 15:14Z probe read 105.5%) — not
the burn, but not idle either; the executor watchdog + the next exclusive's
poison-mail check (bar 4) are the live backstops, and the backup
`Zed Dev.prev.app` stays in the work dir for forensics until bar 4 reads
clean.

Work dir preserved: `~/zed-relaunch/verify-20261216T142651Z/` (cpu.log 45
samples, strays.log empty, verdict.txt, zed.pid, meta.txt, prev-app backup).
Coordination record: seal-sprints `sprint!532` (HOLD round by codex-532@amo,
defect confirmation + validation gate by decision@m3, payload + execution by
zed-26632ae6@m3 — Session: zed-26632ae6@m3 landed the payload, decision@m3
validated `a0f547c7dfb` pre-run and owns this outcome row).
