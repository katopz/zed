# 123 — Boss open-work scan reads finished and parked records as open work
**Status:** FIXED in 680ba599d5 — awaiting the next boss tick's counts

## Evidence (2026-12-10, fleet scan of 3018 `.issues`/`.plans` files)
- `watch::open_item` found the status line only when it began with plain `Status`. The fleet writes `**Status:** …`, so every bold status was invisible: ~1120 files whose first status word is COMPLETE (575), DONE (222), LANDED (219), CLOSED (104) were read as open whenever they kept a stale `- [ ]` box.
- PARKED / INTEL / DEFERRED records (e.g. riir-infer 1207, 1303) were surfaced on purpose, with the boss model left to triage them. Each tick spent a GLM turn re-reading "DEFER stands" (riir-auth 005 carries three such re-adjudications). The inflated counts also sent every housekeeping lane sweeping non-work.

## Fix
- [x] Status line found past leading markdown markers (`*`, `_`, `>`).
- [x] A status whose first word is PARKED / INTEL / DEFERRED hides the file, checkbox or not (position-gated like LANDED; "OPEN — deferred design lane" stays open). Verdict (Claude, under the 2026-11-11 gating law): reverse the old "surface PARKED, the boss triages" contract; the triage cost a turn per item per tick and changed nothing.
- [x] An OPEN first word is never finished by a later word ("OPEN — T1 CLOSED" stays open).
- [x] CLI measured 2026-12-10 19:37 (+07): `agent-mail rig status` (new binary) cut the fleet count 279 → 250 (riir-train 179→166, riir-refine 18→11, seal-sprints 30→27, riir-infer 13→11, riir-ai 8→6, riir-dapps 7→6, seal-remake 6→5).
- [ ] Live: the running Zed links the old `agent_mail` and rewrites `fleet-cache.json` with the old counts (seen 19:35) — confirm after the Zed reinstall that the cache holds the lower counts and boss incidents stop naming parked items.
