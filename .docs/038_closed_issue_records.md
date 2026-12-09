# 038 — closed-issue records (the noise-reduction ledger)

Status: living document — one row per removed `.issues/` file, in removal
order. The file's full life is `git log --follow -- .issues/<file>`; the
durable record lives in this row + the linked commits. Convention per the
workspace's noise-reduction rule: work lands → the record is documented
(here or in its own `.docs/NNN` page) → the issue file is removed.

## Removed 2026-12-08 (zed lane on amo, issue 102 — owner-directed, taken over from the boss@amo claim)

| issue | verdict | landed in | durable record |
|---|---|---|---|
| 102 | overflow handoff must read the dying thread's mail, register it in the successor, and stop the old listener — step 3 (listener teardown) was already live via the continuation inbox forward `7113670a9e` (pending + armed rows move, later deliveries resolve to the successor). LANDED: `Mailroom::handoff_mail_section` (new `crates/agent_mail/src/handoff.rs`) claims the old inbox's unread mail and renders it + still-armed wakes; auto_prompt's overflow handoff appends it to the successor's opening prompt, each mail marked `REGISTERED in this handoff` (claimed, so it never re-wakes the successor as fresh input). Job end-mails carry their log tail in the body (2000-byte cap), covering the exit-code-pipe caveat. `agent-mail scheduled --cancel <id>` cancels one of your own stacked wakes (own inboxes only, never `_any`). Not done: re-running the summarizer with the mail attached (the mail rides verbatim beside the summary instead) | `cbe861d5bf` | this row; tests in `handoff.rs`: claim+list (registered mail not re-delivered, wakes stay armed), char-boundary cut, cancel scoped to own inbox |

## Removed 2026-12-08 (zed lane zed-ac@amo, issue 107)

| issue | verdict | landed in | durable record |
|---|---|---|---|
| 107 | "auto_prompt never fires on a canceled tool-call storm" — triage: in the native agent a user cancel ends the turn and an unfinished tool use ends it too (probe-verified: no further completion), so `Tool canceled by user` results cannot keep a native turn alive; the real gap was the unbounded batch (100+ calls in one response). FIXED: `TOOL_CALLS_PER_RESPONSE_LIMIT`=32 per model response (ids tracked per request, refused ids never re-dispatched on streaming re-delivery); the excess is refused with one identical `Tool call batch limit` error, so a storm also trips `ToolErrorRunGuard` and ends the turn; complete calls with null/whitespace-only arguments are logged (`Degenerate tool call arguments`) to tell model degeneration from serialization desync. Not done: a cancel-run guard (cancel sentinels never reach `process_tool_result` — they are inserted at flush) | fix `464ac1e071` (claim `fc29b35fef`) | this row; test `test_a_tool_call_storm_in_one_response_is_capped_and_ends_the_turn` (fails with the cap lifted) |

## Removed 2026-12-07 (zed lane zed-3fdbfab1@amo, issue 105)

| issue | verdict | landed in | durable record |
|---|---|---|---|
| 105 | Tool-call loop guard was input-keyed — a varying-args error churn (echo t1..t700, byte-identical failure each call) reset its run every call and nothing read tool RESULTS. FIXED: `ToolErrorRunGuard` beside `ToolLoopGuard` in `crates/agent/src/thread.rs` — result-keyed run on the error signature (tool name + first 200 bytes of error text, `floor_char_boundary`-sliced), trip at `TOOL_ERROR_LOOP_LIMIT`=8+1 identical failures, tripping result's content replaced by the notice (`loop_guard_refused_task` analogue), turn ends with `Agent Tool Error Loop Guard Tripped` telemetry; success or a different error resets; cancel sentinel + guard refusal results excluded. Deferred (optional axis, `- [-]` semantics): the per-turn no-success budget for varying-ERROR churn — needs its own false-positive analysis on legitimate error-grinding | fix `e364453698` + issue-file removal `e9cf1385b5` | this row; tests: `test_tool_error_loop_guard_stops_varying_args_failures`, `test_tool_error_loop_guard_trips_alternating_failing_calls`, `test_tool_error_loop_guard_resets_when_error_changes`, `test_tool_error_loop_guard_resets_on_success` (+ `FailingEchoTool` in test_tools, registered in the test profile) |

## Removed 2026-11-06 (zed idle lane, issue 055)

