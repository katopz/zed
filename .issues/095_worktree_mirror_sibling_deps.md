# Issue 095 — `--mirror repo@sha` sibling pairs: per-job mirror root so path deps AND `cd <repo>` resolve inside the mirror

**Status:** OPEN — filed 2026-12-03 by zed-38fc5058@amo as the disposition of 093's third bullet ("decide or file forward"). **DECIDED 2026-12-03 (Claude verdict AGREE round 1, session `1c1f6574`, claude_code+advisor): shape (b) — fully-declared `--mirror repo@sha` pairs** — with the verdict's blocking-point condition: the mirror must change the LAYOUT, not just add worktrees.
**Claimed:** zed-38fc5058@amo, 1796448000, expires 2026-12-07T12:00:00+00:00 — implementation per the recorded conditions below.

Prerequisite: 087 LANDED (`644ddcb2aa`) — non-mirror job worktrees sit beside the source repo so `../<sibling>` resolves to the real sibling checkouts; the mirror is the isolated exception.

## The verdict's conditions (implementation contract)

1. **Layout is the blocking point:** a NON-mirror job keeps the 087 beside-repo layout (`<repo parent>/<repo>-job-<id8>`). A MIRRORED job puts every worktree — primary AND siblings — under ONE per-job root as `<root>/<repo>`, so `../lib` resolves INSIDE the mirror and the mirror shape `cd <repo>` works from the root. Never mix: with `--mirror`, the primary moves into the root too.
2. **An undeclared sibling must fail hard** at build time, not fall through to the live checkout — else isolation is a lie again.
3. **Extend `ensure_worktree_resolvable` (`jobs.rs` ~2291) to a list**; it interpolates `repo`/`sha` into a shell string and does NOT validate `sha` today (unlike `prepare_worktree_under`) — apply the same name + revision validation to every sibling and QUOTE the interpolations. One bounded SSH probe for the whole list, not N probes.
4. Reject: duplicate siblings, the primary appearing in the sibling list, `--mirror` without `--worktree`; cap the sibling count at 8 unless `--allow-big-mirror`.
5. **Rollback:** if any sibling worktree add fails, remove the already-added ones; teardown on end/cancel/poison removes all mirror worktrees AND the per-job root (count it in the cleanup line).
6. **The mirror set joins the `--key` job identity** — two jobs with different sibling shas never share a dedup run.
7. Rig-local clones only; never ship source to bmo (owner hard rule).
8. **Tests:** a path-dep fixture — the mirrored sibling is picked up from the mirror root AND an undeclared sibling ERRORS instead of resolving to the live checkout; rollback on partial failure; identity/validation arms; the non-mirror 087 layout stays byte-identical.
9. Leave shape (a) (execute-time `cargo metadata` resolution) as later sugar if ad-hoc lanes ask — NOT this landing.

## Constraints

- Std-only CLI; every sibling validated at SUBMIT on the target rig (shape (b): each `name@sha` probed like the primary — one bounded SSH probe for the whole list).
- Cleanup contract as 087, extended: all mirror worktrees + the per-job root removed on end incl. failure/cancel/poison; clashing names refuse.
- Cost discipline: mirror siblings are checkout-sized; cap 8 unless `--allow-big-mirror`; the `--est` guidance notes the extra disk.
- Never resolve a sibling to a dirty/off-lineage checkout silently — report and refuse.
- Cargo.lock semantics: shape (b) forces explicit sibling SHAs, which is exactly why it is the GOAT for gates (no lock drift by construction).

## Tests (from the verdict's contract)

- Two-repo fixture (app path-deps ../lib): `--worktree app@sha --mirror lib@sha2` puts BOTH under a per-job root (`<root>/app`, `<root>/lib`); `cd app` and `../lib` both resolve from inside the mirror; the job cwd is the per-job root per the mirror contract (093's shape question resolved for mirror jobs).
- An undeclared sibling (fixture with a second path dep NOT in `--mirror`) errors at build instead of resolving to the live checkout.
- A dirty/unresolvable sibling refuses at submit naming it; duplicate siblings, the primary in the sibling list, and `--mirror` without `--worktree` all refuse; the 8-cap arms.
- Rollback: a failing sibling add removes the already-added ones; teardown removes everything incl. the root (success + failure path).
- The mirror set joins the `--key` identity (same key + different mirror shas = distinct runs).
- The non-mirror 087 layout is byte-identical (no mirror unless the flag says so).

Related: 087 (placement, landed `644ddcb2aa`), 093 (cwd contract disclosure, landed same commit), 088 (job identity/`--key` semantics).
