# 123 — Boss open-work scan reads finished and parked records as open work
**Status:** FIXED in 680ba599d5 — awaiting the next boss tick's counts

## Evidence (2026-12-10, fleet scan of 3018 `.issues`/`.plans` files)
- `watch::open_item` found the status line only when it began with plain `Status`. The fleet writes `**Status:** …`, so every bold status was invisible: ~1120 files whose first status word is COMPLETE (575), DONE (222), LANDED (219), CLOSED (104) were read as open whenever they kept a stale `- [ ]` box.
- PARKED / INTEL / DEFERRED records (e.g. riir-infer 1207, 1303) were surfaced on purpose, with the boss model left to triage them. Each tick spent a GLM turn re-reading "DEFER stands" (riir-auth 005 carries three such re-adjudications). The inflated counts also sent every housekeeping lane sweeping non-work.

## Fix
- [x] Status line found past leading markdown markers (`*`, `_`, `>`).
- [x] A status whose first word is PARKED / INTEL / DEFERRED hides the file, checkbox or not (position-gated like LANDED; "OPEN — deferred design lane" stays open). Verdict (Claude, under the 2026-11-11 gating law): reverse the old "surface PARKED, the boss triages" contract; the triage cost a turn per item per tick and changed nothing.
- [x] An OPEN first word is never finished by a later word ("OPEN — T1 CLOSED" stays open).
- [ ] Live: after the agent-mail CLI reinstall, `agent-mail rig status` per-repo counts drop and boss incidents stop naming parked items.
