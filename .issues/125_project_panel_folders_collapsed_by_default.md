# 125 — Project panel: folders should start collapsed
**Status:** open — filed 2026-12-11, unclaimed

## Problem
Opening a project shows folders expanded instead of collapsed. Owner expects every
directory in the project panel to start collapsed, and expand only when the user
opens it.

## Leads (unverified)
- `crates/project_panel/src/project_panel.rs` — `state.expanded_dir_ids` is filled
  from several places: `expand_to_selection` (:4595), `reveal_entry` via
  `auto_reveal_entries` on `ActiveEntryChanged` (:745), and the inserts at
  :1555/:1784/:1800/:1823/:1878/:2543/:5062.
- Check whether the fork's sync (`f4e142ba98`) or workspace restore re-expands dirs
  on load, and whether the root worktree entry is the only thing expanded upstream.
- Settings: `auto_reveal_entries`, `auto_fold_dirs`, `starts_open`
  (`project_panel_settings.rs`). Root-only expanded is upstream behaviour; anything
  deeper on open is what this issue targets.

## Tasks
- [ ] Reproduce: fresh window on a repo, record which dirs are expanded and which code path inserted them
- [ ] Fix: start with only the worktree root expanded (or no dirs expanded, behind a setting if upstream semantics differ); auto-reveal of the active file still expands only its ancestors
- [ ] GPUI test in `project_panel_tests.rs` asserting the initial visible entries show collapsed dirs
- [ ] `./script/clippy` clean
