# 106 — agent panel: the auto-prompt toggle is not persisted per thread — reopening a thread from history randomly shows it back ON

**Status:** OPEN 2026-12-07 — filed by kat (owner report) with the repro below; triaged on amo same day with the code pointers.

**Repos:** zed (this)

## The repro

1. Click the auto-prompt toggle OFF for the active thread.
2. Click another thread (switch away in the panel/history).
3. Re-click the old thread — expect auto-prompt OFF; instead it is **randomly ON**.

"Randomly": whether the OFF survives depends on which path re-opens the thread — the toggle survives only while the original `ThreadView` entity stays alive, and resets to ON whenever the view is recreated.

## Root cause (triage)

The toggle lives in two non-persisted, view-scoped bools:

- `AgentPanel.fork.auto_prompt_enabled` (`crates/agent_ui/src/agent_panel/fork.rs`, `ForkAgentPanelState`) — one panel-level bool, `default: true`.
- `ThreadView.fork.auto_prompt_enabled` (`crates/agent_ui/src/conversation_view/thread_view/fork.rs`, `ForkThreadViewState`) — one bool per live view entity.

`ToggleAutoPrompt` (`agent_panel/fork.rs` L112+) writes the active `ThreadView`'s bool and the panel bool — in memory only. There is no per-thread record anywhere.

On recreation, `ThreadView::new` (`conversation_view/thread_view.rs` L1096-1100) initializes `should_auto_prompt = true` and only honors an explicit value when the caller passes `AgentInitialContent::ContentBlock { auto_prompt_enabled, .. }`. Paths that load a thread without that payload (history re-open, restore, some panel flows) get a fresh view with the toggle **ON**, even though the worker turned it OFF for that thread — the exact "randomly back on".

## The fix shape

- Persist the toggle **keyed by thread/session id** (e.g. in the thread DB record or a small panel-level map keyed by `session_id`), not on the view entity.
- `ThreadView::new` resolves the initial toggle as: explicit `AgentInitialContent` value (new threads from an action) → persisted per-thread value (history/restore) → panel-level value (brand-new thread) — in that order.
- `ToggleAutoPrompt` writes the per-thread record alongside the view bool so a reopened thread restores what the user last chose for THAT thread.
- The panel-level bool stays as the default for brand-new threads only; it must never override a thread's own saved choice.
- Guard in tests: toggle off → drop the view → reload the thread from history → toggle reads OFF (deterministic, no randomness); a brand-new thread still follows the panel default; `branch_to_new_thread` keeps its explicit `auto_prompt_enabled: false`.

**Claimed:** zed-fleet@amo (this session), 1796612200, expires 2026-12-08T00:00Z — implementing the fix shape below (per-session-id persistence + the three-step resolution chain).
