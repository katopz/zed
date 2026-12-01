# Issue 087 — `rig run --worktree` builds in `%TEMP%`, so a repo with sibling path deps cannot build

**Status:** OPEN — filed 2026-12-01 by katgpt-rs-b1@amo; unclaimed.

`prepare_worktree` (`crates/agent_mail/src/jobs.rs`, ~L1821) adds the job's worktree at `std::env::temp_dir()/agent-mail-jobs/<id>`. Most fleet repos resolve sibling repos by relative path (`seal-render` → `../../../seal-std`, `../../../riir-shader`, `../../../riir-game-sdk`; riir-* likewise), and those paths resolve against the worktree's location — under `%TEMP%` there are no siblings. Measured 2026-12-01: 4090 job `01a230fd` (`--worktree seal-render@bec0da7`) died at manifest load: `failed to read …\Temp\agent-mail-jobs\seal-std\crates\seal-asset\Cargo.toml`. Workaround used: a job that runs `git worktree add` under `E:\git\` itself.

- [ ] Place the job worktree beside the source repo (`<repo parent>/.agent-mail-wt/<repo>-<id8>` would still break `../X`; the sibling-safe spot is `<repo parent>/<repo>-job-<id8>`), so `../<sibling>` resolves to the real sibling checkouts.
- [ ] Keep the cleanup contract (remove on end, incl. the failure path) and refuse on a name clash.
- [ ] Test: a two-repo fixture where the worktree crate path-depends on `../sibling` — builds/resolves from the job worktree.
