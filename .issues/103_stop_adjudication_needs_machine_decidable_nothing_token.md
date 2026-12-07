# 103 — agent threads: the post-turn `<stop>` adjudication needs a machine-decidable nothing-token (hold vs re-prompt vs spawn keyed on prose today)

**Status:** CLAIMED 2026-12-07 — filed from the plan-664 T5 follow-through (thread `zed-91a2dbb5@m3`, the overflow successor of 102's session): the harness held correctly on the measured turn, but only by reading PROSE; the same summary shape one clause away from misfiring in both directions. Adjacent to 102 (the overflow+mail handoff) — that one fixes WHAT the successor receives; this one fixes HOW the harness decides what a finished turn's `<stop>` MEANS. Neither subsumes the other.

**Claimed:** zed-fleet@amo (this session), 1796606091, expires 2026-12-08T00:00Z — implementer lane on amo; the shared `classify_keyword_stop` parser in `crates/auto_prompt` is the substrate (all three decision paths route through it). 102 stays with its live boss@amo lease (expires 2026-12-09).

**Repos:** zed (this)

## The defect

After a turn ends with `<stop>` + the mandatory `## Summary` (the fleet's handoff/state format — sections (1)-(5), `(3) What remains` + `(5) Suggested next actions`), the auto-prompt layer must adjudicate: **hold (accept the stop) · re-prompt the same thread · spawn a successor thread**. Today the nothing-signal is unmarked prose:

- The measured turn (2026-12-06, the safety-wake no-op): §(3) opened "nothing owed by this lane" then listed two advisory items (the measured-G4 allocator assertion, the reopen trigger binding "the next rule-slice lane") and §(5) said "none". A naive key that reads ANY §(3)/§(5) bullet as work misfires FALSE-POSITIVE (spawns or re-prompts on advisory items); only the prose clause "nothing owed" disambiguates. Empirically the harness held — correct outcome, prose-level mechanism.
- The inverse class is equally live: the fleet's stop-validation law says "a `<stop>` above open, unblocked work is rejected and re-prompts" — that rejection needs the SAME parser. A summary whose §(3) lists real unblocked work but buries it under advisory items can FALSE-NEGATIVE into a hold, silently dropping the work (the owner's terminal-scope law exists because lanes have declared "nothing actionable" over open items).
- The spawn axis: spawning a successor is correct ONLY for context-overflow continuation. No-overflow + true-nothing must HOLD (spawning a successor to conclude "nothing" burns a whole turn re-deriving the summary it was handed — measured: the wake no-op turn was ~300 words; a spawned successor would have done exactly that). No-overflow + listed unblocked work = re-prompt the SAME thread, never spawn.

## Measured contrast (one arc, both correct outcomes, one fragile mechanism)

1. **Spawn (correct):** thread `zed-06084082@m3` overflowed mid-task with §(3) listing live work (the T5 release run + a lease to re-arm) and §(4) carrying a live lease + armed wake ids — the overflow successor spawned and resumed. Correct under overflow + live work.
2. **Hold (correct, by luck of prose):** the successor's wake no-op turn — no overflow, §(3) true-nothing with advisory residue, §(4) no live state, `<stop>`. Held. Correct outcome; a bullet-reading key would have misfired here.

## The request

1. **A canonical nothing-token** in the Summary contract (one line in the fleet's AGENTS.md law, enforced like the rest of the format): §(3) MUST open with the literal token `NOTHING` when the lane owes nothing — e.g. `(3) What remains: NOTHING (advisory: …)` — advisory residue stays as a parenthetical, never parsed as work. Anything else in §(3) = work.
2. **The stop adjudicator keys on the token + the overflow flag, nothing else:**
   - overflow + work → successor (102's handoff: drain → register → teardown → open)
   - overflow + NOTHING → fall through to the idle loop (the existing law)
   - no overflow + NOTHING → hold, accept the stop
   - no overflow + work → re-prompt the SAME thread (reject the stop), never spawn
3. **The rejection direction uses the same parser** — a `<stop>` whose §(3) carries unblocked non-advisory work is rejected and re-prompts in place; the advisory-parenthetical is never work.

## The shape (for the implementer)

- The token is the contract, not NLP: the summarizer already emits numbered sections; the nothing-case is one literal string at a fixed position. One regex, both directions (accept-hold and reject-re-prompt).
- Overflow detection already exists (102's trigger); the adjudicator composes it with the token — a two-input table, no new state.
- Guard the misfire classes in tests: a §(3) whose ONLY content is the token + advisory parenthetical holds; a §(3) with the token MISSING but advisory-only bullets still re-prompts (the token is mandatory — its absence IS the work signal; "silence is not nothing").

## Workaround in use (manual, until implemented)

The fleet law already carries the burden in prose: every Summary §(3)/(5) must spell out "why it is blocked/gated/sibling-owned" per item, and the AGENTS.md auto_prompt note ("context-overflow handler keys on this exact format") — i.e., today the model self-disciplines the signal and the harness trusts prose. Works until a lane writes a sloppy summary; the token makes it structural.

