# 121 — a thread that stopped to wait for a rig job shows "Processing…" instead of "Waiting for background task…"
**Status:** FIXED in 7c55e83454 — awaiting live confirmation

## Evidence (m3, 2026-12-10, Claude session 47ee4f88 "Strategygram FSM panel teardown")
- 09:38Z the agent queued job `01a25f51` on amo with `--notify katgpt-rs-fe@m3` and ended with `<stop>`, blocked on that job.
- 16:38:51 / 16:40:41 local: each stop showed `Processing…` for ~90 s (`warm_plan_snapshots` git fetches on a load-16 m3) before `decide_claude`; the second decision rejected the `<stop>` and re-prompted a thread that had nothing to do until the job landed.
- Zed had no signal for the wait: no background terminal (the job runs on amo), and the end mail is not a scheduled wake.

## Fix
- [x] `agent_mail::awaited_jobs`: `rig run --notify <inbox>@<this rig>` records the job under the inbox; `Mailroom::deliver` settles it when the terminal notice (`job <short> <OUTCOME> on …`, not STARTED/AUTO-CANCELLED/POISONED) lands; deadline = timeout+1h, else 4×est+1h, else 24h, capped at 72h.
- [x] `session_record::awaited_jobs` resolves the session's inboxes like `pending_wake`.
- [x] auto_prompt's wake gate: an awaited job parks the turn as `WaitingForBackground` ("Waiting for background task…") — no snapshot fetch, no orchestrator call. An overflowed native thread still owes its Summary/fork first.
- [x] The wait clears when the agent resumes: a bridge mail turn (i120 yield, extended) or a self-resume (Claude Stop-hook rewake) via `clear_job_wait_on_resume`.
- [x] Plan snapshots build up to 8 repos at once (`context_files::origin_snapshots`, both the Claude warm and the native read) — a ~30-repo lane went ~90 s → about one fetch round.
- [ ] Live: a stop after `rig run --notify` logs `waiting for job … no continuation` and shows the waiting label until the end mail resumes the thread.
