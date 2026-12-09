# 056 — Boss: hourly fleet housekeeping + false-stop forensics (fallback when auto_prompt & the watchdog both miss)
Status: verdict AGREE (round 4/5 diff-check) — boss LIVE on amo (+ low-priority >2h demote rule, owner decree 2026-12-09, 516d30faef) (state.json fires `boss:queue:*` per repo, wakes `*@4090` hourly on cooldown; rollback `boss: false` in watch.json) — worker side LIVE on m3 (Zed Dev 2026-11-13 carries stop markers + fleet-context counts); incident-validated 2026-11-13 (below); drain round LIVE (below): the boss inbox is drainable and wakes go out from the excluded orchestrator sink — remaining: skill/AGENTS sync drift is owner-tended

## Why (the incident that triggered this)

Thread `riir-refine idle loop housekeeping resume` stopped "cleanly" while open,
unclaimed issues remained (`/Users/katopz/git/katgpt-rs/.issues` 991–993,
`/Users/katopz/git/riir-refine/.issues` 216–224). Its final summary:

> (3) What remains: all with the m3 lane / the owner — run-7 freeze bench
> (AC-gated …), the ONE combined round-3 re-verdict …, then the send (owner go
> + gh-outbound-pr seal + the two owner rulings). Plan 360/Batch 349 claimed by
> zed-m3-b349. My lane has no open items: 218 yielded, P114 (sec-batch gated),
> P115 (owner-gated), walk #25 Thu.
> (4) … Stopping cleanly — the next unit (if the loop re-fires) is the ordinary
> queue, not 218.

## Root cause (verified in code, not guessed)

- Every `(3)` bullet carried deferral vocabulary (`AC-gated`, `owner-gated`,
  `owner go`) → `section_all_deferred`/`DEFERRED_ITEM_MARKERS`
  (`crates/auto_prompt/src/remaining_work.rs`) →
  `SummaryContinuation::AllDeferred` → `summary_declares_terminal` →
  `KeywordStop::Terminal` in `classify_keyword_stop`
  (`crates/auto_prompt/src/auto_prompt.rs`). Plan-031 policy: **terminal stop,
  no housekeeping pass** — "gated work is not picked up autonomously and
  unrelated housekeeping would run uninvited". The harness worked as designed.
- The worker scoped "what remains" to **its own lane**. The ordinary queue
  (other lanes' `.issues`) is real, actionable, ungated — and nothing re-fires
  the loop once the chain halts. The worker never saw the queue: fleet-cache
  carried rigs/jobs only, not repo `.issues` counts.
- Plan 048's watchdog (`agent-mail rig watch`,
  `crates/agent_mail/src/watch.rs`) does not see this either:
  - *Stalled agent* skips auto_prompt-owned sessions (6 h window,
    `mark_auto_prompt_owned`/`auto_prompt_owns`) and a thread that ended with a
    **finished summary is not a stall** by definition.
  - *Idle* rule compares QUIET rigs vs **queued agent-mail jobs**, not repo
    `.issues` on disk.
- Conclusion: three layers (worker judgment, auto_prompt per-thread reflex,
  048 fleet watchdog) all have a blind spot at "ordinary queue unclaimed while
  the rig is quiet". The **boss** is the missing fourth opinion — a fallback,
  not a replacement (plan 050's split stays: auto_prompt = reflex,
  watchdog = fleet incidents, boss = hourly queue ownership + stop forensics
  + stale-mail pickup).

## Owner direction (2026-11-11 — supersedes earlier gating)

1. **Claimed-but-stopped counts**: a claim whose lease expired (holder stopped
   working) makes the item actionable again — `open_item`'s lease-expiry
   semantics already do this; the boss rule adds the complementary live
   check (a live agent/process actually inside the repo means it is worked).
