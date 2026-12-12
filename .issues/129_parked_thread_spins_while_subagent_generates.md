# Issue 129: a wake-parked thread's row spins "Running" while only its subagent generates — the waiting state is suppressed and nothing names the work

**Status:** OPEN — filed 2026-12-12 (zed-1ca15c09@m3, owner report: "why does 39018072-… appear spinning when it's not running rn?"). Kin of i120/i121 (status-truthfulness family).

## The instance (2026-12-12 16:02–16:31Z, m3)

- Sidebar row "m3 leftover sweep wake rearm" shows the rotating LoadCircle — the
  Running spinner. The id in the report, `39018072-15eb-4f4d-a63e-29423cae286f`,
  is the row's THREAD id (UUIDv7; the id badge prints its last 8 chars
  `3cae286f`, `sidebar.rs short_thread_id`), NOT the session id: the live
  session is `21d6f84a-efb7-43ce-95f9-1c64ae8141f1` (inbox/mail label
  `zed-21d6f84a@m3`, derived from the session).
- That thread is parked: its last turn started 16:18:04Z (Zed.log prompt) and
  ended before the 16:23:55Z fleet census sweep; the census
  (`~/.agent-mail/continuation_census.log`, 16:14:52Z and 16:24:56Z sweeps)
  reads `21d6f84a[wake]` — idle with an armed scheduled wake, classified
  DORMANT by the continuation-cap law (dormant waiters are never priced).
- The only thing actually running is its SUBAGENT
  `c6198c27-2efe-4b64-980d-5a952d1425ec` ("Plan 391 T7 case re-run",
  mail-driven): prompt at 16:11:07Z (Zed.log), still `ThreadStatus::Generating`
  19+ minutes later (16:31Z liveness read).
- Result: a census-dormant, wake-parked thread paints an active-work spinner —
  the user and the census draw opposite conclusions from the same app.

## Mechanism (code path)

1. `crates/sidebar/src/sidebar.rs::live_thread_status` —
   `Idle if background_work_count > 0 => Running` is ranked ABOVE
   `Idle if wake_armed => Waiting`. Work deliberately outranks the wake ("the
   turn ended but work it started runs on"), so a parked thread with any
   background work shows Running and can never show Waiting.
2. `crates/acp_thread/src/fork.rs::background_work_count` counts (a) completed
   tool calls whose display terminal has not exited and (b) registered
   subagents whose thread is still `Generating`. The subagent alone suffices.
3. `crates/ui/src/components/ai/thread_item.rs` renders `Running` as the
   animated `LoadCircle`; the `Waiting` countdown icon and its "Waiting for
   mail (reply or scheduled wake)" detail line are unreachable while any
   subagent generates.

Chain rollup is ruled out for this instance: hidden chain members default to
`Completed` (`AgentThreadStatus::#[default] Completed`), so folded ancestors
cannot lift the head — the spinner is the head's own status.

## What's wrong

1. **The spinner lies by omission.** The parent is parked (Waiting's own doc:
   "not running, but not finished either — the countdown icon keeps signaling
   that it is parked"), but the row shows a work spinner with no tooltip naming
   WHAT runs (which subagent or terminal, since when). Nothing on the row
   distinguishes "my turn is streaming" from "a child I spawned hours ago is
   still going".
2. **A wedged subagent pins the spinner forever.** `background_work_count`
   clears only when the subagent's status changes; a hung stream (no end, no
   error — the known wedged-stream class i003's watchdog exists for) keeps the
   parent spinning indefinitely. This instance is undecidable from the UI:
   19+ min on one subagent turn is either a long job or a wedge, and the row
   looks identical either way.
3. **The culprit is unreachable.** The subagent logged
   `WARN [agent_ui::agent_panel::fork] mail-driven session c6198c27… has no
   thread metadata — its stop cannot reach auto_prompt` every few seconds —
   no thread metadata means no sidebar row of its own, so the user cannot find
   or stop the work that keeps the parent spinning.
4. Minor: the id confusion is its own trap — the badge prints thread-id chars
   while every wire surface (inbox name, `list_threads`) speaks session ids;
   grepping the badge id finds nothing.

## Fix direction

- [ ] Compose, don't mask: a wake-parked thread with background work shows the
  waiting icon + wake detail plus a running-reason suffix (e.g. "Waiting for
  mail (wake 16:08Z) · subagent 'Plan 391 T7 case re-run' generating 19m"). A
  tooltip on the Running spinner naming the work is the minimal cut.
- [ ] Age background work: feed subagent turns through the wedged-stream
  watchdog; a subagent with no stream activity for N minutes stops counting
  toward `background_work_count` (or surfaces as Error) so a hung child cannot
  pin its parent's row forever.
- [ ] Make the culprit reachable: name the subagent on the parked row and let
  the label open its thread; give mail-driven subagents thread metadata so
  their stop reaches auto_prompt (kills the WARN spam too — rate-limit it to
  once per session meanwhile).
- [ ] (nit) Badge/session-id consistency: either print the session tail in the
  badge or document the thread-id-vs-session-id distinction in its tooltip.

## Reproducer (as observed)

1. Park a thread on an armed `deliver_at` wake (its own turn ends; the census
   reads `[wake]`, dormant).
2. Have it spawn a subagent whose turn keeps generating (or wedges).
3. The parked thread's row shows the bare Running spinner indefinitely; no UI
   surface names the subagent; the Waiting detail is suppressed.

Expected post-fix: the parked row shows the waiting state (wake detail intact),
the running work is named on the row, and a wedged child ages out — never a
bare, unattributed, potentially permanent spinner on a dormant thread.
