# Issue 112 — auto_prompt continuation should key on the fix-them batch map (seal-sprints BATCH.md) as a first-class resume surface

**Status:** OPEN — filed 2026-12-09 (zed-ec0c021f@m3, the fix-them batch-lane scaffold session, epoch 1796786842). Unclaimed.
**Fleet refs:** seal-sprints sprint!412 (the 500k-class overflow-stall incident + the read-narrow law) · `seal-sprints/BATCH.md` (the batch map) · katgpt-rs `.agents/skills/fix-them` (the batch-fix skill).

## Premise

auto_prompt's context-overflow handler keys on the fleet Summary format — sections (3) what remains / (4) active plan state. sprint!412 measured the failure mode at the 500k+ class: the new-thread continuation fired LATE (only after the owner's manual prompt), and the handoff summary alone was not enough to resume — state survived on disk instead. The fix-them lane adds a second, purpose-built disk surface: `seal-sprints/BATCH.md`, whose batch rows carry branch names, issue leases, worktree/target paths, gate posture and state (`PROPOSED → CLAIMED → IN-FLIGHT → GATED → LANDED`), and whose Summary contract is section (4) carrying `BATCH.md: <batch>`.

## Ask (alignment, not a rewrite)

- [ ] When the overflow Summary's section (4) carries a `BATCH.md: <id>` token, the continuation prompt injects one pointer line telling the successor to read that batch row in `seal-sprints/BATCH.md` FIRST — bounded read: grep the batch id and read that row only, never the whole file (the sprint!412 read-narrow law).
- [ ] The overflow → summary → new-thread trigger must not require a manual prompt at the 500k-class (sprint!412's upstream task — verify at the next overflow event and record the datum there; one datum per event).
- [ ] A synthetic overflow handoff test (a fake Summary carrying a BATCH.md token) proves the pointer line renders and the successor's first action reads the named row.

## Scope guard

No change to the Summary contract itself — the sections are the fleet's wire format; the `BATCH.md:` token is an ADDITIVE consumer of section (4). The batch map lives in seal-sprints, not here; this repo only aligns the continuation plumbing (the handler + the continuation prompt), never the workflow content.
