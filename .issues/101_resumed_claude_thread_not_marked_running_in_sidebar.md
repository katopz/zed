# 101 — a resumed (context-overflow successor) Claude Code thread is RUNNING but the sidebar shows no spinner and does not sort it to the top

**Status:** OPEN 2026-12-05 — filed by katgpt-rs-6a@m3 on the owner's report (screenshot below). Unclaimed.

## Report (owner, 2026-12-05 ~20:2x +07, m3)

The thread "Seal-sprints fishing issues 330-339" (row meta: `57m · › 2 earlier · 57d84b1e`) was
actively running tool calls (Claude Code agent, katgpt-rs-6a@m3), yet its sidebar row showed:

- an **✕ icon** (the stopped/errored glyph), not the running spinner;
- its position **not sorted to the top** of the thread list, as a running/most-recent thread is.

## Context that likely matters

- The thread is a **context-overflow successor** chain: "› 2 earlier" = two prior sessions
  (katgpt-rs-d5 → katgpt-rs-4f → katgpt-rs-6a). The current session started via the
  `SessionStart:resume` hook path, mid-turn — the previous process exited while a background
  tool call (`seal-land.sh land`) was in flight ("2 background shell command tasks didn't finish
  before the previous session ended").
- Hypothesis: the row's status/recency is keyed to the session that ENDED (its terminal state
  ✕ and its last-activity timestamp), and the resumed session's events are not folded back into
  the row's live state — so a running successor renders as the dead predecessor.

## Expected

A thread whose current (latest) session is streaming shows the running spinner and sorts by its
latest activity, regardless of how many earlier sessions the chain carries or how the previous
one ended.

## Scope

- [ ] Reproduce: a Claude Code thread whose process exits mid-turn, then resumes (same thread,
      new session) and runs tool calls — check the row's icon + sort position.
- [ ] Locate the status/recency source for sidebar rows (`crates/agent_ui/src/agent_panel.rs` /
      `threads_archive_view.rs` area) and make it follow the LATEST session of the chain.
- [ ] Test pinning: resumed-and-running ⇒ spinner + top sort; resumed-then-idle ⇒ idle glyph.

## Done when

The boxes are ticked with the landing hash; this file is removed (note in the closing commit).
