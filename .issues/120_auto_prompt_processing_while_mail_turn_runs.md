# 120 — auto_prompt shows "Processing…" (and spends an orchestrator call) on a thread a mail turn is running
**Status:** FIXED in the commit that adds this file — awaiting live confirmation

## Evidence (amo Zed.log, 2026-12-10, i119 build)
- 16:04:06 `[deliver] 1 envelope(s) start a turn on session f6d43707`; 16:04:08 `on_thread_stopped` starts a decision; 16:04:19 `agent resumed while the decision was pending — dropping it (session=f6d43707, status=Generating)`.
- Owner screenshot: the thread is streaming while the toggle shows `Processing…`.

## Root cause
A thread's stop starts an async auto_prompt decision (LLM call, seconds). Mail queued on the thread is delivered right at that stop (7305d2169d boundary delivery) and starts a new turn. The decision is only discarded when it lands (`abandon_stale_decision`), so the UI shows Processing on a running thread and the orchestrator call is spent for nothing. i118 gap 7 (2420a8b1ef) gives view-less mail sessions a view, so every mail thread now hits this.

## Fix
- [x] `ThreadView::yield_auto_prompt_to_mail_turn`: on `SubmissionUpdated`/`StatusChanged`, a running mail turn (`latest_submission_was_mail` + Generating) drops a `Processing`/`Scheduled` decision task (cancelling its LLM call) and sets Idle. The mail turn's own stop re-runs the chain.
- [ ] Live: no `agent resumed while the decision was pending` after a `[deliver] … start a turn`; instead `mail turn started while a decision was pending — yielding to it`.
