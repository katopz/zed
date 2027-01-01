# 163 — Thread history keeps spinning after stopping Auto Prompt during a background wait
**Status:** OPEN — reported on macOS with Codex ACP, 2026-12-31. Source inspected at a99a0663f8. Manual reproduction pending.
**Claimed:** codex-0207f50ce11f@m3, 1798796783, expires 2027-01-02T09:46:23Z

## Reproduction

1. Start a long-lived background terminal in a Codex thread, for example a local review server. Let the agent finish its turn with Auto Prompt enabled.
2. Wait for the chat control to show “Waiting for background task…”.
3. Press Stop on the Auto Prompt control. Confirm that the chat button leaves its waiting state.
4. Inspect the same thread in history, then switch threads and return.

The reporter saw the chat button stop while the history row kept spinning. Its detail began with “background terminal 'exec_command: /bin/zsh …”. Live local servers existed at inspection time. The screenshot does not establish which command owned the indicator or whether its exit was missed.

## Expected behavior

Once the user stops the wait and generation is idle, history should stop animating immediately. Keep any live terminal discoverable through a separate, non-spinning indicator with its command and status. Stopping Auto Prompt should leave the server running and prevent a later terminal exit from restarting the stopped chain.

## Investigation notes

- `crates/agent_ui/src/conversation_view/thread_view/fork.rs` handles stopping the wait and resetting Auto Prompt to Idle.
- `crates/acp_thread/src/fork.rs` counts completed tool calls with a live display terminal as background work. In `terminal.rs`, `is_display_running` depends on receiving terminal exit output.
- `crates/sidebar/src/sidebar.rs` currently tests for Running in `test_idle_thread_with_background_work_runs_with_reason`. Check both the live view and the retained session snapshot. A live terminal alone can explain this symptom. Check missing exit notifications separately if it persists after process exit.
- Preserve the background-work retention protections in issue 147.

## Acceptance checks

- [ ] Reproduce the stop while a terminal is live. Verify chat and history agree immediately and after navigating away and back.
- [ ] Verify the terminal remains usable, its badge clears on exit, and the stopped chain stays idle.
- [ ] Cover both a live thread and a retained snapshot in regression tests. Confirm a genuinely generating turn still spins.
