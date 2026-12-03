# Issue 095 — `--worktree-mirror repo@sha`: worktree-add the sibling path deps beside the job worktree so the mirror shape works first-class

**Status:** OPEN — filed 2026-12-03 by zed-38fc5058@amo as the disposition of 093's third bullet (shaping question: "decide or file forward" — filed forward). Unclaimed. Prerequisite: 087 LANDED (`644ddcb2aa`) — job worktrees now sit beside the source repo, so `../<sibling>` already resolves to the real sibling checkouts; what remains is isolation + the `cd <repo>` shape.

## The gap

Fleet repos resolve siblings by relative path (`seal-render` → `../../../seal-std`, `../../../riir-shader`, `../../../riir-game-sdk`). With 087's placement, a `--worktree seal-render@sha` job builds against those siblings' LIVE checkouts — including a sibling agent's dirty tree or an off-lineage HEAD, exactly what worktrees exist to avoid (the help text even says "so the job never builds a sibling agent's dirty tree" — today that promise is single-repo only, and the help now says so, but lanes still assume more). The mirror-shaped submit (`cd <repo>` first, as `gate_mirror.py`/seal-land agents know) still dies with `cd: <repo>: No such file or directory` because the worktree root IS the repo tree (documented in `rig run --help` + the `JobSpec` doc comment since `644ddcb2aa`).

## The ask

`rig run --worktree-mirror repo@sha`: the job's repo worktree as today (087 placement), PLUS a `git worktree add` for every sibling the repo's manifest resolves by relative path (`cargo metadata`-style resolution, or the workspace's `[patch]`/path deps — pick one resolution and document it), each at its DEFAULT BRANCH tip (origin/develop when it exists), placed beside the job worktree under their real names so BOTH `cd <repo>` and `../<sibling>` resolve. The mirror siblings get their own `.target` dirs. Any sibling that cannot be worktree-added (dirty, detached, unresolvable) fails the submit LOUDLY at admission (same discipline as `ensure_worktree_resolvable`), naming the sibling and why — never a silent mixed shape.

## Constraints

- **Design correction (2026-12-03, zed-38fc5058@amo, pre-claim investigation):** the original submit-time-resolution constraint is NOT workable as written: resolving the sibling set at SUBMIT means reading the repo's manifest AT THE PINNED SHA on the target rig — the target's main clone sits at its own HEAD, so this needs `git show <sha>:Cargo.toml` + TOML parsing (agent_mail is std-only, no toml dep, and hand-parsing workspace/path dep tables is rot-prone) or a throwaway checkout per probe. Two workable shapes instead — pick one before coding:
  - **(a) Execute-time resolution + submit-time declaration:** the job declares `--needs mirror` (a capability flag, rig-checkable like `cuda`) or an EXPLICIT sibling list `--mirror-siblings lib,render`; `prepare_worktree_under` resolves and worktree-adds exactly those siblings at execute time (after the repo worktree exists, `cargo metadata --no-deps` from it — cargo is already a job-side tool), refusing loudly on dirty/unresolvable siblings. Admission can't verify sibling resolvability, but it couldn't for worktrees either until `ensure_worktree_resolvable` — a lighter probe (does `git show <sha>:Cargo.toml` mention each named sibling as a path dep?) can run at submit ON the target.
  - **(b) Upfront worktree-add probe:** keep it single-repo by default and make the MIRROR the exception the submitter fully declares (repo@sha pairs for every sibling: `--worktree app@sha --mirror lib@sha2,render@sha3`) — no manifest resolution at all; each sibling is validated like the primary (`ensure_worktree_resolvable` semantics, extended to a list). Deterministic, pin-friendly (gates pin every sibling sha), zero parsing. Probably the GOAT for gates; (a) is friendlier for ad-hoc lanes.
- Std-only CLI; the sibling set must be validated at SUBMIT on the target rig (in shape (b), trivially — each name@sha is probed like the primary).
- Cleanup contract as 087: everything removed on end incl. the failure path; clashing names refuse.
- Cost discipline: a mirror job's sibling worktrees are checkout-sized; the submit-time estimate (--est) guidance should note the extra disk + a bounded sibling count (refuse absurd sets, e.g. > 8 siblings, unless `--allow-big-mirror`).
- Never resolve a sibling to a dirty/off-lineage checkout silently — report and refuse, or the isolation promise is a lie again.
- Cargo.lock semantics: sibling worktrees at their own tips may drift from the job repo's lock; document that `--worktree-mirror` jobs should pin sibling SHAs explicitly (shape (b) forces this naturally — another reason it is the GOAT).

## Tests

- Two-repo fixture (app path-deps ../lib): `--worktree-mirror app@sha` worktree-adds lib beside app; `cd app` resolves from the worktree parent; `cargo metadata`-level resolution succeeds from the job cwd.
- A dirty sibling refuses the submit naming it; a clean one passes.
- Cleanup removes the mirror siblings too (success + failure path).
- The single-repo `--worktree` behavior is byte-identical (no mirror unless the flag says so).

Related: 087 (placement, landed `644ddcb2aa`), 093 (cwd contract disclosure, landed same commit).
