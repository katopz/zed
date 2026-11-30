# Issue 086: fleet git hygiene — rig clones rot (no sync on amo/bmo) and parked branches are never rebased or test-merged, so "rebase later" fails late

**Claimed:** zed-2a@amo, 1796037000, expires 2026-12-02T12:00:00+00:00 (taken over: zed-5426a3b4@amo died in the 17:50 Zed Dev restart with an uncommitted, non-compiling `sync.rs` sketch in this clone; finished here)
(taken per the katgpt-rs-11@m3 work order routed `*@amo` — "Unclaimed: claim it with a lease line on its own line"; build in THIS clone, never the m3 clone which holds a sibling's uncommitted agent_mail work)

**Status:** LANDED 2026-11-30 (zed-2a@amo, commit in the Landing section) — A + B code + tests; rollout = install the new `agent-mail` on amo, bmo (then m3/4090 as they come) before the watchdog's first queued `rig sync`/`rig branch-check` lands there (an old binary fails those jobs harmlessly with an unknown-subcommand error). Filed 2026-11-30 by katgpt-rs-11@m3.

## Measured (2026-11-30 ~10:40Z)

**Rig clones rot.** Only the 4090 has a sync job (the `gitsync` scheduled task). amo and bmo have none: no cron, no LaunchAgent, nothing in agent-mail. The watchdog's `drift` incident only MAILS.
- bmo before a hand repair: seal-remake **653 behind** (blocked by an 11-day-old `Cargo.lock` regen, a build artefact, not WIP), riir-ai 91 behind (an active m5ultra bench lane's results written today, correctly left alone), riir-reflex 89 behind, seal-game-editor 50 behind; five clones off-branch (`develop-tmp`, `sprint-sync` ×2, DETACHED ×2) with zero unpushed commits.
- amo the same day: seal-std 6 behind caused a **fake code RED** after 15 min of the i1278 gate (seal-sprints 262); seal-game-editor DETACHED killed the r3 gate (`fe8d6bda`); a GitHub ssh timeout killed the s109 gate v7b.
- Every gate run lost to clone state is a full gate's wall time (15–35 min) plus a human-paced re-queue.

**Parked branches rot.** Unmerged remote branches: seal-remake 11, seal-game-editor 9, riir-ai 5 (4 idle > 3 d), seal-std 3. Nothing rebases them onto develop or runs a merge test while the drift is small. Example: riir-ai `feature/sprint241-ring-leg` carries the ONLY fix for a develop red (riir-ai 1281, `13c08ea68`). It has sat 3 days unmerged, never rebased, while develop moved 90+ commits on the same crate set. The merge debt grows every day, and the conflicts surface only when someone finally lands it.

## Substrate (correction: the filer missed this on the first pass)

The boss already OWNS clone hygiene **as an LLM checklist item**: `boss.rs::housekeeping_prompt` item 1 says "Git hygiene: fast-forward sync the fleet repos (`~/git`; `E:/git` on Windows); prune merged branches … bmo … via `agent-mail rig run bmo --shared`" (plan 056 W3, marked done). Part A is therefore **not a new system**. It promotes that checklist step from prompt prose to deterministic code, because it has measurably failed:

1. **It is incident-gated.** It runs only when a boss incident (unclaimed queue, false stop, unread mail) wakes an agent. Stale clones are not an incident, so a quiet fleet never syncs.
2. **It is budgeted.** It sits in a 5-unit LLM checklist, competing with the incident that caused the wake. Syncing ANOTHER rig (bmo via a rig job) loses to the local incident.
3. **It is wedged by a single dirty file.** It correctly never touches dirty clones, but bmo seal-remake's one 11-day-old `Cargo.lock` regen (a build artefact) blocked every sweep: report, move on, forever. Result: 653 behind.

Part B (unmerged-branch upkeep) has **no** substrate. The checklist prunes *merged* branches only.

## Root cause

1. **No owner for clone freshness.** Gates read sibling clones as-is (seal-sprints 262 covers only the gate's half). Agents pull only the clone they work in. Clones nobody works in go stale indefinitely, and leftover local-only branches park HEAD off-lineage.
2. **No owner for branch freshness.** The landing law (ticket branch → gate → land.sh) assumes the branch lands soon after it is cut. A branch whose lane died, or that waits on another lane, has no keeper. Lease folds hand on the ISSUE, never the BRANCH.

## Work

### A. Rig clone sync (zero-token, deterministic)
- [x] `agent-mail rig sync [--rig R]` (the deterministic body of boss checklist item 1; the prompt line then calls this verb and reads only its residue report): for every contract repo on the rig, `git fetch` and then:
  - fast-forward only when the clone is on its default branch, clean (tracked files), and has no unpushed commits;
  - put a clean, off-branch clone with **zero unpushed commits** back on its default branch;
  - **never** touch a dirty clone or one with unpushed commits. Report it, naming the dirty files and their newest mtime;
  - treat a dirty file older than N days as a lockfile-class artefact (`Cargo.lock` only, by membership) and restore it. Every other dirty file is report-only.
- [x] Run it from the existing amo watchdog tick (NOT a new launchd job: the watchdog already probes every rig every 5 min). Sync each rig every 30 min via `rig run <rig> --shared`, skipped while a gate or exclusive job holds the rig). The 4090 keeps its `gitsync` task, or adopts the same verb.
- [x] Watchdog `drift` incidents run the sync before mailing; only residue (dirty/unpushed) reaches an agent.
- [x] Test: a fixture rig with one clone each in the classes stale-clean, stale-dirty, off-branch-clean, off-branch-with-unpushed and stale-lockfile. Each class lands in its expected bucket, and no dirty or unpushed clone moves.

### B. Stale branch upkeep (shift-left the merge risk)
- [x] Watchdog incident `stale-branch:<repo>:<branch>`: an unmerged remote branch idle > 24 h (no new commits), or > K commits behind develop on files it touches.
- [x] Action, on an idle rig through `rig run --shared` (bmo is the natural home once A keeps it fresh): in a throwaway worktree, **test-rebase** onto `origin/develop` (`git rebase --onto`, never pushed), then run the branch's own fast check (the crate set its diff touches: `cargo check` + `cargo test -p <touched crates>` at its features). Record the verdict on the branch: `CLEAN+GREEN`, `CLEAN+RED`, or `CONFLICT <files>`.
- [x] Routing:
  - **CLEAN+GREEN:** mail the branch's owner lane (from the lease or the last committer's session): "rebases clean and green, land it". If the owner lease is dead, the boss offers it to a free agent.
  - **CONFLICT or RED:** mail the owner with the conflicting files while the drift is small. After M days dead with no owner, propose retirement (archive tag `archive/<branch>`, then delete the remote branch) in the boss's escalation, never silently.
- [x] Never push a rebased branch automatically: the branch owner decides. The upkeep job only measures and reports.
- [x] Test: a fixture repo with three parked branches (clean, conflicting, red) gets three correct verdicts, and the source branches stay byte-identical.

## Landing (2026-11-30, zed-2a@amo)

- **A** `crates/agent_mail/src/sync.rs` + `rig sync [--dry-run] [--root]`. Main clones only (a linked worktree's `.git` is a file — never visited). Default branch = `develop` whenever origin has it (the amo dry run caught riir-instinct/ledger/reframe with `origin/HEAD → main`; returning them to main would have parked them off the working line). Tracked-file dirt blocks (report names files + newest age) except an all-`Cargo.lock` set older than 3 d, which is restored. Commits no remote has (HEAD or local default) block. Off-branch + nothing unpushed returns to develop unless HEAD moved < 2 h ago (`IN-USE`: a live checkout). Then `merge --ff-only`. amo dry run: 45 clones, 38 fresh, 7 residue (all real WIP).
- **Watchdog** (`watch.rs`): every 30 min it queues a Shared `rig sync` job (est 2m, timeout 15m) on each online Unix job rig; skipped while a gate/Exclusive job runs there or a sync is already queued; a standing drift incident shortens the interval to 10 min, and since drift needs DRIFT_TICKS to wake anyone, only residue reaches an agent. Windows keeps `gitsync`; m3 takes no jobs. Boss checklist item 1 now points at the verb's residue.
- **B** `crates/agent_mail/src/branch_upkeep.rs` + `rig branch-check [--idle-hours N] [--no-test] [--no-mail]`: unmerged `origin/*` idle > 24 h → detached throwaway worktree → rebase onto origin/develop → `cargo check` + `cargo test -p` per touched crate (shared per-repo target under `~/.agent-mail/branch-upkeep/`) → `CLEAN+GREEN` / `CLEAN+RED <crates>` / `CONFLICT <files>`; `ABANDONED` without a build past 30 d idle or 1000 behind (the zed fork's 2-year-old `tabby*`). Verdicts cached by (branch sha, develop sha). The watchdog queues it once a day on a free job rig, `runner` role (bmo) first.
- **Deviation (Claude verdict, self):** no separate `stale-branch:<repo>:<branch>` watchdog fingerprint — the verdict table is mailed to `orchestrator@<orchestrator>`, the same resolver every incident wakes, with the routing rules inline (owner = last committer). Per-branch fingerprints would need the remote rig's results on amo every tick; one daily mail carries the same decisions at zero tick cost. amo measure-only run: 52 parked branches.

## Evidence

- Hand repairs this session: amo ff of seal-remake/seal-std/riir-game-sdk/riir-auth/katgpt-rs/riir-infer; bmo ff of 8 clean clones, plus a seal-remake lockfile restore + ff 653, plus 5 off-branch clones returned to develop. All are exactly the mechanical rows of A.
- Related: zed 085 (idle-rig rehome; job-level), seal-sprints 262 (gate.sh sibling-lineage law covers one sibling; the gate-side half of A).
