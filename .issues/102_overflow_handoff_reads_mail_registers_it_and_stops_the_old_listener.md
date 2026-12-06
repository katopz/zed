# 102 — agent threads: on context overflow with pending mail, the handoff must read the mail, register it in the successor's summary, and stop the old thread's mail listeners (no divert)

**Status:** OPEN 2026-12-06 — filed from a measured five-hour agent-mail orchestration session (m3, seal-sprints/plan-664 T5 GOAT-cell chain) where every failure mode below fired live. Workaround executed manually (steps 1-3); requesting the product behavior.

**Repos:** zed (this)

## The request

When an agent thread hits context overflow and there are received/unhandled mails, the automatic handoff (the existing `SessionStart:resume` / auto-prompt continuation) should, BEFORE opening the successor thread:

1. **Read the mail** — drain the dying thread's inbox and include each pending mail's actionable content in the handoff.
2. **Register the mail in the successor** — the successor's opening context must contain: the old context's summary + the mail content + the summary's own "(5) Suggested next actions" line, merged into ONE handoff state, so the new thread treats the mail as already-read work-in-progress instead of fresh input.
3. **Stop the old thread's mail listening** — the dying thread's inbox address must stop accepting/surfacing mail (or its pending deliveries must be marked superseded), so stale job-failure notices, crossed peer mails, and armed-but-dead wake IDs cannot DIVERT the successor into re-doing superseded work.
4. **Open the new thread as usual** — the existing auto-prompt overflow behavior, unchanged.

## Measured incidents (one session, 2026-12-06, m3, thread `zed-06084082@m3`)

1. **Six scheduled wakes stacked.** A rig job (the T5 release cell on bmo) kept failing on provisioning laws, so the lane re-armed its adjudication wake five times: 08:30Z / 09:45Z / 10:30Z / 11:00Z + the job's own end-mail — six pending deliveries, no cancel verb exists (`agent-mail scheduled --cancel` -> `unexpected argument`). Each stale firing costs a turn: the handler reads the queue, finds the newest state, defers, stops. The successor thread must know which wake id is AUTHORITATIVE; today that survives only if the summary spells it out (the fleet's "RE-ARM ON CONTINUATION + arm from the live inbox only" law exists precisely because of this).

2. **Crossed mails read as fresh work.** Three peer mails (s331's "standing by", i280's watch adjustments, sprint!024's fyi) arrived while their asks were already answered by events on develop. A successor thread reading them as NEW input re-does answered work or double-answers — the divert step 3 exists to prevent.

3. **The dead-inbox swallow.** Wakes armed `--as <old-thread-inbox>` fire into an inbox whose owning thread is dead post-overflow — the mail is delivered to nobody (the fleet's measured 01a23582 dark-inbox incident). Today the workaround is the re-arm law; the product fix is step 3 (kill the listener at handoff) so arming state can't silently orphan.

4. **Job end-mails masked by exit-code pipes.** The bmo cell job's command ended with a `tail` pipe, so the rig reported exit 0 while the compile inside had failed — the successor reading only "exit 0" skips adjudication. Handoff registration (step 2) must carry the log-tail caveat alongside the mail, not just the exit code.

## The shape (for the implementer)

- On overflow detection with a non-empty inbox: run the thread's summarizer ONCE MORE with the drained mails attached (the fleet's handoff-summary format already has numbered sections; the mail digest slots in as its own section).
- Persist a "superseded" marker on the old inbox (or forward-and-close): deliveries to it after handoff return gone-style metadata the successor can surface, not silently queue.
- The successor's system context gains one line per pending delivery: `mail <id> from <addr> — REGISTERED in handoff section N` so the model can distinguish carried-over state from fresh input.
- Keep the existing single-successor auto-prompt flow; this only adds the mail drain + listener teardown before it.

## Workaround in use (manual, until implemented)

The dying thread (a) reads the mails itself, (b) writes the merged summary with an explicit "pending wakes/mails: stale, superseded by <newest wake id>" line, (c) instructs the successor (via the summary) to re-arm every timer from ITS OWN live inbox and to ignore any mail older than the handoff timestamp.

## Store note (measured while executing the workaround)

Scheduled (not-yet-due) mail lives as plain files: `~/.agent-mail/inbox/<name>/later/<due-epoch>_<id>.json`.
There is no CLI verb to cancel one (`scheduled` is print-only), so step 3's listener teardown today means
deleting those files (a one-liner the handoff could run itself: `rm ~/.agent-mail/inbox/<name>/later/*` —
or better, a `scheduled --cancel <id>` verb). Back up first if the mail content matters; `agent-mail
scheduled` immediately reflects the removal.

**Claimed:** boss@amo, 1796526458, expires 2026-12-09T00:00Z — boss lane holds the claim; implementation routes to the amo runner lane (the sprint!326/zed-098 lineage) on its next pass; this filing lane lived every failure mode in this issue over the 12-04/05 orchestration day.
