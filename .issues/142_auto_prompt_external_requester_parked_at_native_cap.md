# 142 — Native continuation cap parks Codex before auto_prompt can decide
**Status:** IN PROGRESS · 2026-12-17 · Zed agent UI · follows 124, 127 and 138
**Claimed:** codex-142, 1797481144, expires 2026-12-19T04:19:04Z

## Observed on m3

A Codex conversation ended with a Summary listing M2–M4 and no stop marker.
The user had to resume the conversation manually. The model ended its turn
voluntarily. Zed then bypassed the automatic decision about the next turn.

Local evidence from Zed.log and continuation_census.log, normalized to UTC on
2026-12-17, session prefix 01a2822d (matched by title in the census).

| UTC | Observation |
|---|---|
| 04:07:19 | Sweep switched off a different thread at 4 active. The breakdown includes this Codex session as generating. |
| 04:07:44 | This thread logged EndTurn with auto-prompt disabled. Cause of the toggle unknown. |
| 04:08:29 | Automatic stop parked with 3 other active, 6 dormant, cap 3. |
| 04:12:16 | Same stop verdict after the substantive review. No automatic decision ran. |

The first two responses also contained explicit stop markers. Use the last
event to reproduce. Parking records END_FLEET_CAP through note_cap_parked_stop.
This is a boss signal, with no guarantee of a same-thread retry. The blocked
overflow successor recovery path requires an empty thread and a banner.

## Separate deployed behavior from current source

The census snapshot lists this Codex session under armed without a class field.
The installed Zed Dev executable has a Dec 15 00:45 local mtime, earlier than
b6f519a39e (Dec 15 22:37 local). This suggests an older publisher. The running
revision is unconfirmed. Recheck on a verified current build.

At 6c583cf7fa, agent_mail/src/census.rs partitions other threads by PriceClass.
In crates/agent_ui/src/auto_prompt/continuation_cap.rs, gate_view omits the
requesting view. park_stop_over_cap then tests the other threads' count without
checking the requester's class. At 3 active native top-level threads an external
requester can still be parked even when census accounting is correct.
auto_prompt/mod.rs returns None before deciding. fork_admission has the same
count-only predicate. This is a source finding pending runtime reproduction.

## Reproduction and acceptance

- [ ] Record the running build revision. Enable auto-prompt on a Codex ACP thread. Set cap 3 and keep three native top-level threads generating. End the Codex turn normally below the overflow threshold, with open work, no wake and no stop marker.
- [ ] Assert Codex reaches normal decision handling without END_FLEET_CAP. The decision may still choose to stop. Verify the census excludes Codex and the sweep leaves it enabled.
- [ ] Use the existing PriceClass policy for applicant eligibility independently of the count of other threads. Exercise external ACP and subagent stops and automatic forks at capacity. Check wake admission and blocked successor recovery for the same distinction.
- [ ] Keep a fourth native automatic continuation blocked at 3/3 and admit it at 2/3. Preserve manual bypass, disabled threads, explicit stops, wake suppression, and independent stream limits.
- [ ] Log applicant class and gate outcome together so a future incident distinguishes legacy accounting from admission denial.