| issue | verdict | landed in | durable record |
|---|---|---|---|
| 055 | native agent request-phase hang never armed the 120s stream idle timeout — no auto retry, turn wedged in `Generating` until the watchdog — FIXED in both request paths | turn loop `08f72a5a7a` + issue-file removal `0b19681fe6` + metadata (title/summary) follow-up `2f170a550c` | the fork_tests doc comments (`test_request_phase_idle_timeout_*`, `test_metadata_request_idle_timeout_*`) carry the scenario records; root cause + evidence live in the fix commits' messages |

## Removed 2026-11-05 (amo-idle hygiene pass)

| issue | verdict | landed in | durable record |
|---|---|---|---|
| 044 | agent-mail m3 inbound + native wake — DONE (plan 043 phase 2) | `569e787480` (retirement commit) | `.plans/043_cross_rig_agent_mail.md` + git history |
| 040 | close noted in plan 039 | `efaa26633e` | git history |
| 041 | closed | `606c3760c4` | git history |
| 023 | transport failures poisoned key backoff as quota verdicts — FIXED, 3 rounds (classifier split, upstream-hint provenance, fail-open verdict-awareness) | `26bb155267` + `fefcf6bfd7` + `4e33ed2386` | this row (the only record; no `.docs` page existed); the open timezone watch item (evidence-gated defer, promoted 2026-09-23) moves to `.issues/007`'s watch list → see below |
| 045 | Windows MSVC real-LiveKit + crash triage — DONE (livekit cfg aligned, PDB archival, cdb workflow, rustc.exe ICE triaged one-off) | `e67ac117eb` + tooling `655bc14343`/`4245c05cad`/`af839a6598` + docs `5b98612959`/`93abc30aa4` | this row; the two owner-gated observation arms (first-restart dump watch, RAM-ballooning check) carry here: symbolize a fresh `CrashDumps` hit with `pdb-archive/655bc14343.pdb`; check Zed.log for LSP notification loops (upstream #57477 pattern) before suspecting LiveKit |
| 046 | agent-mail delivery modes (urgent/steering/queued) — DONE, plan 052 all `[x]` | `ff5546b8a4` | `.plans/052_agent_mail_delivery_modes.md` (DONE) |
| 047 | `test_manual_auto_prompt_forks_claude_thread_above_overflow_gate` ambient-config hermeticity — FIXED | `7c2f1fba27` | this row (one-line test fix; the fix commit's message + this row are the record) |
| 048 | agent-mail fyi mode + broadcast gate + liveness cutoff — DONE, deployed 4 rigs, Claude verdict AGREE ×2 | `eec5d52d88` + fmt `d30a4a3a44` | `.docs/037_agent_mail_fyi_rollout.md`; the deferred fyi-folding follow-up + the owner-side AGENTS.md row move here |

## Removed 2026-11-11 (amo idle lane, issue 058)

| issue | verdict | landed in | durable record |
|---|---|---|---|
| 058 | rsi_loop adoptables — DONE across five tasks: (1) resume-state contract (`chain::resume_state_section` prepended in `make_continue_action`, the single choke point incl. the Phase 2 fork); (2) minimum-runtime guard (`MIN_TURN_RUNTIME_SECS`=10 / `NEAR_INSTANT_LIMIT`=3, both deciders halt); (3) cross-session fork ceiling (`MAX_FORKS_PER_HOUR`=30 rolling hour, enforced at all three fork sites — the audit's real finding: per-chain caps all existed, the fork LINEAGE did not); (4) argv hygiene audited clean (no task text in argv anywhere in this repo's spawn paths); (5) fairness pinning re-homed to riir-ai `.issues/1198` | `0fe7a1355b` (task 2) + `abe3ea3929` (task 1) + `0abbe91876` (task 3); riir-ai `788433454` (task 5 filing) | this row; tests `near_instant_chained_hops_accumulate_until_real_work_resets`, `make_continue_action_prepends_resume_state_without_stacking`, `resume_state_section_absent_without_a_chain`, `fork_ceiling_refuses_after_the_budget_and_recovers_by_pruning` |

## Removed 2026-11-11 (amo idle lane, issue 057)

| issue | verdict | landed in | durable record |
|---|---|---|---|
| 057 | Owner-gate batching + chain KPIs — DONE: both Housekeeping sites wrap the stop prompt with a consolidated `#OwnerGate` demand built from the claimed plans' UNCHECKED gated lines; `chain::chain_kpis` (duration, first plan-gain latency, verdict rounds + turnaround) logged at every chain stop; task 3 (registry frozen-baseline) closed as covered by issue 055's `Baseline`+verify lane (DRY) | this session's auto_prompt commit | the issue file's git life carries the full mapping; tests: `owner_gated_items_come_only_from_claimed_plans_and_gated_lines`, `housekeeping_prompt_gains_the_owner_gate_block_only_when_gates_exist`, `chain_kpis_track_first_gain_and_verdict_turnaround` |

## Removed 2026-11-11 (amo idle lane, issue 056)

| issue | verdict | landed in | durable record |
|---|---|---|---|
| 056 | Guard sets + arm isolation — DONE: hard multi-axis gates via the verify lane's ratio verdicts (any regression refutes), `Baseline.arm` one-knob-per-arm labels into `VerifyLedgerRow.arm`, `quiet_at_start` contention evidence on every run (refuse-to-count beyond refuse-to-start) | `34e43f0bda` + retirement commit | this row; the guard-set discipline (declare wall+compile+binary axes per claim) is the manifest contract in `crates/agent_mail/src/verify.rs` docs |

## Removed 2026-11-11 (amo idle lane, issue 055)

| issue | verdict | landed in | durable record |
|---|---|---|---|
| 055 | Harness verifier-rig separation — DONE: `rig run --verify-manifest` (Exclusive-forced, producing-rig refused), BLAKE3-pinned manifest carrier, `Baseline` ratio-to-baseline verdicts (verified/refuted/incomplete/inconclusive, guard-set: any regression refutes), `RunEnvironment` provenance on every job, `no-result` outcome for missing cells, orchestrator `verify_ledger.jsonl` | `34e43f0bda` (verify.rs + jobs.rs wiring + main.rs CLI) | the issue file's git life carries the design + manifest example; tests: `verify_verdicts_follow_the_noise_floor_and_metric_directions`, `verify_run_computes_ratios_and_writes_the_referee_ledger`, `a_verify_run_without_its_result_file_is_no_result`, `pick_rig_never_lands_a_verify_run_on_the_producing_rig`, `manifest_hashes_stably` |

## Removed 2026-11-11 (amo idle lane, issue 059)

| issue | verdict | landed in | durable record |
|---|---|---|---|
| 059 | `test_agent_mail_broadcast_respects_liveness_cutoff` "reads real `~/.agent-mail`" — NOT REPRODUCIBLE: single test (23/23) and full suite (843/0) pass on live amo at the same tree that failed that morning; dependency audit found no reachable real-home read (temp-dir injection covers sender + bridge; `start_if_installed` is `cfg!(test)`-gated; other `from_env` callers unlinked/off-path). Filed `set_var("AGENT_MAIL_HOME")` fix REJECTED: process-global env mutation under a parallel harness guarding a nonexistent path. Suspected real mechanism: real-clock reads vs the mock executor clock (backward wall-step ⇒ exactly the observed 0). Self-adjudicated while the verdict reviewer was rate-limited | evidence + audit in the issue file's life (`git log --follow`), removal commit | this row; if it recurs, re-file WITH the failing assertion output + `date` + env state captured at failure |

## Removed 2026-11-11 (amo idle lane, issue 054)

| issue | verdict | landed in | durable record |
|---|---|---|---|
| 054 | rig-job runner SSH auth on amo (`Host key verification failed`) — FIXED both halves: stale known_hosts entries on amo+m3 healed, and amo→m3 legs must use `kat@` (m3's `katopz` account has no authorized_keys); full mesh verified 2026-11-06 | fixed 2026-11-06 (ops-only, no repo commit); this removal commit is the record | this row. Carried forward: (a) amo cannot reach m3 LAN IPs (192.168.1.34/.36 — m3 firewall stealth mode drops amo-originated legs); Tailscale legs unaffected, fleet routes over Tailscale by design — LAN acceleration needs an m3 firewall allow-rule for amo. (b) If fresh Tailscale/LAN IP churn re-exposes batch-mode prompt-death, re-file in the agent-mail runner source (outside this repo) for `HostKeyAlias`/`StrictHostKeyChecking=accept-new` on fleet-internal legs |

## Removed 2026-12-03 (zed-38fc5058@amo, the fix-all-issues lane, second pass)

| issue | verdict | landed in | durable record |
|---|---|---|---|
| 007 | auto_prompt death spiral — DONE (both fixes landed 2026-09: `e2c73b2972` RetryAfterBackoff guard + `2047a3a60f` serde-default Quaternary migration; the deferred live-GOAT item stays watch-listed below) | commits in the issue's life | this row + the watch item; the two regression guards added with the fixes are the standing coverage |
| 012 | gemini-web provider — DEAD (captcha wall), code removed; tombstone fulfilled | the removal commits in the issue's life | this row + watch item: do NOT retry `gemini.google.com` via CDP without a captcha-solving story |
| 013 | Zed Dev.app slow first-launch — environmental (Gatekeeper re-validation over the slow ExFAT SDXC card), not a code bug; DEFERRED as recorded | none (ops-only) | this row; candidate mitigations live in the issue's git life (`git log --follow`) |
| 037 | verdict reviewer lane reliability — tasks 1+2+3 LANDED (`0145308da0` classify/failover/retry + scorer reliability block); task 4 (the <10% abort+error gate) is a passive measurement bound to the next bench-001 re-run | `0145308da0` | this row + the gate moves to `.benchmarks/001_verdict_ping_pong_goat.md`'s checklist (checked at every +20 ON chains alongside matched_bins) |
| 085 | idle-rig rehome — DONE (`rig move`, `--movable/--pin`, the idle-rig incident, watchdog auto-move) | the issue's landing commit (2026-11-30) | this row; the binary-rebuild note is moot — this lane rebuilt+shipped agent-mail 2026-12-03 |
| 086 | fleet git hygiene — DONE (`rig sync` + `rig branch-check` + watchdog integration) | the issue's landing commit (2026-11-30) | this row |
| 067 | verdict advisor route — LANDED default-off (`2db38f44e8`); the pinned-session end-to-end test LANDED (`921db21387`, FakeSessionModels + 3 tests, mutation-checked); remaining items were runtime/deferred | `2db38f44e8` + `921db21387` | this row + watch items (first real verdict rides the rebuilt Zed with the setting on; PSA measurement + bench A/B stay deferred) |
| 068 | MCP secrets in Claude argv — v1 LANDED (`2db38f44e8`, placeholders + env meta, reproducer-verified); the rebuilt-Zed check rides the next natural Claude session; the z.ai KEY ROLL stays owner-gated (watch item below) | `2db38f44e8` | this row + the owner-gated watch item |
| 069 | agent-mail Windows schtasks residue — T1+T2 LANDED (`windows_task.rs` self-expiring one-shots + loud delete logging); the WIP was preserved on `wip/issue069-windows-task-xml` (`64873df343`) and the clone healed; T3 (the ~111 dead entries) stays owner-gated: admin elevation on the 4090 | `c803b0f042`/`0f7f493ce6` lineage | this row + the owner-gated watch item (the elevated-PowerShell filter command is in the issue's git life) |
| 087 | job worktrees under %TEMP% broke `../<sibling>` path deps — FIXED: worktrees land beside the repo (`<repo parent>/<repo>-job-<id8>`), clash refuses, cleanup contract kept (target dir by explicit suffix — a dotted repo name would have been mangled by with_extension) | `644ddcb2aa` | this row; tests: placement + sibling canonicalization + cleanup, clash refusal, dotted-name target dir |
| 088 | rig queue had no tenancy — DONE: `JobSpec.tenant` + `--tenant`, per-rig quota rows in rigs.json enforced in admit (running cap + queued share, cap releases on end), per-tenant waiting-age fairness rank under the tier key, same-tenant-only `--key` joins (typed cross-tenant refusal), tenant column + waited-vs-ran census on `rig status`/fleet-cache/fleet_web, lifecycle mail + watchdog incidents carry it; unset-tenant byte-identity pinned over sort+admit+serialize | `cfbc925b61` | this row; the sprint!303 T10 law (extend this queue, never build a parallel one) satisfied in-crate |
| 089 | wake indicator only in history — FIXED, root cause NOT the issue's suspects: evictable-view pruning + waiting flag cleared by any non-fyi mail + no rebuild on arm; the spool snapshot (per-inbox soonest due) is now the single source of truth, published via a MailInboxes global the sidebar observes | `3c62f26de9` | this row; follow-ups → `.issues/094` |
| 090 | due wake not reactivating the thread — FIXED, root cause (reproduced by test): resume pins never released → after 8 resumes mail_budget went None for the process lifetime; pins now release when idle-and-not-expecting, one log line per hop, host checked before the claim, cross-poller double-resume prevented | `3c62f26de9` | this row; follow-ups (cold-start host, external-ACP routing, real-restart variant) → `.issues/094` rows C/D |
| 091 | rig panel Boss section — DONE: heartbeat pill, incidents with next gated action, recent-actions feed (state.json extended serde-compatibly, atomic writes), open-work snapshot, fleet view via RigProbe.boss; bonus peer-rig stale-watchdog incident; pure decide_round shared by the gate and the preview (1,152-shape grid test) | `ada984f4cd` | this row; two premise corrections recorded in the commit message |
| 092 | live-row status icons — FIXED: permanent Error was chain_status folding a hidden predecessor's Error onto the head (had_error itself clears on the next turn); missing spinner was view-less pinned threads — rendered from the registry snapshot; 12 tests each verified to fail without its fix | `3c62f26de9` | this row |
| 093 | worktree cwd contract undocumented, no spawn disclosure — DONE: `# cwd:` + `# worktree:` log lines before any script output; contract in `rig run --help` + JobSpec docs; the mirror-shape question decided by filing `.issues/095` | `644ddcb2aa` | this row |
| 094 | mailroom hardening + wake follow-ups — A (per-row tolerance) `496de7cd6f`, B (evictable-view guard) `79e37fb0d0`, C DECIDED Route B (hooks own live external wakes), D (panel-eager native connection: settings gate, local-only mail home, shutdown breaks the pin cycle, zero-session due-wake test) `4856050ccd` | `4856050ccd` | this row; C follow-ups (i) real-app hook wake, (ii) dead external-session relaunch → `.issues/096`; D's real-boot variant rides 063's post-restart probe |
| 095 | `--mirror repo@sha` sibling pairs — DONE shape (b): one per-job root for primary+siblings, undeclared/escaping path deps fail at start, one quoted SSH probe, refusals + 8-cap, rollback + root teardown, mirror set in `--key` identity; non-mirror 087 layout byte-identical; also 093's `cd <repo>` residual | `736f86f58f` | this row; shape (a) (`cargo metadata` sugar) left as later sugar per the verdict |

## Removed 2026-12-07 (zed fleet lane on amo — issue 103 landed; 100 folded)

| issue | verdict | landed in | durable record |
|---|---|---|---|
| 105 | queued mail to a busy thread parked until the turn's natural end (multi-hour swallow under fleet turn lengths; owner verdict: inject at the next boundary) — LANDED: both post paths (`post_thread_message` busy arm + the agent-mail bridge's `post_agent_mail` busy branch — the second site the issue's code read missed, caught by the failing tests) set `end_turn_at_next_boundary` for waking modes; fyi keeps park-no-wake, urgent keeps preempt, idle delivery unchanged; the user-cancelled guard (mail parks across a `Cancelled` stop) now has its first test; doc surfaces moved (CLI help, tool schemas, field docs) — the fleet AGENTS.md cross-rig section is owner-side, flagged in the close note | `7305d2169d` (claim `4761aeea6f`) | this row; queued/steering now differ only on paper per the owner call; tests: boundary-set+delivery, fyi-no-boundary, cancelled-park, updated busy-park pair |
| 106 | agent-panel auto-prompt toggle not persisted per thread (reopening from history randomly showed it back ON) — LANDED: `ForkAgentPanelState::per_thread_auto_prompt` (session id → last toggle choice, written by the `ToggleAutoPrompt` handler); recreated `ThreadView` resolves explicit initial-content > the thread's record > the panel default (`resolve_auto_prompt_fallback`); `AgentInitialContent::ContentBlock.auto_prompt_enabled` became `Option<bool>` so panel-default-carrying history/draft loads (`None`) stop overruling a thread's own OFF — the exact "randomly back ON" mechanism | `e19764a882` (claim `5cf1de3b29`) | this row; tests: toggle recording survives view eviction/navigation + the resolution-order chain; recorded limit: the map is process-lifetime (restart resets to the panel default — consistent with the chain machinery being in-process) |
| 104 | mail-thread cap stalled due delivery behind idle threads — LANDED: the cap map counts turns in flight only (idle-armed parked threads keep the issue-075 waiting-pin keep-alive without consuming a slot; concurrent turns stay capped — the 099 model-pool guard intact); stale-inbox drain (`Mailroom::retire_inbox` → `dead/`, outside every scan, never deleted, 14d `MAIL_RETIRE_MIN_AGE`, budget-independent via `resolve_route_retire`); stall log full-list-once + one-liners with streak/cap; live-address disambiguation for dead `zed-<name>` spellings | `764a0c8d67` (claim `e8b4937311`) | this row + the close note in the issue's git life (`git log --follow`); the cap-split integration test is the standing regression guard (mutation-verified) |
| 103 | post-turn `<stop>` adjudication was prose-keyed → machine-decidable NOTHING token — LANDED: `remaining_work::NOTHING_TOKEN` parsed at the §(3) first-content position (recognized label colon, or the line after a pure bold/heading label; word-boundary enforced, mid-prose colons never re-anchor); both directions ride the shared parser — `section_indicates_no_remaining_work` accepts token OR prose cue, `section_work_override` rejects real work under either (plain unmarked bullets now override, scan stops at the next bold label/heading so plan-state bookkeeping never overrides; deferred-marked and nothing-stated items stay exempt); `stop_keyword_violation_prompt` + `.rules` "Ending an auto-prompt chain" carry the contract; all three decision paths (`decide_precheck`/`decide_claude`/`stop_keyword_outcome`) + the overflow fork machine (`extract_summary_next_steps` → §(3) NOTHING → `NothingLeft` idle-loop fall-through) read it | `e2a8696587` (claim `6c693aa2e7`) | this row + the `.rules` token law; 9 unit + 4 outcome tests (token hold → housekeeping→halt; advisory-bullets-without-token → corrective re-prompt same-thread; token+open-bullet → re-prompt; overflow+token → defer); behavior change: §(3) prose-nothing + unmarked plain bullets (the measured "nothing owed" + advisory shape) now re-prompts once, teaching the token, repeat-guard honors the second stop |
| 100 | agent_mail `rig status` starvation visibility — CLOSED by its lane 2026-12-05 (T-a..T-d all `[x]`, file retained by that lane; folded here per the noise-reduction rule) | `8918c4cb6f` + fmt `1b544fd41a` (agent_mail lib 257/0 + bin 13/0, installed amo+bmo) | its git life (`git log --follow -- .issues/100_*.md`) + this row; the optional aging design stays routed to a scheduler-owner lane per seal-sprints sprint!346 `cae74b7` |

## Test-infra fix 2026-12-07 (zed fleet lane on amo)

| item | record | landed in | durable record |
|---|---|---|---|
| flaky `test_scheduled_mail_due_within_a_tick_is_not_armed` (raced a 100ms real-wall-clock window between the schedule and the poller's due reads; bit under load) — the 105-session deferred follow-up | `Mailroom` clock injection: `MailClock` + `with_clock`/`now`; the scheduling lane (`deliver` future-filter, `promote_due`, the bridge's `spool_wakes` arm-after horizon) reads the room clock, everything else keeps the wall clock; hook sub-mailrooms inherit it. The test steps a `SteppedClock` (both phases deterministic, 5/5 green) and now also pins the promote+claim leg past due | this commit | this row |

## Carried-forward watch/deferred items (from the removed files)

- **007's live GOAT check**: verify no failed-thread cascade during the next natural all-slots-rate-limited event, and that the persisted-health v1→v2 migration survives a real restart against a pre-Quaternary file. Unblock: that event itself (or a deliberate off-hours quota-exhaustion window) — not fabricatable without burning real quota. The two regression guards added with the fixes are the standing coverage until then.
- **012's tombstone**: do not retry `gemini.google.com` via CDP without a captcha-solving story; the provider code was removed once already.
- **037's gate**: abort+error < 10% checked at every +20 ON chains in the next bench-001 re-run; if still over, default-on is questionable for that reason alone. Lives in the bench doc's checklist now.
- **067's armed runtime items**: (a) `agent.verdict_advisor` is enabled in amo settings — the next natural `request_verdict` through the rebuilt Zed is the first-real-verdict trial (scorer rows will read `claude_code+advisor`); (b) PSA quota measurement (Fable weekly meter before/after N advisor verdicts) needs the owner's usage page; (c) bench 001 A/B (agreement quality + abort rate, advisor vs plain) gates any default flip.
- **068's owner key roll**: the z.ai key sat in one Claude session transcript pre-v1 — treat it as EXPOSED until rolled. Owner-only (credential).
- **069's T3 elevated sweep**: ~111 dead `\agent-mail-<uuid>` one-shot tasks + the spent `agent-mail-i635-wakes` stopgap on the 4090, Administrators-owned; the filter command is preserved in the issue's git life (`git log --follow -- .issues/069_agent_mail_windows_schtask_residue.md`). New-shape tasks self-expire, so the pile stops growing; residue stop-date = max 73 h after the last old-shape task.
- **023's timezone watch**: confirm which timezone Z.AI's reset timestamp
  carries (UTC+8 / UTC / account-local). Unblock: a captured raw 429 body in
  `Zed.log` (`body retry hint: reset at ...` line since `0670cffb71`), or Z.AI
  documenting it. Parse stays self-healing meanwhile.
- **045's owner-gated restart watch**: the first restart of the real-LiveKit
  msvc build; fresh dump → symbolize with `pdb-archive/655bc14343.pdb`;
  RAM-ballooning → check LSP notification loops first.
- **048's deferred follow-ups**: (a) fold parked fyi into the running turn's
  context (needs a mid-turn injection mechanism — steering-like); (b) the
  owner's AGENTS.md documents `--mode fyi` (owner-owned file).

## Removed 2026-12-08 (zed fleet lane on amo — the sprint!346 T5 tune lane)

| issue | verdict | landed in | durable record |
|---|---|---|---|
| 108 | the three sprint!346 T5 asks LANDED — (1) decide-window POISON → `NoticeKind::Decision` → `MailMode::Urgent` (STARTED + the auto-cancel stay FYI per issue 076; Terminal keeps the configured mode; first-poison-only coalescing stands; the issue-105 owner verdict keeps urgent = preempt); (2) the blip arm → `POISON_BLIP_NAMES [syspolicyd, mds_stores, mds]` — lone, exact-name, same 60 s grace, promote-on-persist, and the lone law is per NAME (one syspolicyd + one mds_stores over one file storm stays watched; x2 of one name is contention); the end-mail TOLERATED line names the class + daemons seen; (3) fleet-web `Origin::fleet()` — a memo older than `FLEET_TTL` (15 s) is a MISS and re-probes under the single-flight lock (after 120 s idle the refresher parks and the memo aged hours; the first watcher got hours-old queue rows and flagged a vanished job 4×); the probe round is bounded by the rigs' own probe timeouts, the cost a cold start already pays | `cb059f2837` | this row; agent_mail lib 267/0 (6 new tests) + fleet_web 13/0 (fresh-served + stale-is-a-miss), clippy `-D warnings` clean, `cargo refine` dry-run 0 oracle-anchored; both binaries reinstalled (now resolving the CANONICAL zed repo — both prior installs came from temp job dirs) + fleet-web restarted 2026-12-08 17:21; rollout note: in-flight `rig exec` runners keep the old FYI/blip behavior until they finish, the Zed-embedded panel is reap-only so the poison path is fully covered by the CLI |
| 109 | the idle-rig auto-move FIRED ON THE QUIET RIG (`idle_rig_parts` → `(quiet, job)` bound as `(busy, job)`; `move-local` ran where the job does not live, so every move refused and fell back to mail — zero `Move` actions in watch/state.json) — FIXED: `try_auto_move` resolves the owning rig off the probes (`movable_job_owner`) and issues the move there; the fit gate now requires the busy rig's OS when a job declares no caps (a windows/cuda 4090 no longer "fits" macos shell jobs); new `boss:starved:<rig>` rule (probe.starvation for `BOSS_MIN_TICKS`, nothing managed running, not quiet) mails each starved job's `notify` address (reset key = starved id set), never `*@rig`; `jobs::starves_while_not_quiet` is the single shared predicate | `78cdcd5edf` | this row; agent_mail 270/0 (3 new tests — the fire-path test fails on the old quiet-rig wiring), clippy clean |
