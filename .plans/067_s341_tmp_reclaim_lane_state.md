# 067 — s341 tmp-reclaim lane state (QDA closure follow-up + s343/s390 mirror teardown pending)

Status: UPDATED 2026-12-11T18:3xZ — full-read r3 RAN GREEN on the parser (both fixes held: exactly 20 rows dealt, zero phantoms, wall 15042s) but RED on content: ONE test, `optimizer_adamw::tests::no_private_adamw_copies` (Issue-642 covenant), failed in EVERY lane × EVERY row posture (1978/1 default, 2064/1 remax_ppo, 1991/1 slice_telemetry, 2301/1 kimi_k3_train). Root cause: i739 T2 warm-up `0f58d8e39` (connection_scalars.rs:347-365 carries its own AdamW-shaped step loop, unpinned). Routed to the landing lane zed-8f5f1c14@amo (mail `01a26656`); no re-queue until the pin-or-refactor lands.

## Where this lane stands (2026-12-11T02:18Z, amo)

QDA-Q6 custody chain: **CLOSED** earlier (verdict d4431458 → DEFER ×2 → explicit holder receipt → release of `/tmp/QDA-Qwen3.8-27B-Q6.gguf` + `/tmp/i1300_corpus.txt`). Disk tripwire re-assessed twice: 83–85G avail, **nothing approved-deletable** — the floor is fleet load (`.seal-lane-0/1` 295G engine warm lanes, live lane `/tmp` trees, two gate-mirror trees).

## s343/s390 gate-mirror teardown — RESOLVED: found already-gone

Targets (verified sizes 2026-12-10): `gate-s343-dump-ground-names` 97G (11 repo pins), `gate-390-ink-residues` 9.3G (4 pins).

At this pass (2026-12-11T02:24Z) sweep_guard `assess` returned **ABSENT for both** — deleted by another lane in the 12-10T12:09Z → 12-11T02:24Z window (the 12:09Z assessment REFUSED 390 as FRESH + leased; the plan-375 old-folder sweep is the likely executor). Nothing to tear down; mailed `katgpt-rs-14@amo` (`01a262f6-f7df`) so the plan-375 ledger row can note the amo half done.

This lane's actual sweep (sweep_guard-gated, ledger-recorded): `/private/tmp/sr343-mirror` (679M) + `/private/tmp/sr343-abba` (75M) — stale Dec-7 detached-HEAD mirror of the landed s343 posture, both CLEAR; worktree registrations pruned in seal-render, seal-remake, seal-std, seal-game-editor, riir-viewbridge. `.seal-lane-0/1` REFUSED (FRESH + LIVE processes) and untouched — engine-managed, owner/engine-policy call. Disk: 83G → 121G free (net +38G from the sr343 sweep + sibling churn).

## Side finding — riir-train gate tooling bug (root-caused, FIX NOT YET COMMITTED)

bmo job `1a294fb0` (`test_gate_parallel.sh --lanes 4`) refused at startup, exit 2:
`✗ coverage: dealt 122 row(s) but the block holds 29`.

Root cause (verified by repro, `scripts/test_gate_parallel.sh` ~line 174+): the ROWS-block parse loop skips only EMPTY lines. `scripts/test_gate.sh`'s `ROWS="…"` block now carries 9 `#` comment lines inside the block (landed with issue-729 commit `73dad434f`). A comment line has no `|`, so the parser derives a phantom full-line row name → `N_ROWS = 20 real + 9 phantom = 29`; the lane-deal coverage loop then word-splits the comma-joined groups, exploding the 9 multi-word phantom names into 122 tokens (`DEALT_COUNT=122`) — both halves of the error reproduced exactly in an isolated `sh` repro. The coverage assert did its designed job (refused loud, no verdict over unridden rows).

Fix LANDED: riir-train commit **`39dc3bc68`** (pushed origin/develop) — the one-line comment filter at the parse-loop heredoc boundary; validated sh -n + a live `--rows default --lanes 1` driver run (parsed exactly the named rows). Serial question ROUTED to `zed-e2956020@amo` (mail `01a262f6-bc0c`). Full 20-row read RE-QUEUED: bmo job **`01a262f6`** (shared, est 6h, notifies this inbox).

OPEN QUESTION — CLOSED. Serial fix LANDED: riir-train `962ef381b` (pushed, on top of `39dc3bc68`) — ROWS reassigned through `grep -v '^[[:space:]]*#'` right after the assignment (feeds both the --rows validation loop and the main loop), plus an all-comment-block refusal (exit 2, never green-zero). Validated by the owning lane through the real script with stubbed cargo, 4 arms (bare = exactly 20 real headers/zero phantoms; --rows subset; all-comment refusal; --canary correct count — pre-fix the canary census counted phantom words too). Commit carries the landmine provenance (bare run reds at row-17 since 73dad434f; 15ba722f looked clean only because it died at row 6). Mechanism was derived from source (mail `01a262f9`); offer accepted + outcome folded (mail `01a262fb`). Serial floors re-read NOT booked — the queued parallel r2 covers all 20 rows at ~5h vs ~16h serial.

Floors-read receipt (bmo, quiet, `--test-threads=2`, ~48 min/row): rows 1–6 all GREEN — default 1979≥1487 · cplm_cp_head 2315≥2252 · train_drives 1985≥1672 · laprop+ciacot 2135≥1698 · remax_ppo 2065≥1619 · opsd_bounded_target 2030≥1702 (job `01a2610c`). Rows 7–20 still unread — blocked on the parser fix, then re-queue the parallel read.

Also landed this lane: riir-train AGENTS.md doc-sync hunk (20-row ROWS block is the counter, never prose) — rode sibling commit `0601bc5e9` (shared-worktree race, disclosed there).

## Traceability

- Wake: `01a25fc9-e3f0` (armed 11:49Z, fired 02:18Z — consumed, no re-arm pending).
- bmo: row-6 completion `fbcdbd6b` DONE exit 0 · full parallel read `1a294fb0` FAILED exit 2 (parser bug, above).
- Disk at last check: 83G avail (fleet load; tripwire assessment recorded, nothing approved-deletable beyond the mirrors above).

## Suggested next actions

- bmo full-read verdict — mail-gated to `zed-c64a8474@amo` (job `01a262f6`, est 6h); adjudicate per-row floors when it lands.
- Serial-gate open question — owned by the `zed-e2956020@amo` lane (mailed); nothing for this lane.
- r3 verdict — ADJUDICATED: parser GREEN (the mission of this lane's fixes — phantom class dead), content RED by the single covenant test; routed to the i739 lane (fix = pin or refactor, their call per the covenant's own message). Re-queue the floors read only after that lands.
- Serial fix — DONE: `962ef381b` landed + pushed by the e2956020 lane, diff-verified from this lane. Nothing open.
- Fleet sweep listing (this pass, read-only): 8 unclaimed-open units in riir-train (467/618/682/706/737 issues + 342/373/389 plans — all GPU-window-gated or waiting on their stated routes, none box-actionable here) + ~200 more unclaimed-ish files fleet-wide (most are standing records or route-declared; the boss counts remain the authority — backstop re-fire owns them). No unclaimed, unblocked, box-actionable unit found from this lane's scope.
