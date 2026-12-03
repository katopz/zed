# Issue 092 — live thread rows mis-render status icons: Running spinner missing while Claude generates; Error icon permanent after recovery

**Status:** OPEN — filed 2026-12-03 by the owner's m3 lane; unclaimed. Owner report: "when claude running, the spinning wheel not show, and also the error icon is permanent."

## Symptoms

1. **No spinner while running.** While the agent is generating in a thread, the live row does not render the Running spinner. Expected: `crates/ui/src/components/ai/thread_item.rs` ~L410 — `AgentThreadStatus::Running` renders `IconName::LoadCircle` with `with_rotate_animation(2)`.
2. **Error icon sticks forever.** After a thread errors once, the row keeps the red `IconName::Close` (Error color) even after the thread runs and finishes again — the error reads as current when it is historical.

## Status pipeline (where the bug lives)

- Mapping: `crates/sidebar/src/sidebar.rs` ~L8807 (`all_thread_infos_for_workspace`): `Generating → Running`; `Idle && thread.had_error() → Error`; `Idle && is_waiting_for_mail() → Waiting`; else `Completed`.
- The anti-stale machinery already exists and is documented as insufficient: `Sidebar.live_thread_statuses` (L863-871 — "so without this a row keeps its last-rendered icon (e.g. Error) until some unrelated panel event happens to fire") and `observe_live_thread_statuses` (L2257+) observe every live thread so transitions schedule rebuilds.
- Rebuild coalescing: `schedule_update_entries` (L2207-2211) early-returns when an update task is already in flight (`!select_first_after_update`), a candidate for swallowed transitions.

## Suspected root causes (investigate, don't assume)

1. **`had_error()` is sticky.** If the flag never clears on a later successful turn, `Idle && had_error` renders Error permanently — matches symptom 2 exactly. Fix at the source (clear on next turn start/completion) or map `Idle && had_error` to a softer "had error" state, not the loud red icon.
2. **Observing a stale handle.** `observe_live_thread_statuses` re-subscribes per rebuild; if it binds to a dropped/replaced session (thread re-opened after GC — see 090) transitions on the live object never notify → no spinner, no rebuild.
3. **Coalescing race.** A Running transition scheduled while an update task is in flight is dropped; the row then shows the pre-turn status until an unrelated event. The `live_thread_statuses` Running→Completed transition detector (L1960-1997) partially papers over this for completions only.
4. **Mail-driven/background threads have no panel view** — if the observe path only covers view-attached threads, background Claude lanes (the common fleet case) never repaint.

## Work

- [ ] Root-cause the missing spinner: one turn with the panel open, log the status transitions observed vs rendered; fix whichever hop (observation, coalescing, derivation) drops Running.
- [ ] Root-cause the permanent Error: confirm `had_error()` stickiness vs a stale-observation cause; make Error transient — it must clear when the thread starts or completes a subsequent turn successfully.
- [ ] Cover unviewed threads: background/mail-driven threads (no panel view) must transition icons the same as view-attached ones.
- [ ] Tests: Running→(spinner on) on turn start and off on completion without any other panel event; error → next successful turn clears the icon; both with the thread's view closed.

Related: 089 (Waiting-state derivation on the same rows), 090 (threads whose views were GC'd — the stale-handle suspect).
