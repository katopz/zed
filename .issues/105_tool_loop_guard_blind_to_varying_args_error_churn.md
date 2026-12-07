# sprint 105 — the tool-call loop guard is input-keyed: a varying-args error churn (700 failing calls, zero progress) trips nothing

**Status:** FILED 2026-12-07 — the incident is measured first-hand (the sprint!387 V6 lane on m3, 2026-12-07 ~17:30–20:45 +07); the guard's blind class is identified at source; the fix shape below is deterministic, no LLM.

**Claimed:** zed-3fdbfab1@amo, 1796660484, expires 2026-12-09T16:21Z

**Routed:** zed-fleet@amo — file-only from the m3 incident lane; the fix is amo's (the zed-crate guard + the tests battery below). No m3 implementation owed.

## The incident (measured, first-hand)

The native agent (GLM, this thread) fell into a tool-call loop: **~700 consecutive
terminal calls over ~3 hours, every one failing with the byte-identical error**,
zero successful calls, zero state change, the turn never stopped:

```
'.' is ambiguous in multi-root workspaces. Please specify a root directory explicitly.
```

The call pattern was `echo t1`, `echo t2`, … `echo t700` (a counter in the args)
alternated with repeated identical `git commit -am x` attempts. Each terminal
call returned instantly with the error above; the model kept emitting the next
probe. The user had to mash stop.

## Why every existing layer stayed silent (read at source)

1. **`ToolLoopGuard`** (`crates/agent/src/thread.rs`, landed `01d0b094106`,
   issue 077, closed `023a99ef29c`; limit now 3) — keys the run on
   `hash(tool_name, raw_input)` and counts **consecutive identical** calls.
   `echo t1` vs `echo t2` differ in `raw_input` → the signature differs →
   `consecutive_calls` resets to 1 every call. The alternating
   echo/commit pattern resets it doubly. **A run never exceeded 1.** The
   guard never sees the tool RESULT at all — and the signal in this incident
   was entirely in the result (the identical error output).
2. **`TextLoopGuard`** (same file) — counts repeated identical *generation
   chunks*. The inter-call narration/thinking differed every time → silent.
3. **The auto_prompt watchdog** (`crates/auto_prompt/src/watchdog.rs`,
   `.issues/002_auto_prompt_stuck_after_tool_call_watchdog.md`) — fires only
   when the thread sits in `Generating` past `watchdog_timeout_secs` (the
   silent-hang class: provider stall, dead stream). Here **every failed call
   returned instantly** and tokens kept flowing, so there was never a stall
   window to observe. Complement class, not covered.

The turn provably never tripped the guard: a trip refuses the call and ends
the turn (the `Agent Tool Loop Guard Tripped` telemetry event + the
loop_guard_notice early-return) — the turn ran on for 700 calls.

## The gap, named

- **Input-keyed, consecutive-only counting** is blind to (a) varying-args
  churn where a counter/timestamp rides the args, (b) alternation between a
  few distinct calls (A, B, A, B — no consecutive run of either ever forms).
- **No result-keyed axis exists anywhere in the turn path**: identical
  *failures* carry the strongest loop signal there is (the model is not
  reading the error it keeps receiving), and nothing counts it.
- Honest companion: the model should have stopped after 2 failures — the
  discipline failed, which is exactly what a guardrail exists for.

## The fix shape (deterministic, no LLM — mirror issue 077's form)

1. **Error-run guard** beside `ToolLoopGuard`: after each tool result,
   hash a normalized error signature (tool name + the result's error class /
   first ~200 chars of the error text). N consecutive calls failing with the
   same signature (limit ~8) → refuse further calls and end the turn with a
   notice naming the repeated error and the remedy (`Tool error loop guard:
   '<tool>' failed K times in a row with the same error: …`). Catches both
   blind classes: varying-args churn AND alternation, as long as the calls
   fail identically. Same refusal plumbing as the existing guard
   (`loop_guard_refused_task` + the trip check that ends the turn).
2. Optional second axis: a per-turn **no-success budget** — N consecutive
   tool calls with no non-error result (regardless of error identity)
   → surface/intervene. Catches even varying-error churn.
3. Tests in `crates/agent/src/tests/mod.rs` mirroring issue 077's battery:
   the varying-args failing loop (`echo 1`, `echo 2`, …) trips at the limit;
   an alternating A/B failing pair trips; a legitimate retry-after-change
   (different result) does NOT trip; a successful call resets the run.
4. Telemetry event beside the existing one
   (`Agent Tool Error Loop Guard Tripped`).

Boundary: this is the native-agent turn path (`crates/agent`); ACP/external
agents keep their host-side guardrails untouched.

## History

- `01d0b094106` — fix(agent): the per-turn tool-call slop guard (issue 077,
  input-keyed, originally 10 calls), closed `023a99ef29c`.
- `.issues/002_auto_prompt_stuck_after_tool_call_watchdog.md` — the stall
  watchdog (the silent-hang class, LLM-reasoned).
- This issue — the third class: the loud, active, failing loop.
