# 067 — s341 tmp-reclaim lane state (QDA closure follow-up + s343/s390 mirror teardown pending)

Status: TEARDOWN-PENDING-VERIFY — wake `01a25fc9-e3f0` fired 2026-12-11T02:18Z; checks (a)+(b) PASS, check (c) lease-fold UNVERIFIED (workspace scope: this lane now runs inside the `zed` workspace, sibling repos unread); NO deletion performed; successor executes teardown after verifying (c) in `seal-sprints`.

## Where this lane stands (2026-12-11T02:18Z, amo)

QDA-Q6 custody chain: **CLOSED** earlier (verdict d4431458 → DEFER ×2 → explicit holder receipt → release of `/tmp/QDA-Qwen3.8-27B-Q6.gguf` + `/tmp/i1300_corpus.txt`). Disk tripwire re-assessed twice: 83–85G avail, **nothing approved-deletable** — the floor is fleet load (`.seal-lane-0/1` 295G engine warm lanes, live lane `/tmp` trees, two gate-mirror trees).

## s343/s390 gate-mirror teardown — the one pending reclaim (~106G)

Targets (verified sizes):
- `/Users/katopz/git/gate-s343-dump-ground-names` — 97G, `gate_mirror.py` tree (`.gate_mirror.json` pins 11 repo worktrees: seal-game-editor, katgpt-rs, riir-ai, riir-auth, riir-game-sdk, riir-grams, riir-llm, riir-neuron-db, riir-shader, seal-render, seal-std)
- `/Users/katopz/git/gate-390-ink-residues` — 9.3G, pins 4 (seal-render, seal-game-editor, seal-remake, seal-std)

Wake precondition results at fire time (02:18Z, lease exp 2026-12-11T00:30Z passed):
- **(a) no live session: PASS** — `lsof +D` clean on BOTH mirrors; `ps` has zero s343/s390/gate_mirror entries.
- **(b) owning lanes done: PASS** — newest lane log `/tmp/s390-land.log` mtime Dec 10 19:31 (~6.8 h stale > 2 h gate); `/tmp/s343-*.log` stale since 17:11–17:16; no cargo/rsync processes for either lane.
- **(c) lease lines folded: NOT VERIFIED** — `seal-sprints` is outside this workspace's roots; do not skip it.

Successor procedure (execute only when (c) verifies, or a fresh full re-check of (a)+(b) passes):
1. `python3 /Users/katopz/git/riir-ai/scripts/gate_mirror.py teardown gate-s343-dump-ground-names` then same for `gate-390-ink-residues`.
2. Fallback if the verb refuses: `rm -rf` each mirror dir + `git worktree prune` in every repo listed in its `.gate_mirror.json`.
3. Report `df -h /` delta (expect ~+106G from the 83G floor). `.seal-lane-0/1` (295G) are engine-managed warm lanes — **flag only, never delete** (owner/engine-policy call).

## Side finding — riir-train gate tooling bug (root-caused, FIX NOT YET COMMITTED)

bmo job `1a294fb0` (`test_gate_parallel.sh --lanes 4`) refused at startup, exit 2:
`✗ coverage: dealt 122 row(s) but the block holds 29`.

Root cause (verified by repro, `scripts/test_gate_parallel.sh` ~line 174+): the ROWS-block parse loop skips only EMPTY lines. `scripts/test_gate.sh`'s `ROWS="…"` block now carries 9 `#` comment lines inside the block (landed with issue-729 commit `73dad434f`). A comment line has no `|`, so the parser derives a phantom full-line row name → `N_ROWS = 20 real + 9 phantom = 29`; the lane-deal coverage loop then word-splits the comma-joined groups, exploding the 9 multi-word phantom names into 122 tokens (`DEALT_COUNT=122`) — both halves of the error reproduced exactly in an isolated `sh` repro. The coverage assert did its designed job (refused loud, no verdict over unridden rows).

Fix (one point): in the parse loop, add before name derivation:
```sh
case $row in \#*) continue ;; esac
```
Comment lines then never enter `ALL_ROWS`/`ALL_NAMES`; deal + coverage see exactly the 20 real rows.

OPEN QUESTION (do not hand-wave): the **serial** `test_gate.sh` ran clean on bmo (job `01a25fc9-f818`: rows 1–6 headers/floors printed correctly, zero phantom rows) despite `for row in $ROWS` word-splitting that my minimal repro shows breaking on the same comment lines (phantom rows → `integer expression expected` noise / false FAILs). Something in the real file differs from the repro — re-derive against the actual script (suspect: an IFS narrowing or a comment-filter step not yet located) before trusting or changing it. Do NOT "fix" the serial script until that repro explains the clean bmo run.

Floors-read receipt (bmo, quiet, `--test-threads=2`, ~48 min/row): rows 1–6 all GREEN — default 1979≥1487 · cplm_cp_head 2315≥2252 · train_drives 1985≥1672 · laprop+ciacot 2135≥1698 · remax_ppo 2065≥1619 · opsd_bounded_target 2030≥1702 (job `01a2610c`). Rows 7–20 still unread — blocked on the parser fix, then re-queue the parallel read.

Also landed this lane: riir-train AGENTS.md doc-sync hunk (20-row ROWS block is the counter, never prose) — rode sibling commit `0601bc5e9` (shared-worktree race, disclosed there).

## Traceability

- Wake: `01a25fc9-e3f0` (armed 11:49Z, fired 02:18Z — consumed, no re-arm pending).
- bmo: row-6 completion `fbcdbd6b` DONE exit 0 · full parallel read `1a294fb0` FAILED exit 2 (parser bug, above).
- Disk at last check: 83G avail (fleet load; tripwire assessment recorded, nothing approved-deletable beyond the mirrors above).

## Suggested next actions

- Verify (c) lease lines in `seal-sprints` (from a workspace that can read it — m3/amo shell outside zed roots, or the boss sweep), then run the teardown procedure and report the df delta.
- Commit the one-line comment-skip fix to `riir-train/scripts/test_gate_parallel.sh` + settle the serial-script open question, then re-queue the full 20-row parallel read on bmo (`--est 5h --timeout 8h`, notify `zed-c64a8474@amo`).
