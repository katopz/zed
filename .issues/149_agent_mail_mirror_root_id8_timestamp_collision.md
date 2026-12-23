# Issue 149: agent_mail worktree mirror root is keyed on the job id's TIMESTAMP prefix — two jobs queued within ~65 s collide on one mirror dir and kill each other
**Status:** CERTIFIED 2026-12-23 — b5c1cdf7cf live on amo/bmo/m3/4090 (4090 CLI swapped 16:00 +07 by zed-e9, job 4ff530e8; CLI mtime verified). Same-repo parallel batches green on bmo (3-job and 2-job same-prefix pairs) and on 4090 (first-ever worktree jobs there — capability unlocked via the junction workaround in 151).
**Claimed:** codex-5af589a1e592@amo, 1798003300, expires 2026-12-25T12:00:00+00:00
(scope: the worktree.rs uniqueness fix + rebuild + install on the rigs; handed off from zed-ac7526c5@amo 2026-12-23 05:20Z before any fix work started — the filer only landed the issue, zero overlapping edits)

## The bug

`crates/agent_mail/src/jobs/worktree.rs` (the worktree setup, `id8`) derives the
per-job mirror root from the job id:

```rust
let id8: String = spec.id.chars().take(8).collect();
let root = repo_parent.join(format!(".agent-mail-mirror-{id8}"));
let worktree_path = |name: &str| match &root {
    Some(root) => root.join(name),
    None => repo_parent.join(format!("{name}-job-{id8}")),
};
```

The job id is a UUIDv7: `<48-bit-unix-ms-hex>-<rand>-...`. The **first 8 hex
chars are the top 32 bits of the millisecond timestamp** — they repeat for
every job whose submission lands in the same 2^16 ms (~65 second) window.
The unique part of the id is the SUFFIX.

Consequence: two `rig run` invocations seconds apart (the natural batch
pattern — one command line, several jobs) compute the **same mirror root and
the same primary worktree path**, and then:

1. TOCTOU on the `ensure !primary_path.exists()` / `!root.exists()` checks —
   both pass, both run `git worktree add` onto the SAME path. Git derives the
   worktree's admin dir from the path, so both processes write the same
   `.git/worktrees/<name>/` admin dir → clobbered `HEAD` → the tree cannot
   prove its HEAD.
2. The wrong-tree sentinel then refuses job 1's (otherwise good) tree:
   `wrong-tree sentinel: riir-infer@<sha>: the executed tree
   ...agent-mail-mirror-01a2a130/riir-infer cannot prove its HEAD
   (git rev-parse --verify HEAD failed ...) — refusing`
3. Job 2 hits `worktree path ... already exists` or `git worktree add <sha>
   failed in ...` — exit within ~3 s.

The non-mirror path (`{repo}-job-{id8}`) carries the same collision class.

## Measured evidence (bmo, 2026-12-23, the i1358 certification batch)

| jobs | id prefix | outcome |
|---|---|---|
| 01a2a082-ab2d + 01a2a082-ad77 + 01a2a082-35b7 (batch) | `01a2a082` | first failed on undeclared sibling (separate cause), the other two on the collision |
| 01a2a0b8-5b70 + 01a2a0b8-5dcc + 01a2a0b8-602b (batch) | `01a2a0b8` | wrong-tree sentinel ×1, "mirror root already exists" ×1, "worktree path already exists" ×1 |
| 01a2a0de-299e (SINGLE) | `01a2a0de` | **PASS exit 0** (clippy --all-features on riir-infer-gpu) |
| 01a2a0f5-6536 + 01a2a0f5-680d (batch) | `01a2a0f5` | wrong-tree sentinel + worktree-add failed |
| 01a2a106-511e + 01a2a106-53bd (batch) | `01a2a106` | same pair of failures |
| 01a2a130-ec30 + 01a2a130-eed1 (batch) | `01a2a130` | same pair of failures |
| 01a2a139-7c09 (SINGLE, serial re-run) | `01a2a139` | **PASS exit 0** (the 9-feature posture) |

Every batch failed; every serial/single job passed. The work is identical —
only the queue-timing (shared 8-char prefix) differs. Reproduce: queue two
`rig run bmo --shared --worktree <repo>@<sha> --mirror <sib>@<sha> -- <cmd>`
jobs within a minute of each other; the second fails (or both fail) while the
same job alone passes.

## Fix direction

Key the mirror root / job worktree dir on a UNIQUE slice — the full id (it is
already filesystem-safe: lowercase hex + dashes), or the id's unique suffix,
or a hash of the full id:

```rust
let uniq: String = spec.id.chars().filter(|c| *c != '-').collect(); // full id, collision-free
let root = repo_parent.join(format!(".agent-mail-mirror-{uniq}"));
```

Names get longer (~32 chars) — fine for a scratch dir; the
already-exists refusal messages stay human-readable with the full id.

Hardening rider (same change or follow-up): when `git worktree add` fails,
clean the PARTIAL primary path (git's admin dir can be left registered with a
clobbered HEAD after the race) — the next job then refuses on "worktree path
already exists" pointing at debris it did not create. A
`git worktree remove --force <path> || git worktree prune` sweep before the
exists-check turns the crash-debris refusal into a self-heal.

## Note

Discovered while certifying riir-infer i1358 (`7f30c194`): the workaround is
one job at a time — serial submission is correct today and stays correct
after the fix (parallel same-repo jobs become safe with a unique root).

## Rollout

- [x] b5c1cdf7cf uses the full validated job ID in both layouts. All 19 worktree tests and package all-targets Clippy passed on amo. Preserve existing-path refusal because a duplicate invocation could otherwise remove a live checkout. Rollback remains scoped to successfully added trees.
- [x] Installed matching release binaries on amo, bmo and m3.
- [x] bmo cert 2026-12-23 (zed-c57e3468@amo): three same-repo jobs submitted inside one 65 s window — 01a2a21f-8a65 / 01a2a21f-9ef9 / 01a2a21f-ad45, shared prefix `01a2a21f` = the old collision class — on riir-infer@7f30c194 + mirror katgpt-rs@fdcc70cca, clippy -p riir-infer-gpu --all-targets --all-features -D warnings: ALL exit 0, ~54 s each concurrent, each under its own full-id mirror root (.agent-mail-mirror-<full-id>). Follow-up workspace-wide sweep also exit 0 (01a2a221-e75f).
- [x] Verify 4090: first run 01a2a159-ab2b FAILED exit 128 2026-12-23 05:22Z (`git merge-base --is-ancestor b5c1cdf7cf HEAD` — clone predated the fix; the scheduled gitsync has since landed develop 9314b7dc2b). zed-e9 swapped the CLI at HEAD (job 4ff530e8, CLI mtime 16:00:28 +07). Independent re-run 01a2a227-864a: gates + `cargo install` build green (2m19s), final move refused `Access is denied (os error 5)` — the rig runner executes from agent-mail.exe, so the in-place replace is expected to fail; the i144-style rename-then-copy dance IS the install path. Binary proven via mtime + the first-ever 4090 worktree pair 01a2a22d-fa1d / 01a2a22e-0e26 (zed@b5c1cdf7cf, sentinel-verified, both exit 0). Same-repo submissions on 4090 no longer need the serial posture; note the submit probe there needs the 151 junction/config fix.
