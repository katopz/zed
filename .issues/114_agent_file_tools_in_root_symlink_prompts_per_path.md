# zed issue 114 — agent file tools treat an in-root symlink as "outside the project" and re-prompt per path even after allow

**Status:** OPEN — filed 2026-12-09 from a live agent lane on this box (m3). Workflow bug, not a crash. Route: the zed fork lane / owner (upstream-able).

## What happens

In a multi-root workspace, an agent (agent panel / subagents) following a symlink that sits INSIDE a project root but resolves to a directory outside all roots gets a per-path approval wall:

- The file tool's path preview flags the path: `points outside the project (symlink)` (banner under the path field).
- Every distinct file path under the symlink fires its own Yes/No approval with a ~20 s auto-allow countdown — reading 10 files costs ~3-4 minutes of dead waiting per subagent run.
- A prior allow does not appear to cover sibling paths under the same symlink root (or if it does, it did not in this session — the user allowed and later paths still prompted).

Reproduced live (screenshot held by the filer): workspace root `/Users/kat/git/seal-remake`, symlink `/Users/kat/git/seal-remake/.wt-b1 -> ../b1-browser-seal-remake` (a git worktree beside the clone — the fleet's standard sibling-worktree batch flow), two GLM subagents reading `seal-remake/.wt-b1/crates/seal-view/src/*.rs` — every read prompted.

## Why this matters here

The sibling-worktree flow (`git worktree add ../<slug>` beside the clone, accessed through an in-root symlink so `../<sibling>` path deps keep resolving) is the standard multi-agent batch lane in this fleet (seal-sprints BATCH.md batches; fix-them skill). With the per-path approval wall, every subagent's implementation phase degrades to one approval per file — the lane observed it slow implementation to a crawl on 2026-12-09 (batch B1, sprints 353+358).

## Ask

Pick one (or a combination):

- (a) Allow-once per symlink ROOT: approving one path under an in-root symlink approves the resolved target directory for the session (mirror the terminal sandbox's per-directory grants).
- (b) An explicit allow-list of resolved target dirs (settings or the approval dialog's "always allow this directory").
- (c) Treat an in-root symlink as in-root (the path IS inside a project root; the symlink is the project's own content) with a one-time confirmation naming the resolved target.

## Environment

- Zed multi-root workspace (~25 roots under /Users/kat/git/), macOS, agent panel subagents (GLM), 2026-12-09 build of this fork.
- Terminal tools are NOT affected (git -C / cargo --manifest-path to the outside path work fine) — this is the file-tool path classifier only.
