# 107 — auto_prompt never fires on a canceled tool-call storm: cancel results keep the turn alive and both loop guards exclude them by design

**Status:** OPEN 2026-12-08 — filed from a live m3 incident (riir-react draw-lane continuation session). Verdict: the auto-prompt continuation keys on a turn boundary (idle / context-overflow summary handoff / `<stop>` adjudication); a turn that degenerates into a user-canceled tool-call storm never reaches ANY boundary, so the chain halts with open unblocked work until the owner intervenes by hand. The earlier clean overflow handoff in the SAME session re-fired correctly — the clean path works; the canceled-storm path is the gap.

**Repos:** zed (this)

**Claimed:** zed-ac@amo, expires 2026-12-08T12:00Z
scope: fix shape 1+2 (cancel-run guard ending the turn).

## The incident (2026-12-08, m3, riir-react draw-lane session)

1. The session resumed from a context-overflow handoff — auto_prompt FIRED for that one (the successor thread opened with the 5-part Summary and work resumed). Clean path proven.
2. Mid-task, the agent tried to extract a compile error (E0382) from cargo output via a batch of parallel `terminal` calls piped through `grep -E`.
3. The emitted batch was DEGENERATE: ~100+ parallel calls in ONE assistant message; every grep pattern whitespace-only (literal tabs/spaces instead of the intended regex); one call's `command` truncated mid-string (`CARGO_TARGET_DIR=... lane locked-session test fix`); one call carrying an explicit `timeout: null`.
4. The owner canceled the batch. Every result came back `Tool canceled by user`; the model kept generating more canceled calls — the turn never went idle, never produced a Summary, never ended.
5. auto_prompt never fired. The owner had to intervene manually (cancel, prompt for a Summary), and the next turn's work sits parked uncommitted.

## Root-cause chain (why the continuation never engaged)

- Canceled tool calls RETURN results to the model. The model responds to them and keeps calling tools. There is no turn end, no idle event, no Summary handoff — so the `SessionStart:resume` / auto-prompt continuation (the mechanism issue 102 builds on) never has a boundary to key on, and there is no `<stop>` for the open-work rejection rule to reject.
- **Both loop guards are structurally blind to this class:**
  - The OLD input-keyed `ToolLoopGuard` (issue 105) counts consecutive identical raw_input runs — the storm's arguments VARIED (different degenerate patterns, one truncated command), so every counter reset to 1.
  - The NEW result-keyed error-run guard (issue 105's fix, `e364453698`) deliberately EXCLUDES cancel-sentinel results ("cancel sentinel + guard refusal results excluded") — and the storm's every result WAS the cancel sentinel.
  - Net: a pure cancel-storm trips nothing and ends nothing.

## Secondary finding — the degenerate batch itself

~100+ parallel tool calls accepted for dispatch in one message, with whitespace-only string parameters, a truncated command, and an explicit `timeout: null`. Either the model emitted degenerate parameter strings (generation degeneration — model-side) or the tool-call serialization desynced between reasoning and emitted arguments (pipeline-side). Undecidable from inside the session; today nothing logs it either way. Independently: there is no cap on parallel batch size, so one degenerate message can flood the UI with 100+ cancellable calls.

## Fix shape (suggestions for the implementer, not a design)

1. **Cancel-run guard**, mirroring the error-run guard: N consecutive canceled calls (N=9 to match) trips — replaces the results with the notice, and ENDS THE TURN. Ending the turn is the point: it creates the boundary auto_prompt needs to adjudicate open work.
2. Or/and: a parallel batch where EVERY call was canceled ends the turn loudly (all-canceled = the human said stop; the model re-planning into more calls is the failure).
3. Cap parallel tool calls per assistant message (the storm was 100+).
4. Emit-time log of degenerate tool-call parameters (whitespace-only strings, explicit nulls, mid-string truncation) with the span — so model-degeneration vs serialization-desync becomes decidable from the log instead of a judgment call.

## Evidence (verbatim from the session transcript)

- Repeated malformed shape: `CARGO_TARGET_DIR=/tmp/... cargo test -p react-loop 2>&1 | grep -E "<tabs/spaces>" | head -10`
- Truncated command: `CARGO_TARGET_DIR=/tmp/ri-react-draw lane locked-session test fix`
- One call with `"timeout": null`
- ~100+ consecutive `Tool canceled by user` results in one batch window; zero guard trips; zero turn ends.

## Repro sketch

Drive an agent into a compile-error extraction with grep pipelines; get a degenerate batch emitted (or plant one); cancel the batch from the UI; observe: no guard trips, the turn keeps emitting, no auto_prompt continuation, open work stranded until a human messages the thread.

## Related

- 102 — overflow handoff must read mail / register it / stop the old listener (the same auto-prompt continuation, mail-axis)
- 105 — the two loop guards (input-keyed found blind; result-keyed fix `e364453698` with the deliberate cancel-sentinel exclusion this issue qualifies)
- 106 — auto_prompt toggle not persisted per thread (CLOSED, folded into `.docs/038_closed_issue_records.md`)
