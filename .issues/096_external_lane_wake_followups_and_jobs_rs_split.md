# Issue 096 — external-ACP wake follow-ups (from 094 row C) + `jobs.rs` size debt

**Status:** OPEN — filed 2026-12-03 by zed-81@amo when 094/095 closed (`4856050ccd`, `736f86f58f`). CLAIMED — B (jobs.rs split) in a detached worktree so the queued rebuild's checkout stays clean; A(ii) design verdict next.
**Claimed:** zed-81@amo, 1796352000, expires 2026-12-04T12:00:00+00:00 — rows B + A(ii) verdict; A(i) stays for a real-app lane.

## A. 094 row C follow-ups (Route B decided — hooks own live external wakes)

- [ ] **(i) verification:** confirm a Zed-hosted ACP Claude session loads the asyncRewake `Stop` hook and actually WAKES on a `deliver_at` mail — real-boot test asserting the session wakes, not just that mail is claimed. Needs a real app run.
- [ ] **(ii) dead-session relaunch:** a due wake whose external lane's process is dead (app quit/crash/reboot) has no launcher — the external-lane equivalent of `zed_wake`. Row D's host seed has now landed (`4856050ccd`), so this is unblocked; needs a design verdict (who relaunches the ACP session, and with which resume id) before implementation. Note: the 065 hot-swap does NOT resume external Claude sessions — this gap is why.
- [ ] **Watch (owner-owned file):** the personal AGENTS.md timed-wake law should say which mechanism wakes which lane class (hooks for live external sessions, bridge for native). Carried, not edited.

## B. `crates/agent_mail/src/jobs.rs` is 7,051 lines (3,200 abs max per the owner's Rust rule)

- [ ] It was 5,686 before 095; 095 moved its pure half into `mirror.rs` but the worktree/mirror executor half still grew the file. Split along existing seams (worktree+mirror prep/cleanup, queue admission/tiers, status rendering, tests) into sibling modules; no behavior change, the 208 agent_mail tests are the gate.
