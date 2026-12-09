# i117 — agent threads stop WITHOUT the mandatory ## Summary: bare turn-ends bypass every judgment; auto_prompt loses the continuation

**Status:** ROOT CAUSE FIXED 2026-12-09 (sticky `end_turn_at_next_boundary`, see Root cause below); Summary-guard hardening tasks still open. Originally owner-reported twice in one hour ("you just have it rn the thread stop and not provide summary as always", "you stop again... this is serious"), LIVE-REPRODUCED 3x in the reporting session itself.

## What happens

A Zed-native agent thread ends its turn BARE: the last thread event is a tool result, with no closing assistant message at all — so no `## Summary` block exists anywhere in the final exchange. Observed 3 times in one session (zed-cfb1e7b7@amo, 2026-12-09): each stop came immediately after a tool call returned (a rig-run queue confirmation, then two research greps) — the turn ended on the tool result instead of a closing message. The owner had to manually re-prompt after every one.

Consequences:
- The fleet's Summary law (AGENTS.md: every response ends with the five-part `## Summary`) is the continuation contract — `auto_prompt`'s overflow handler keys on this exact format, and the boss's re-fire / false-stop-learning lanes read section (3) What remains. A bare stop carries none of it: the successor (or the human) has nothing to resume from.
- Every judgment the fork ships for turn-ends is bypassed: `remaining_work` judges a `<stop>` against Summary section (3) (26ab01335a) — but a stop with NO summary is not a judged case at all; it is vacuous and stands. `overflow.rs` prompts for the five-part Summary only on CONTEXT OVERFLOW (85bacb184a) — a plain bare stop never reaches that prompt.

## Root cause (found 2026-12-09)

`Thread::end_turn_at_next_boundary` was never cleared. Before 7305d2169d (12-07, issue 105) only the UI steering queue set it, and the UI re-synced it to false whenever its queue changed. 7305d2169d made every waking mail to a busy native thread set it to `true` (agent_mail_bridge `post_agent_mail` + thread_mailbox `post_thread_message`), and nothing reset it. So after the first mail landed mid-turn, EVERY later turn of that thread ended right after its first tool result: no closing assistant message, no `## Summary`, and auto_prompt had nothing to continue from. That is the "need to send a message every turn after the first stop" symptom. Native threads only (GLM); Claude Code is an ACP thread and never reads the flag. The old test `test_queued_message_ends_turn_at_boundary` even asserted the flag stayed set.

Fix: the flag is consumed (`mem::take`) when the boundary honors it, and cleared when any non-cancelled turn finishes (mail that arrives after the last boundary belongs to that turn, not the next). Tests: the updated boundary test checks the follow-up turn runs past its tool boundary, plus `test_boundary_flag_set_after_last_boundary_does_not_leak_into_next_turn`. Both fail without the fix. Fix commit: see git log `fix(agent): consume the end-turn-at-boundary flag (i117)`.

## Root shape (defense in depth, still valid)

The Summary discipline is INSTRUCTION-ONLY enforcement (the AGENTS.md text the model is fed). This session proves instruction-only fails in practice: a model that ends its turn while a tool result is the freshest event simply stops; nothing on the zed side checks the final message for the contract before accepting the stop.

Prior lineage (all upstream of this gap): 85bacb184a (the overflow summary prompt), 26ab01335a (stop judgment reads section 3), 88df12524f (i113 freshness stamp), ee1cf3e47c (i115 wake gate parks on open work in the Summary).

## Fix shape

At thread stop (turn end) in the auto_prompt stop path: if the final assistant message lacks a `## Summary` heading, issue ONE re-prompt demanding the five-part `## Summary` (mirroring overflow.rs's wording), then judge again. If the re-prompt also comes back bare, accept the stop but write a LOUD "stopped without summary" marker on the thread (the successor/handoff machinery can then at least see the hole instead of reading a clean-looking stop). Extend 26ab01335a's stop judgment: "section set absent" is its own verdict class, never vacuous.

## Tasks

- [x] Root cause: sticky `end_turn_at_next_boundary` (crates/agent/src/thread.rs) is consumed on honor and cleared at turn end.

- [ ] Stop-time Summary check + one re-prompt before a stop is accepted (crates/auto_prompt — the stop path beside remaining_work's `<stop>` judgment).
- [ ] "Section set absent" as a typed verdict in the stop judgment (26ab01335a extension) — never vacuous.
- [ ] Loud stopped-without-summary marker when the re-prompt also fails.
- [ ] Tests: bare stop (tool-result tail) re-prompts; bare stop after re-prompt records the marker; a real five-part Summary stop is untouched (byte-identical path).

**Routed:** crates/auto_prompt (the stop path) — a zed-workspace lane; the boss's unclaimed re-fire is the backstop. Evidence session: zed-cfb1e7b7@amo (the reporting thread; its own stops are the reproduction).
