# i118 — native thread over the overflow threshold stops bare after a mail turn; no Summary, no fork, human must type

**Status:** FIXED 2026-12-10 (zed-96@amo): gaps 1–5 in 8453e52cc8, gap 6 + log retention in 568cd8ac8f, gap 7 in 2420a8b1ef. Awaiting live confirmation on the new build (amo + m3). Originally owner-reported (m3). Routed to amo (zed lane). Follows i117 (`e59624d4cd` fixed the sticky boundary flag; this is what is still left).

## Symptom (owner words)

"When it gets mailed, the next action suddenly stops after 1 request, so I have to type `summary` to trigger it." Before `e59624d4cd` the thread stopped after EVERY turn; after it, one human message gets it going again, but it still stops once and waits for a human. Native agent (GLM) only. The thread is usually over the context-overflow threshold at the time: it should write the five-part `## Summary` and let auto_prompt fork a new thread, but it just stops.

## Evidence — thread `5fb8f062-670e-4add-bde0-69bf1ee3eafd` (inbox `zed-5fb8f062@m3`, "[zedbug]sprint 343 cell bench design", GLM 5.3 Flash)

Read from `threads.db` (zstd blob) and `~/.agent-mail`:

| # | entry | note |
|---|---|---|
| 445 | Agent ToolUse `agent-mail send zed-5fb8f062@m3 -- "cell ABBA re-run plan…"` | a note-to-self mid-turn |
| 446 | Agent ToolUse `agent-mail send --from zed-5fb8f062@m3 --to zed-5fb8f062@m3 -- "s343 cell: …"` | sent 14:19:27.763Z, id `01a25b2c` (no `--at`, plain queued mode) |
| 447 | User `<agent_message …>` (the mail from 446) | a NEW turn started by the drain; the turn before it ended right after 446's tool result |
| 448 | Agent ToolUse `git diff --stat; git log -1` | ONE tool, then the turn ended with no text at all |
| — | `~/.agent-mail/auto_prompt/5fb8f062…` mtime 14:19:31Z | `chain_auto_prompt` ran for that stop (`mark_auto_prompt_owned`) and then did NOTHING visible; the mark also told the orchestrator watchdog to leave the thread alone for 6 h (`AUTO_PROMPT_OWNS_FOR`) |
| 449 | User `summary` (the owner, 2026-12-10 00:49:26Z) | **10.5 h dead** |
| 450–484+ | Agent keeps working IN PLACE | still no `## Summary` and no fork, even though the window is far over the threshold |

Token usage (`request_token_usage`): the mail turn `037589da` ran at **536,128 cache-read input tokens**; the owner's `summary` turn at **561,856**. The overflow threshold is **320,000** (`effective=…, threshold=320000` in `Zed.log`). So the thread was ~1.7× over the line when it stopped, and is still growing in the same thread now.

Timing: the stop happened at 21:19 local on 12-09. The running `Zed Dev.app` binary was built 23:41 and started 00:03, so **this stop is on the pre-`e59624d4cd` binary**. The sticky flag explains why the mail turn stopped after one tool. It does NOT explain why auto_prompt, which DID run on that stop, neither asked for the Summary nor forked, and nothing in any build makes an over-threshold native thread recover from a bare stop. That is the bug that is still left. Zed.log rotates at ~1 MB (~13 min of history here), so the 14:19Z auto_prompt decision line is gone; `ZED_AUTO_PROMPT_LOG` was off (`/tmp/zed_auto_prompt` empty).

## amo evidence — thread 5d58a8d6 (session `cbaa2980-4b13-4b4d-a2bd-178ff2afa727`, "riir-infer 1300 Q6 probe re-run receipt", GLM), captured 2026-12-10 10:47 local

Saved before the app swap at `amo:~/i118-evidence-5d58a8d6-20261210-1047/` (thread.json = decompressed threads.db blob, Zed.log + Zed.log.old). The running binary was built 2026-12-09 22:43 local, BEFORE e59624d4cd (i117) and 8453e52cc8 (i118), so this is old-binary behaviour plus one new finding.

| entries | what happened |
|---|---|
| 39, 47, 49 | real `## Summary` closings on 12-09 (~13:4x local) |
| 50 → 53 | wake mail (`01a25971`, due 06:45Z) → tool-only turn → `Resume` → tool-only, ended bare. The auto_prompt ownership mark was written 13:54 local (the last mark ever for this session), then **19 h of silence**. This matches gap 2: the stale reader saw entry 49's Summary as this stop's message. |
| 54 → 93 | mail at ~02:06Z 12-10 started a ~38-tool turn with no text at all, ending on four `send_message` calls (incl. the wake re-arm). Bare stop. |
| 94 … 105 | six mails, each starting a turn of exactly ONE tool call then stop. This is the i117 sticky boundary flag on the old binary. ~376–387K cache-read tokens per request, over the 320K gate, and no Summary or fork ever. |

