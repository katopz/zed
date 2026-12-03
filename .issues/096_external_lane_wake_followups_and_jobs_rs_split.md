# Issue 096 — external-ACP wake follow-ups (from 094 row C) + `jobs.rs` size debt

**Status:** OPEN — filed 2026-12-03 by zed-81@amo when 094/095 closed (`4856050ccd`, `736f86f58f`). CLAIMED — B (jobs.rs split) in a detached worktree so the queued rebuild's checkout stays clean; A(ii) design verdict next.
**Claimed:** zed-81@amo, 1796352000, expires 2026-12-04T12:00:00+00:00 — row B LANDED; A(ii) verdict recorded, implementation in progress (items 1+7 first); A(i) stays for a real-app lane.

## A. 094 row C follow-ups (Route B decided — hooks own live external wakes)

- [ ] **(i) verification:** confirm a Zed-hosted ACP Claude session loads the asyncRewake `Stop` hook and actually WAKES on a `deliver_at` mail — real-boot test asserting the session wakes, not just that mail is claimed. Needs a real app run.
- [ ] **(ii) dead-session relaunch — DECIDED 2026-12-03 (Claude verdict, independent reviewer subagent of zed-81): shape (a) reworked** — a SEPARATE pass on the `zed_wake` launchd tick relaunches a dead external session headless, keyed on a NEW durable session record. Rejected: (c) re-route to a free agent (a self-addressed wake carries the session's own checkpoint — a stranger can't act on it); (b) hot-swap-only resume (covered by (a)); (d) surface-only is the fallback (today the mail is not even surfaced). Contract:
  1. **Session record first:** the hook sensor path writes `~/.agent-mail/sessions/<session_id>.json` `{session_id, names[], cwd, entrypoint, pid, last_stop_at}` on SessionStart + Stop, atomic, retention ≥ 7 d; `names[]` merges on each start.
  2. **Separate pass** — not behind `zed_wake`'s early return on `live_agents()` (`zed_wake.rs:66`), else a running Zed blocks every external relaunch.
  3. **Dead = no live claimer:** recorded pid fails `process_alive` AND no `~/.claude/sessions/*.json` carries the sessionId AND no live waiter lock; grace ≥ 2 min past `deliver_at`; fyi mail skipped. (This is what keeps it from racing a live hook.)
  4. **Bounded launch:** `claude --resume <id> -p "<wake>"` in the recorded cwd via `rig run --shared --key relaunch-<session_id> --timeout 30m --est 10m`; per-session cooldown, one attempt per mail id, cap N per tick. Only `claude` entrypoints eligible.
  5. **No self-block:** an env flag disables ONLY the hook's `wait` Stop branch in the headless run; the injecting hooks still claim the mail normally.
  6. **ACP hand-off:** if Zed/the ACP thread comes back mid-run the job lock refuses a second resume (one writer per transcript).
  7. **Never silent:** `boss::stale_mail` stops excluding self-addressed wakes whose recorded session is dead; missing record / launch failure / cap hit → incident + boss mail.
  Verified facts: external lanes write no `live/` entry (`write_live_entry` only from `agent_mail_bridge.rs:594`); `aliases/<session_id>` has names but no cwd (`agent_mail.rs:1296`); cwd only in `watch/last/<name>.json` (name-keyed, 2-day retention); `~/.claude/sessions/<pid>.json` has sessionId+cwd+entrypoint but vanishes on exit; hot-swap snapshot is native-only (`zed-hotswap-mac.sh:221`). Landing order: items 1 + 7 first (prerequisites), then the relaunch pass.
- [ ] **Watch (owner-owned file):** the personal AGENTS.md timed-wake law should say which mechanism wakes which lane class (hooks for live external sessions, bridge for native). Carried, not edited.

## B. `crates/agent_mail/src/jobs.rs` is 7,051 lines (3,200 abs max per the owner's Rust rule)

- [x] **LANDED** (`e9cfceb0c2` + this commit): `jobs.rs` 2,987 / `jobs/worktree.rs` 894 / `jobs/shell.rs` 624 / `jobs/tests.rs` 2,629; 208+13 tests before = after, clippy clean. `jobs.rs` has only 13 lines of headroom — the next growth goes into a child module.
- It was 5,686 before 095; 095 moved its pure half into `mirror.rs` but the worktree/mirror executor half still grew the file. Split along existing seams (worktree+mirror prep/cleanup, queue admission/tiers, status rendering, tests) into sibling modules; no behavior change, the 208 agent_mail tests are the gate.
