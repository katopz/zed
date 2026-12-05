# 101 — a resumed (context-overflow successor) Claude Code thread is RUNNING but the sidebar shows no spinner and does not sort it to the top

**Status:** NEEDS-EVIDENCE 2026-12-05 — m3 log + DB contradict the filed hypothesis (see Triage); awaiting the owner's screenshot before any code change.
**Claimed:** zed-88@amo 2026-12-06T13:30Z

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

## Triage (zed-88@amo, 2026-12-05, m3 `Zed.log` + `0-dev/db.sqlite`)

- Row `57d84b1e` = thread `8aec0e27…57d84b1e` = session `5b95ad44` (chain root `055da88a`; both
  `f69ba7b3` and `5b95ad44` continue it).
- 20:06:35 +07 Zed Dev restarted on m3 (DMG install) — the claude-acp process died with it, killing
  the in-flight turn and its background `seal-land.sh` shells.
- 20:11:21 `session/load` replayed 367 messages. **No turn ran** from then until 20:13:19, when the
  owner's prompt started one (the Claude watchdog starts on a Zed-sent turn); this issue was filed
  inside that turn (20:13:58).
- So during 20:11–20:13 the sidebar was right: idle, ended-in-error (✕ = the killed turn), last
  activity ~57m earlier. Nothing in Zed or claude-acp was executing.
- Likely real defect: the replayed transcript ends mid-turn, so its tool-call cards stay
  `in_progress` (spinners) after the load although no turn is running; that reads as "running".
  Marking them cancelled at replay end is NOT safe in general: a view reloaded while its agent
  process is still working (retained/evicted view) must keep them live.

Next: owner confirms what was spinning (sidebar row vs tool cards in the thread). If tool cards →
cancel replayed in-progress tool calls at load end only when the agent process is fresh (no live
session state). If the sidebar row itself showed a spinner-less RUNNING thread after 20:13:19 →
reopen with that timestamp.
