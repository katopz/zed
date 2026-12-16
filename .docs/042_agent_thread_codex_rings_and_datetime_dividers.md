# 042 — agent thread: Codex usage rings + datetime dividers

**Status:** SHIPPED 2026-12-16 — Codex rings 44d83437aa, datetime dividers 2169ad01ad; release DMG built from 2169ad01ad (v1.27.0) and mounted on amo (m3 offline at the time).

## Codex usage rings (44d83437aa)

- codex-acp drops rate limits, so `crates/agent_ui/src/codex_usage.rs` (`CodexUsageStore`) tails the newest `~/.codex/sessions/YYYY/MM/DD/rollout-*.jsonl` every 30 s and reads the last `token_count` event's `rate_limits` (primary/secondary windows with `window_minutes`).
- Windows are labeled by length, not slot: some plans report a weekly-only primary window, so "primary = 5h" is wrong.
- Rendering reuses the Claude ring (`UsageRing` / `AgentUsage` / `UsageTooltip` in `thread_view/fork.rs`).

## Datetime dividers (2169ad01ad)

- `crates/agent_ui/src/thread_timeline.rs`: per-session `ThreadTimeline` (prompt index → sent time, prompt index → `TurnStop { at, reason }`), a `ThreadTimelines` global persisted in KV as `agent_thread_timeline:{session}`. Fed from `ConversationView::handle_thread_event` via `observe_thread_event`. Replayed history is skipped (`AcpThread::is_replaying_history`) so reloads don't restamp old prompts.
- Dividers render as `—— {local %Y-%m-%d %H:%M:%S} ——`, styled like the Branch divider:
  - above each user prompt: the mail `sent_at` attribute when present (`mail_prompt.rs`), otherwise the recorded prompt time;
  - at turn end: `Stopped {at} • {reason}` before the Branch button. Reasons: max tokens / max turn requests / refused / cancelled / error; a normal end turn shows no reason;
  - a final stop divider when the last turn has no assistant reply, so a silent stop is still visible.
- Threads from before the change have no timeline. Their dividers appear only from the next prompt on.
