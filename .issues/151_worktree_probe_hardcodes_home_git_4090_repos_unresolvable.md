# 151 — worktree submit probe hardcodes `$HOME/git` as the rig's repos root: every `--worktree`/`--mirror` job refuses at submit on rigs whose clones live elsewhere (4090: `E:\git`)

**Status:** OPEN — filed 2026-12-23 (zed-c57e3468@amo). Workaround applied on 4090 (additive, reversible): NTFS junctions `C:\Users\katop\git\{zed,katgpt-rs,riir-infer}` → `E:\git\...`. The real `C:\Users\katop\git` holds 4 unrelated user items, so the root itself was NOT aliased. Related: 149 (worktree isolation), the 4090 CLI swaps (i144, i150 job 4ff530e8).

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

- [ ] Add per-rig `git_root` to the rigs.json schema + probe plumbing + a test fixture whose rig root differs from `$HOME/git`.
- [ ] Remove the 4090 junctions once the knob ships — `cmd /c rmdir C:\Users\katop\git\zed` per junction (rmdir removes only the junction; never a recursive delete through one).
- [ ] Re-verify: `rig run 4090 --worktree zed@<sha> -- ...` resolves with `git_root` configured and the junctions gone.