The ownership mark (`~/.agent-mail/auto_prompt/cbaa2980…`) was last written 12-09 13:54 and never on any of the 12-10 stops, while other sessions were marked the same day. `chain_auto_prompt` writes the mark right after its "no thread view" and "auto-prompt disabled" checks. So every 12-10 stop of this thread was dropped before auto_prompt saw it. Zed restarted at 23:58 and the thread had no open view. Its turns were mail-resumed by the bridge, which pins view-less threads (`agent_mail_bridge.rs` `pinned_threads`: "resumed threads have no panel view to own them … nothing else observes a view-less `AcpThread`"). Its stops therefore never reached `ConversationView::chain_auto_prompt`, the only auto_prompt stop hook. The sidebar evicted its later-opened view at 10:42 and 10:44 (retained_threads cap 8).

### Gap 7 (NEW, not fixed by 8453e52cc8): view-less mail-driven threads never reach auto_prompt

A native thread resumed or spawned by mail with no panel view, after a restart or once evicted from the 8-view retention cap, runs turns that no auto_prompt stop hook observes. It gets no Summary demand, no overflow fork, and no continuation. Fleet threads are mostly mail-driven, so this hits the common case. **Wanted:** the stop of every pinned mail thread (`pinned_threads` / `waiting_pins`) reaches the same `run_auto_prompt` decision as a viewed thread. Options: the panel keeps (or recreates) a background `ConversationView` for a pinned session while its turn runs, or a view-less stop hook in agent_ui subscribes to pinned `AcpThread` `Stopped` events and drives the decision without a view (dispatch needs a view for same-thread sends, so the first option is likely simpler).

## Gaps found by reading the code (each one can produce "stops once, human must type")

1. **Context overflow is only checked when a fork is dispatched, never at a stop.** `dispatch_action` compares `effective` against `threshold` to choose a new thread, but it is only reached through a `DispatchNow`. The overflow Phase 1 (`CONTEXT_OVERFLOW_SUMMARY_PROMPT`, `overflow.rs`) runs only on paths that already decided to continue. A bare `EndTurn` stop at 536K that `decide` turns into `NoAction` (any `no_action` reason) leaves an overflowed thread idle with no Summary. **Rule wanted:** a native thread whose last request is over `threshold` must never settle on `NoAction` without first sending the Phase 1 summary request (or a `<stop>`-terminal Summary must already exist in the CURRENT turn).

2. **`last_assistant_message_text` returns STALE text after a bare stop.** `acp_thread/src/fork.rs:16` returns the newest `AssistantMessage` entry. In a tool-only turn that entry belongs to an EARLIER turn, possibly hours old. Everything that reads it judges old text as the current stop: `wake_parks_turn` (i115 gate), the `<stop>` keyword (`KeywordStop::Final` leads to `NoAction`), `looks_like_voluntary_summary` (`skip_phase_1`, which hands off an OLD summary as the fork's context), and overflow Phase 2 (the "summary" handed to the fork). This is a likely silent path to `NoAction` for 14:19Z: an old Summary or `<stop>` in a previous turn ends the chain. **Wanted:** a turn-scoped reader (text from assistant entries after the turn's last user/mail entry). `None` means bare stop, which is its own typed verdict (the open i117 task "section set absent").

3. **The mail-turn race leaves no recorded handoff.** Stop #1 (the boundary cut after 446) starts a decision. The drain then starts the mail turn (447), and `abandon_stale_decision` drops that decision ("agent resumed"). Stop #2 (after 448, about 4 s later) is decided again, and its `record_turn` counts a hop under `MIN_TURN_RUNTIME_SECS = 10` (`near_instant_turns`, limit 3). Repeated mail-turn stops can trip `near_instant_turn_crash_loop` and end the chain. A mail-started turn is not a crash-looping chained hop and must not count toward that limit. **Wanted:** mail-started turns are excluded from (or reset) `near_instant_turns`, and the chain decision runs on the mail turn's stop.

4. **A typed human message cancels the chain and keeps the overflowed thread running in place.** `thread_view.rs:2414` ("user message takes priority") resets the auto_prompt task and iteration. The owner's `summary` then runs at 561K in the SAME thread (450+), so nothing forks until a later stop. **Wanted:** when a human message lands on a native thread already over `threshold`, the chain re-arms the overflow Phase 1/2 at the next stop (`summary_state` kept, not reset), so typing once leads to Summary and then a fork.

5. **`mark_auto_prompt_owned` runs before any skip or `NoAction`** (`conversation_view/fork.rs`, before `has_in_progress_tool_calls`, the background-wait path and `decide`). A stop that auto_prompt then drops still turns off the orchestrator watchdog for 6 h. That is the "10.5 h dead, nobody nudged" part. **Wanted:** stamp ownership only after a dispatch, or clear the stamp on `NoAction` and on every skip path, so the watchdog's false-stop lane can pick the thread up.

