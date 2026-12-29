# Issue 160 — the mirror sibling check is one level deep: a transitive path dep fails the job at cargo time, after staging (and after a passed preflight)

**Status:** OPEN — filed 2026-12-30 (zed-b9a44be4@m3) from a measured 5-attempt rig-run failure chain (seal-sprints plan 551's soul_arming G2 cell, jobs `01a2c374` / `01a2c386-42b0` / `01a2c386-993d` / `01a2c388-3f94` / `01a2c389-9640` on bmo). The check's own doc comment names the limit; this issue records the wild cost and the bounded remedy.
**Claimed:** zed-b9a44be4@m3, 1798577818, expires 2026-12-31T21:00Z

## The gap

`mirror::undeclared_path_dep` (src/mirror.rs:361) scans ONLY the primary's manifest, plain-text, std-only — the doc comment is explicit: *"a sibling's own manifest (transitive path deps) is not seen."* `ensure_isolated` (src/jobs/worktree.rs:243) calls it once on the primary. The declared siblings' OWN out-of-repo path deps are never scanned.

Measured consequence (riir-ai as primary, the workspace that consumes the fleet):

1. `riir-infer` undeclared → caught at SETUP (worktree rolled back) — the check works at its one level.
2. cwd fix applied, mirrors `katgpt-rs`+`riir-infer` declared → preflight **PASSED** (the load gate consumed its verdict) → cargo died: `failed to read …/riir-neuron-db/Cargo.toml` — a transitive sibling (riir-engine → ndb) reached only through the workspace's member manifests. Mirror staging + a rig-lane preflight were both spent before the failure surfaced.
3. 8-mirror set (my root-manifest enumeration) → preflight honestly REFUSED on load (G4-only fallback ran, correctly) → cargo died: `no matching package named riir-kat … required by riir-dapps` — ANOTHER transitive sibling (riir-dapps → riir-kat), one level deeper still.
4. The true closure took a recursive manifest walk: **11 repos** for riir-ai (katgpt-rs, riir-auth, riir-chain, riir-dapps, riir-grams, riir-infer, riir-kat, riir-llm, riir-neuron-db, riir-shader, riir-train) — well over the 8-mirror default, needing `--allow-big-mirror`. Nothing in the submit surface tells the caller this.

The late failure costs the most exactly where it hurts: the preflight verdict is burned (a refused-load window can't be re-used for the G2 number), the mirror staging ran, and the caller learns the real closure only from cargo's error, one repo per retry.

## The bounded remedy (fits the std-only design)

At submit (or setup), walk ONE plain-text manifest per already-declared sibling — the same `path_entries` scan, no TOML crate, bounded by the declared set:

- Collect each declared sibling's out-of-repo path dep names (the `PathDep::Sibling` / `PathDep::Outside` classes over the sibling's own manifest).
- Any name that is neither the primary nor a declared sibling is a MISSING MIRROR: refuse at submit with the FULL accumulated closure named in one error ("missing mirrors: riir-neuron-db, riir-kat, …"), not one per retry.
- Recursion terminates at the declared set's fixed point (measured: 2 levels for the whole fleet workspace — riir-dapps → riir-kat, and riir-kat's deps were already declared).
- Optional same-commit convenience: `--mirror auto` stages every closure repo at its local `origin/develop` tip (the caller discloses the pins in the record; the sha discipline stays — auto is an explicit opt-in, never the default).

Fixture shape: the existing `mirror_repo_fixture` gains a two-level chain (primary → declared sibling → undeclared grand-sibling); the refusal must fire at SUBMIT with both names, before any worktree is added.

## Why file not fix

agent-mail is fleet infra with live callers on every rig; the fix touches the submit path every job flows through. Filing first per the boundary law; the remedy above is scoped enough for one lane to pick up with its own gate run.
