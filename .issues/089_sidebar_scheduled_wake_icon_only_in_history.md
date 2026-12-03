# Issue 089 — scheduled-wake indicator (CountdownTimer) shows only in Thread History, never in the live thread list

**Status:** OPEN — filed 2026-12-03 by the owner's m3 lane (screenshot: thread "Sprint 277 relay overflow claim sta…" renders the schedule icon + `1h · 982d44c8 · zed-952d27d9@m3` meta row, but only after clicking Thread History). Unclaimed.

## Symptom

A thread parked on an armed wake (`deliver_at` mail, AGENTS.md "timed wake" law) shows its schedule icon only in the Thread History view. In the live thread list the same row reads as finished — no `AgentThreadStatus::Waiting` glyph, no due-time hint — so an armed chain is indistinguishable from a dead one unless the owner toggles history. The owner cannot see at a glance that "Sprint 277 …" is parked on a 1h wake.

## Where the rendering lives

- `crates/ui/src/components/ai/thread_item.rs` ~L580: the meta row renders `IconName::CountdownTimer` (XSmall, Accent) when `status == AgentThreadStatus::Waiting` — "the waiting indicator … parked waiting for a mail reply or a scheduled wake". This is the schedule icon in the screenshot.
- `crates/sidebar/src/sidebar.rs` ~L8807 (`all_thread_infos_for_workspace`): live status derivation maps `ThreadStatus::Idle if thread.is_waiting_for_mail()` → `Waiting`; plain `Idle` → `Completed`.
- `crates/agent/src/agent_mail_bridge.rs` (issue 080 arm leg): the waiting flag + keep-alive pin arm only for "scheduled rows still in `later/` … due beyond the next tick", discovered by polling `mailroom.scheduled()` per inbox.

## Suspected root causes (investigate, don't assume)

1. **The arm leg under-arms.** The live row's Waiting status depends entirely on the bridge having armed `is_waiting_for_mail()` for that session. A wake armed through a lane the arm leg misses (native `deliver_at` send path, CLI-lane schedule onto an inbox whose session is not live in this window, or the `due beyond the next tick` filter) leaves the flag unset → row renders Completed with no clock.
2. **Two sources of truth.** The history/archive path surfaces the parked state (screenshot proves it) while the live path derives from the armed flag — they disagree whenever arming fails or lapses (pin dropped, session restarted, `spawned_names` re-bound). Whichever way history derives it, the live derivation should consume the same signal.
3. **No rebuild on arm/disarm.** `mailroom.scheduled()` / `later/` state changes produce no sidebar notification; a row only re-derives on the next unrelated panel event.

## Work

- [ ] Find why the live derivation misses Waiting for a thread the history view shows as parked: compare the status source of the history row vs `all_thread_infos_for_workspace` for the same session, with one armed wake.
- [ ] Make the live thread row show the schedule indicator whenever a wake is armed for that thread's inbox — same source of truth as the bridge's arm leg (the `later/`/`mailroom.scheduled()` state, not a separately-maintained flag), including the due time (the `1h` in the screenshot) where cheap.
- [ ] Rebuild trigger: arming or cancelling a wake for a visible thread schedules a sidebar rebuild (no unrelated event needed).
- [ ] Test: a thread with an armed wake renders Waiting + clock in the live list without toggling history; after the wake fires/cancels, the indicator clears.

Related: 090 (the delivery half — the same fleet lane, whether the wake actually fires), 092 (live-row status icon derivation bugs).
