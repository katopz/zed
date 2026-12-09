# zed!116 — a Claude Code thread with background work still running shows Completed: no spinner in the sidebar/thread row

**Status:** OPEN — filed 2026-12-09 by katgpt-rs-90@m3 (Claude Code lane) on the owner's report ("when running, a Claude thread should show spinning in the thread").

**Claimed:** zed-17@amo, 1796809300, expires 2026-12-10T12:00Z

## The defect (measured on this lane, 2026-12-09)

This session ended its turn after launching three background subagents (`Agent` with
`run_in_background`) that ran for many minutes. The turn was over, so the ACP thread was
`ThreadStatus::Idle`, and the sidebar row showed **Completed**: no spinner while real work
was in flight. The owner reads that as "the lane stopped". The background agents' completion
notifications re-invoke the thread later. Until then nothing in the UI shows the thread is busy.

## Where

- `crates/sidebar/src/sidebar.rs:8987` `live_thread_status`: only `ThreadStatus::Generating`
  maps to `AgentThreadStatus::Running`; `Idle` falls through to Waiting / Error / Completed.
- `snapshot_thread_status` (just below it): the same mapping for view-less sessions
  (`MailSessionSnapshot.generating`).
- `crates/ui/src/components/ai/thread_item.rs:430`: the spinner icon renders only for
  `AgentThreadStatus::Running`.
- The conversation view (`crates/agent_ui/src/conversation_view.rs:2146/2313/2941`): its
  generating indicator keys on the same `Generating` status.

## The work

- [ ] **Signal:** find what the Claude Code ACP adapter exposes for pending background work
      (background `Agent` tasks, `Bash run_in_background`, Monitor). Candidates: a session
      update / `_meta` field carrying the background-task count, or the tool-call stream (a
      `run_in_background` tool call whose completion notification has not yet arrived). Prefer
      an explicit adapter signal over transcript heuristics. If none exists, add it adapter-side
      and file it there.
- [ ] **State:** `AcpThread` tracks `background_tasks_pending` (set from the signal, cleared on
      each task's completion notification or on session end/cancel; never sticky across a restart).
- [ ] **Mapping:** `Idle && background_tasks_pending > 0` → a running posture. Either reuse
      `Running` or add `RunningBackground` with the same spinner and a tooltip such as
      "3 background tasks". Rank it with Running in `continuation_chains::rollup_rank` /
      `member_tier`, and put it ABOVE `Waiting` (a wake-armed thread with live background work
      is busy, not parked).
- [ ] **Snapshot twin:** `MailSessionSnapshot` carries the same count, so view-less sessions
      agree with live ones.
- [ ] **Conversation view:** a small "N background tasks running" spinner line under the last
      message while Idle with pending tasks.
- [ ] **Tests:** sidebar status for Idle+pending → spinner; pending cleared → Completed;
      wake-armed+pending → running posture; a cancelled session clears the count.