2. **Benchmark routine + boundary check-up** are explicit housekeeping
   checklist items (were missing from the plan's checklist).
3. **Compaction scope**: history .md, AGENTS.md, AND code comments — stale
   references to long-gone issues cost tokens on every read; keep only the
   fact and the critical note, never the full issue narrative.
4. **Implement the remains — no more parking work as owner-gated.** The only
   owner gate is a credential/secret touch to deploy. Everything else that
   would have been "owner-gated" is resolved by asking Claude for the verdict
   (recorded) and self-logging. Codified in `~/.config/zed/AGENTS.md`
   (synced to m3/4090).
5. **Unread mail**: pending mail with no live agent to open it (the m3→amo
   case) is the boss's to open.

## Design (as implemented)

- `crates/agent_mail/src/boss.rs` — the lane, on the watchdog substrate
  (`Incident { fingerprint, detail, min_ticks }`, cooldown, owner escalation
  as-is). Config: `boss: bool` (default **on**; `boss: false` in watch.json
  disables) + `boss_exclude_repos` (default seal-game-editor, sealm-toolkit).
  Cadence: `min_ticks = 6` on the 10-min tick (~hourly); mail rule 3 ticks.
- Rules (deterministic, 0-token, pure over the fleet snapshot):
  - **R-unclaimed-queue** (`boss:queue:<repo>`): repo holds actionable
    `.plans`/`.issues` items (`open_item`: status not done + claim lease
    expired — claimed-but-stopped counts) AND no live agent or busy contender
    inside `/git/<repo>` on any rig AND a QUIET accepts-jobs rig exists
    (m3 excluded via `accepts_jobs`). Fingerprint = repo (stable; the
    cooldown/escalation machinery bounds repetition).
  - **R-false-stop** (`boss:false-stop:<session>`): auto_prompt recorded the
    chain's stop via `boss::note_stop` (`~/.agent-mail/watch/thread_ends/`),
    kind = `stop-keyword-terminal` (the incident class), within 1 h, and that
    session's repo still holds actionable items.
  - **R-unread-mail** (`boss:unread-mail`): aggregate incident for pending
    mail past a 30-min grace in inboxes whose addressee is not live on any
    rig — excluding system inboxes (`_`-prefixed, `jobs`, `watch-*` waiter
    inboxes, owner inbox, local OS user's inbox). Only when a live Zed
    exists on this rig (with none, plan 053's `zed-wake` launchd job owns
    the wake).
- **Action**: boss incidents skip the LLM orchestrator — `deliver_boss` mails
  `*@<target>` (first free agent; local rig for mail incidents, lowest-name
  QUIET rig otherwise) with the bounded housekeeping contract
  (`housekeeping_prompt`): at most 5 checklist units, claim with
  `**Claimed:**` leases, checklist = git hygiene (bmo via `rig run bmo
  --shared`) → boundary check-up → repo queues → mail drain → benchmark
  routine → compaction (history .md + AGENTS.md + code comments, facts and
  critical notes only) → `cargo refine` tiers → research last. The woken
  thread ends with a normal summary; its own all-deferred stop is then the
  correct ending, and the boss may re-fire on new incidents only.
- **W0** (`fleet-cache.json.issues` + `rig::cached_fleet_issues` +
  `peer_states::fleet_context`): every full `rig status` now writes per-repo
  actionable counts; auto_prompt's deciders see "Unclaimed actionable issues:
  katgpt-rs 2 · …" so a "lane empty" summary cannot silently fold the queue
  into "gated". Root-cause fix, ships first.
- **Markers**: `auto_prompt::stop_keyword_outcome` records
  `note_chain_stop` for the three Stopped arms (terminal / repeated / final)
  with cwd + had_summary. Guarded by `cfg!(test)` so tests never write into
  the real `~/.agent-mail`.
- **Deviations from the round-2-agreed design** (owner direction supersedes):
  flag defaults ON (not off+one-week measurement); thread-end markers via
  mailroom files instead of `rig probe` fields (same determinism, less
  plumbing); `*@rig` wake instead of literal new-thread spawn (plan 053's
  spawn/resume machinery takes over once the agent is woken); `rig probe`
  end-reason fields dropped in favor of the markers.

## Do NOT loosen

`AllDeferred → Terminal` in auto_prompt stays (plan-031's "no uninvited
housekeeping from a worker thread" is correct); the boss is the *invited*
housekeeper at the fleet layer.

## Verdict log

- **Round 1 — REVISE** (Claude reviewer, `<session 5cb6c933>`): fix sidebar
  doc-comment misplacement + per-render `rigs.json` I/O + rustfmt (done,
  landed with the UI commit); boss: W0 first, actionable-only trigger with
  id-set fingerprints, registry-based claims, bounded spawn, bmo limits, m3
  excluded, feature flag + false-stop counter, min_ticks=6.
- **Round 2 — AGREE** (same reviewer session): UI fixes verified, plan
  covers every round-1 point. Non-blocking follow-ups: status line rule
  (done), `dot_separator` export (deferred), `.issues/059` for the
  mail-liveness test isolation bug (filed).
- **Round 3 — REVISE** (`<session 2f16b6d4>`): implementation review found
  six defect classes — (a) boss incidents hit the 3-round owner escalation
  (storm + gating-law violation) and the 30-min cooldown is shorter than a
  housekeeping run; (b) unread-mail misclassifications (`orchestrator`/
  `boss` reply sinks, placeholder inboxes, remote human inboxes,
  `deliver_at` aging); (c) false-stop needed 6 ticks but its marker
  survives ~1 h (would never fire) + `cfg!(test)` guard scope + doc-comment
  misplacement; (d) default-on accepted under the gating law; (e)
  `deliver_boss` double-wake (one mail per incident, same resolved agent);
  (f) idle agents in a repo suppressed the queue rule forever. All fixed in
  `b6bfd21598`: never-escalate + 60-min cooldown + work-set `reset_key`
  restarts; per-target combined mail + false-stop subsumes the queue rule;
  config `boss_exclude_inboxes` + `deliver_at` aging + `BOSS_STOP_TICKS=2`;
  deps-dir test guard + restored doc; only generating or <60-min-idle
  agents count as working.
- **Round 4 — REVISE (narrow)** (same session): five of six round-3 classes
  verified fixed; two blockers — the `reset_key` reset bypassed the
  cooldown (the woken agent's own claim changes the key within seconds →
  re-wake every tick) and `rustfmt` failed on `watch.rs`. Fixed in
  `55ac424f19`: cooldown anchored to `last_woke_ms` (not `rounds`), a
  GROWN queue re-fires after a 20-min regrow window, gate extracted into
  a pure `gate_round` with a regression test (claim-inside-cooldown
  holds, regrow fires, boss wakes-never-escalates, ordinary escalation
  preserved); `cargo fmt` run; `BOSS_COOLDOWN_MS` doc restored to
  `deliver_boss`; prompt continuation fixed.
- **Round 4/5 — AGREE** (same session): diff-check of `55ac424f19` —
  cooldown anchored to `last_woke_ms` (a claim inside the cooldown holds;
  a GROWN queue re-fires after the 20-min regrow window; numeric count
  compare), ordinary-incident behavior byte-identical, pure `gate_round`
  + regression tests, fmt clean. Non-blocking notes: growth seen only on
  the key-change tick (conservative, fine); test hand-sets some state
  (harmless).
- **Round 5 — pending**: diff-check of the two round-4 blockers (reviewer
  pre-agreed AGREE once they land).

## Incident validation — 2026-11-13 (seal-sprints false-stop)

An m3 housekeeping lane ended with "Nothing actionable left" while this boss had
`boss:queue:seal-sprints` open since 2026-11-12 (17 actionable items incl.
`.issues/031`; 211 ticks; hourly combined wakes to `*@4090`, e.g. 04:37 + 04:58 UTC).
The boss's `scan_open_work` mechanically refuted the lane's prose — derived counts
beat summary claims, exactly the W0 design. The lane's failure was doctrine, not
deploy: its worker binary carries the fleet-context counts (`seal-sprints: 16` in
m3's `fleet-cache.json`) and it still wrote a scoped-sweep conclusion as a fleet-wide
negative, in a message that dropped the `## Summary` format. Owner decree same day:
**terminal-scope law** + **filing-is-not-routing** codified in `~/.config/zed/AGENTS.md`
(m3) / `AppData/Roaming/Zed/AGENTS.md` (4090) / amo's copy, and in the riir-refine
Protocol H — emptiness claims must cite derived counts; box-scoped emptiness says
"from this box"; an issue without a `**Claimed:**` line is unowned and the sweep that
finds it owes the route. Observation, not a defect: queues nothing ever claims
(riir-auth: 33 rounds) re-fire hourly forever — wakes-never-escalate is deliberate
(round-3 gating-law fix); revisit only if wake token cost shows up.

## Drain round — the boss answers its inbox (2026-11-13)

Incident: `boss@amo` held 93 unread envelopes (Nov 11–13) — hourly run reports from the
4090 lane, sprint!027/028 landing notices from m3, the riir-game-sdk 055 work order —
with no reader anywhere: `"boss"` sat in `default_boss_exclude_inboxes` (the round-3
reply-sink fix), so the `boss:unread-mail` rule could never route a drain. Owner
direction: the boss wakes up and answers its mail.

Changes (`fix:` commit, 2026-11-13):
- `"boss"` removed from `default_boss_exclude_inboxes`; field doc updated. Mail
  addressed to the boss now ages into the `boss:unread-mail` incident and gets drained
  (`agent-mail peek --as boss` / `recv --as boss`, oldest first; `recv` claims new→cur,
  so the incident refires only for what is left).
- **Wake sender identity is now `orchestrator@<rig>`, not `boss@<rig>`** — deliberate,
  not a regression: `deliver_boss` composes from the excluded `orchestrator` sink so a
  lane replying to its waker lands in a no-reader inbox instead of refilling the boss
  inbox the drain just emptied (the round-3 sink loop, broken at the transport layer).
  fyi mode was rejected: an all-fyi batch never wakes an idle target, which would
  silence the wake itself.
- `housekeeping_prompt`: the summary is the report — never mail a copy to
  `boss@*`/`orchestrator@*`; item 4 carries the literal peek/recv commands, oldest-first
  batches, read-and-archive for status/run reports, answer-or-route for real requests,
  never reply into a sink.
- Tests: convergence test `a_lane_reply_to_a_boss_wake_never_re_fires_the_drain`
  (order → drain wake → consume → lane reply → scan shows no new incident), flipped
  `stale_mail_skips_system_owner_live_and_fresh_inboxes`, prompt completeness extended;
  agent_mail 96 pass, `./script/clippy -p agent_mail` deny-warnings clean.

Verdict log: round 1 REVISE (claude reviewer `<session f6ff9772>`: self-feeding
loop unhandled, missing literal recv command, convergence test required, hand-route
the actionable backlog) → fixes above → round 2 AGREE (same session; noted the
orchestrator sink grows unbounded — tracked in `zed/.issues/062`, and asked for this
sender-identity sentence).

Backlog routing (filing-is-not-routing): sprint!027 (ccca5230) + sprint!028 (68d264d3)
review requests mailed to `*@4090`; riir-game-sdk 055 work order claimed with a lease
in its plan doc (amo lane). The remaining ~90 status reports drain via the rule itself
once the new binary is live (`cargo install --path crates/agent_mail --force`;
launchd `dev.agent-mail.watch` spawns it per tick).

## Tasks

- [x] W0: actionable `.issues` counts → `fleet-cache.json` +
      `peer_states::fleet_context` (root-cause fix; shipped first)
- [x] W1: boss rules in `crates/agent_mail/src/boss.rs`
      (R-unclaimed-queue + R-false-stop + R-unread-mail) behind the `boss`
      flag, `min_ticks = 6`/`3`, quiet per-tick accounting, lease-based
      claims with expired-lease = actionable
- [x] W2: bounded housekeeping prompt + `deliver_boss` (`*@<target>` wake,
      m3 excluded, local-rig targeting for mail incidents)
- [x] W3: bmo lane folded into the checklist (item 1: `agent-mail rig run
      bmo --shared -- <command>`; merged-only branches, cwd-live worktree
      guard, stashes reported not dropped)
- [x] W4: thread-end markers (`boss::note_stop` / `recent_thread_ends`) +
      auto_prompt `note_chain_stop` (deviation from probe-fields design,
      recorded above)
- [x] W5: tests — boss rules (queue/false-stop/unread-mail/lease semantics),
      scan + counts, marker roundtrip, prompt completeness, WatchConfig
      serde defaults, backlog regression (agent_mail 60 + auto_prompt 486
      pass)
- [x] W6: verdict loop closed — round 3 REVISE → hardening `b6bfd21598` →
      round 4 narrow REVISE → `55ac424f19` → AGREE (diff-check)
- [x] Owner follow-ups folded in: claimed-but-stopped accounting (lease
      expiry + live-in-repo check), benchmark routine + boundary check-up as
      checklist items, compaction scope incl. code comments, un-gating law
- [x] Incident validation 2026-11-13 (seal-sprints false-stop): boss derived
      counts refuted the lane's prose; terminal-scope law + filing-is-not-routing
      landed in AGENTS.md (m3/amo/4090) + riir-refine Protocol H
- [x] Low-priority demote rule 2026-12-09 (owner decree: any queued job
      estimated above two hours is low priority — the manual 4-round i666
      bottom-swap saga is what this automates): `boss:low-priority:<rig>`
      incident names the exact `agent-mail rig set <rig> <id> --est 24h`
      commands (in-place re-tier, never cancel; urgent and already-days-tier
      jobs untouched; running jobs forward-only); landed 516d30faef.
- [x] Drain round 2026-11-13: boss inbox drainable (exclude-list), wakes sent
      from the excluded orchestrator sink, bounded drain contract in the prompt,
      convergence test, verdict AGREE round 2 (`<session f6ff9772>`); orchestrator
      sink retention filed as `zed/.issues/062`

## References

- `crates/agent_mail/src/boss.rs` — the lane
- `crates/agent_mail/src/watch.rs` — tick wiring, `deliver_boss`,
  `WatchConfig.boss`, `backlog` (now built on `scan_open_work`)
- `crates/agent_mail/src/rig.rs` — `FleetCache.issues`,
  `cached_fleet_issues`
- `crates/auto_prompt/src/peer_states.rs` — unclaimed-queue context line
- `crates/auto_prompt/src/auto_prompt.rs` — `note_chain_stop`
- `crates/auto_prompt/src/remaining_work.rs` — `SummaryContinuation`,
  `section_all_deferred`, `DEFERRED_ITEM_MARKERS`
- `crates/agent_mail/src/zed_wake.rs` — the no-Zed wake (plan 053), which
  the unread-mail rule defers to
- Plans: 048 (watchdog substrate), 050 (auto_prompt ↔ orchestrator split),
  036 (verdict reviewer), 053 (mail-spawned threads), 055 (tried-steps
  ledger), 031 (all-deferred policy)
