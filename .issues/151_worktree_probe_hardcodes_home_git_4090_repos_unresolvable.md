# 151 — worktree submit probe hardcodes `$HOME/git` as the rig's repos root: every `--worktree`/`--mirror` job refuses at submit on rigs whose clones live elsewhere (4090: `E:\git`)

**Status:** FIX LANDED (this commit) — per-rig `git_root` in rigs.json drives both the submit probe and the runner's worktree root search; `$HOME/git` stays the default. Claimed and implemented by zed-c57e3468@amo after the route mail went unanswered (zed-e9's agent_mail lane had cleared).
**Claimed:** zed-c57e3468@amo

## The bug

`crates/agent_mail/src/mirror.rs`:

```rust
/// Where a rig keeps its clones — the root the resolvability probe asks about
/// on the target box (its `$HOME`, not this one's).
pub const REMOTE_GIT_ROOT: &str = "$HOME/git";
```

`Mailroom::ensure_worktree_resolvable` probes `$HOME/git/<repo>` on the target rig (POSIX and PowerShell variants both build the path from this constant). The macs keep clones in `~/git`, so every rig so far resolved by luck. The 4090 keeps its clones in `E:\git` (`$HOME` = `C:\Users\katop`, and `C:\Users\katop\git` exists but holds only unrelated user files) — so ANY worktree/mirror submit refuses:

```
agent-mail: not queued: rig 4090 cannot resolve zed@b5c1cdf7cf (repo or sha missing)
```

Observed 2026-12-23 for `zed@b5c1cdf7cf`, `riir-infer@7f30c194…`, `katgpt-rs@fdcc70cca` — all three repos/shas exist on `E:\git` (`git cat-file -e` succeeded for each through the junctions). Consequence: **no `--worktree` job has ever been able to run on the 4090** — the i149 full-id isolation and the whole mirror machinery were unproven there. First pair queued after the workaround: `01a2a22d-fa1d` / `01a2a22e-0e26` (`zed@b5c1cdf7cf`, trivial command).

## Fix direction

Per-rig repos root in `~/.agent-mail/rigs.json` (e.g. `"git_root": "E:\\git"`), plumbed through `ensure_worktree_resolvable` / `probe_resolvable_with` instead of the constant; fall back to `$HOME/git` when unset. `rig sync` already carries `--root PATH` — mirror that shape for the probe (and check `rig branch-check`'s default root for the same `$HOME/git` assumption).

## Rollout

- [x] Per-rig `git_root` added to the `Rig` record (optional, absent decodes `None` → `$HOME/git`), plumbed through `probe_resolvable_with` (target rig's record overrides the fallback) and `prepare_worktree` (the runner's own record is prepended to the root search path). The 4090-only `E:/git` literal in `prepare_worktree` is replaced by the knob. Tests: `a_rig_git_root_drives_the_probe_and_the_worktree_search` (probe resolves + mirror root lands under the configured root); all 388 crate tests green; clippy clean.
- [x] Deployed 2026-12-23: 4090 config set (`git_root: "E:/git"` on its own record, UTF-8 no BOM) **before** the binary swap; job 01a2a23a-2804 synced zed to f1044824e5, rebuilt (1m49s), installed via the rename-then-copy dance (`.prev-i151.exe`), and removed all three junctions (`Test-Path` → False). amo: config + new binary swapped (`.prev-i151`). bmo: config set, binary DEFERRED — no zed clone exists there (~/git has no `zed`); its old binary ignores the unknown field harmlessly, and it only matters if bmo starts submitting `--worktree` jobs to the 4090 (clean submit-time refusal until then). m3: DEFERRED — ssh port 22 unreachable this session.
- [x] Junctions removed on the 4090 (`cmd /c rmdir` per junction; nothing recursive through a link).
- [x] Re-verified: job 01a2a244-1467 (`rig run 4090 --worktree zed@f1044824e5 -- git rev-parse HEAD`, submitted from amo's new binary) — submit probe resolved via the configured `git_root` with no junctions, worktree landed at `E:/git\zed-job-01a2a244-…` (repo `E:/git\zed`), sentinel pinned f1044824e5, exit 0.