6. **Stream-cap starvation looks like a stop (adjacent, seen live today).** `Zed.log` 07:47:41 to 08:01:40+: thread `a7855352…` (native, `actual=356729 > 320000`) got `DispatchNow` for a new-thread fork, then `deferral 1/240 … 168/240` because 5–6 threads were generating with cap 2. For up to 20 min the overflowed thread shows idle with nothing visible, and an owner who types in that window cancels the queued fork (gap 4). **Wanted:** the thread shows "fork queued (stream cap n/2, k/240)" instead of looking idle, and a human message on a thread with a queued fork does not throw the fork away.

## Repro shape (for the test)

Native fake-model thread with `actual_input_tokens` > threshold. Mid-turn: post a queued mail to the thread's own inbox (busy, so `set_end_turn_at_next_boundary`). Tool result → boundary stop → drain starts the mail turn → the model answers with ONE tool call and `EndTurn` with no text. An EARLIER turn's assistant text holds `## Summary … <stop>`. Assert: the stop results in the Phase 1 summary request (not `NoAction`), the stale earlier text is NOT read as this turn's message, and after the Summary reply a fork is dispatched. Variants: (a) no stale text; (b) a human message instead of a stop at the bare point; (c) 3 mail turns in a row stay under the 10 s hop floor, and the chain must not halt.

## Fix notes (8453e52cc8)

- Gap 2: `AcpThread::last_assistant_message_text` and `AutoPromptContext`'s trailing-message readers stop at the latest user message, so a tool-only turn reads `None`. Every caller (wake gate, `<stop>` keyword, summary fast path, overflow Phase 2) now judges only the current turn.
- Gap 1: `overflow_owes_summary` (over `max_context_tokens` and no Summary in this turn) overrides the near-instant and max-iterations halts in `decide_precheck`, so the stop reaches the Phase 1/2 machine. It also stops the wake gate from parking such a stop.
- Gap 3: `AcpThread::latest_submission_was_mail` (set by `MailboxDelivery::start`) counts a mail-started turn as progress, so it never feeds `near_instant_turns` or `idle_turns`.
- Gap 4: covered by gaps 1+2. The typed message resets the chain, and its stop re-runs the over-gate check (Phase 1, or Phase 2 if the turn wrote a Summary).
- Gap 5: a `NoAction` decision calls `agent_mail::watch::release_auto_prompt_owned`, so the watchdog can nudge the thread again.
- Gap 3's "stop-#1 abandoned decision" is now harmless: the mail turn's own stop gets the full decision.
- Test: `bare_mail_turn_over_the_gate_owes_the_overflow_summary` (fails on the old reader).

## Tasks

- [x] (8453e52cc8) Turn-scoped last-assistant reader; a bare stop is a typed verdict (shared with i117's "section set absent"); move every caller (`wake_parks_turn`, keyword stop, `looks_like_voluntary_summary`, overflow Phase 2) onto it.
- [x] (8453e52cc8) Over-threshold invariant at stop time for native threads: `NoAction` is not allowed without a Phase 1 request (or a Summary from the current turn), checked before every `no_action` return in `decide`.
- [x] (8453e52cc8) Mail-started turns do not count toward `near_instant_turns`, and their stop always gets a decision (no loss from the stop-#1 abandon followed by the mail turn).
- [x] (8453e52cc8) Human message on an over-threshold native thread keeps or re-arms the overflow state, so typing once leads to Summary and then a fork.
- [x] (8453e52cc8) `mark_auto_prompt_owned` only on dispatch (or cleared on `NoAction`/skip), so the watchdog can rescue a dropped stop.
- [x] (2420a8b1ef) Gap 7: view-less mail-driven (pinned) threads' stops reach `run_auto_prompt`. `AgentPanel` observes `MailInboxes` and hosts a background `ConversationView` (`external_thread_background`) for every mid-turn session of its native agent that no view owns. Loading a live session attaches to the running `AcpThread`, so the turn's `Stopped` reaches `chain_auto_prompt`. Views in an explicit long auto_prompt wait (Scheduled / WaitingForBackground / ForkQueued) are no longer evictable. Tests: `test_unhosted_mail_sessions_selects_generating_view_less_sessions`, `test_fork_queued_thread_not_cleaned_up` (mutation-verified). Residual risk: a mail turn shorter than one poller publish tick can stop before its view attaches; the next mail turn is hosted.
- [x] (568cd8ac8f) Stream-cap queued fork: the source thread shows `ForkQueued` ("Fork queued (n/cap streams)…", tooltip with retry k/240; click drops the fork via `record_user_stop`). A typed message never dropped the fork: only an explicit Stop (`cancel_generation` → `record_user_stop`) does, so that half needed no change.
- [x] (8453e52cc8) Tests: the repro shape plus variants (a)–(c); the i117 boundary tests stay green.
- [x] (568cd8ac8f) Ops: `zlog` rotates at 32 MB instead of 1 MB (~14 h with `.old` at fleet log rates). Original text: rotate `Zed.log` larger (or turn `ZED_AUTO_PROMPT_LOG` on by default for native decisions) so the next instance keeps its `decision result` line; this one was lost after ~13 min.

**Routed:** amo zed lane (owner: "I will let amo pick it up"). Unclaimed: claim with a `**Claimed:**` line before implementing.
