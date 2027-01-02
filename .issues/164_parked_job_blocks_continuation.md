# 164 — A parked job consumes a continuation slot and stalls an overflow successor
**Status:** IN PROGRESS — reproduced on amo, 2027-01-02. High priority for Auto Prompt.
**Claimed:** codex-amo, 1798872154, expires 2027-01-04T05:42:34Z

## Evidence

Bangkok time (+07), from Zed.log and ~/.agent-mail/continuation_census.log (journal times UTC).

- 13:21:15 — native session 5bc74bdf parked on job 01a2d508. Zed explicitly logged “its end mail resumes the thread; no continuation”.
- 13:24:33 — fork from 31a5fb41 blocked, successor ThreadId a9df3068 created with auto-submit off. The journal priced GLM at 2/2 with c12d7f94 generating and 5bc74bdf marked chain-pending+awaited-job. The sidebar showed the blocked banner as the title.
- 13:37:57 — same two GLM occupants, no resubmission recorded. The free Claude slot cannot admit GLM. The evidence explains the admission failure. It does not establish whether the successor survives eviction or recovers once capacity returns.

## Cause at 73b686a606

In crates/agent_ui/src/auto_prompt/mod.rs:1907–1938 the awaited-job branch clears _auto_prompt_task and sets WaitingForBackground. In continuation_cap.rs:105 the enabled state maps that wait to chain_pending. In crates/agent_mail/src/census.rs:52 that signal alone makes a thread active even with awaited_job set. recovery_target requires spare provider capacity. With one generator and one parked waiter, a cap of two should admit one more turn.

## Acceptance

- [ ] Distinguish mail-only waits from runnable work at signal collection. Preserve generating, real pending decisions and queued forks even when a job is also outstanding. Check all providers and retain wake/job delivery.
- [ ] Reproduce through the actual wait-state mapping with cap two, one generator and one parked job. Assert one active and one dormant. Verify two real generators still block.
- [ ] Exercise a blocked background successor through a tick after one occupant parks. Assert exactly one send with banner stripped and original handoff intact, then resume the waiter on job mail. Verify the journal and sidebar agree.
