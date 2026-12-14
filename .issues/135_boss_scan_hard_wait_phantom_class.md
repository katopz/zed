# 135 — boss open-work scan counts BLOCKED/GATED/DORMANT records as claimable (the hard-wait phantom class)

**Status:** OPEN — filed 2026-12-15T00:1xZ (zed-9e2b8908@amo, the i281-idle→wake→stop-rejected chain). Root-cause fix in flight beside this filing.

## Symptom

The 12-14T19:35Z fleet-cache read `riir-train 160` unclaimed-actionable (seal-sprints 22, riir-infer 10, riir-ai 9 …). Source derivation on riir-train: 66 issue files, 54 unclaimed, 129 raw `- [ ]` in unclaimed files — but the top contributors' status lines are all hard external waits no lane can pull by working the repo:

- i669 `Status: BLOCKED — needs a 4090 window`
- i686 `Status: TRIGGER-GATED — DORMANT until a persona/SFT-serving consumer is wired`
- i586 Phase 1 `DEFERRED by owner call` (this one the PARKED class already covers once the lead tokenizes right)
- i737 route = "inside Plan 388's compute window when it opens (388 BLOCKED pending 4090-h)"
- i665 Lane 2 CLOSED NEGATIVE, T6/T7 owner-gated/contingent

With the 4090 dark since 12-13 evening (owner-lane recovery), ~84 riir-train files alone carry BLOCKED/GATED/DORMANT status lines. Each boss tick (or each housekeeping lane the boss fires) re-derives "unclaimed = claimable", claims one, discovers the gate, writes "gate stands", and the count never moves. That phantom count is also what rejected this lane's `<stop>` twice (the remaining-work list looks open).

## Root cause

`watch.rs` `open_item` (the boss scanner, the fleet-cache counter and the queue-incident detector all consume it) skips DONE/CLOSED/COMPLETE/SUPERSEDED/OBSOLETE/WONTFIX (i123) and lead-token PARKED/INTEL/DEFERRED — but a BLOCKED/GATED/DORMANT **lead** falls through and counts as open work. The OPEN-wins-over-later-tokens law (i123) is correct and kept: "Status: OPEN — T3 waits on the dark 4090" stays actionable.

## Fix

Same shape as the i123 legs: `HARD_WAIT = ["BLOCKED", "GATED", "DORMANT"]`, position-gated like the finished words (any of the first 4 tokens, suppressed entirely when the lead token is OPEN). The compound form `TRIGGER-GATED` tokenizes as TRIGGER + GATED, so the GATED leg reads it; `DORMANT` covers the "Status: X — DORMANT until…" phrasing mid-line.

## Acceptance

- [x] `open_item` HARD_WAIT leg lands position-gated with the OPEN-lead exception (`crates/agent_mail/src/watch.rs`)
- [x] `backlog_skips_done_and_claimed_items` carries the BLOCKED / TRIGGER-GATED / owner-DEFERRED skip legs + the "OPEN beats later blocked word" negative (`crates/agent_mail/src/watch/tests.rs`)
- [x] `cargo test -p agent_mail --lib` green (310 passed), `cargo clippy -p agent_mail` clean
- [x] Deployed: commit `d89adfd498` pushed; the release binary rebuilt in `CARGO_TARGET_DIR=/tmp/i128-fix` and installed to `/Users/katopz/.cargo/bin/agent-mail` (the zed workspace `target/release/agent-mail` was a 12-14 morning build — cargo run does not refresh it — so the install path is `cargo build --release -p agent_mail` + explicit `cp`); first fresh full-fleet scan: **riir-train 160 → 113, fleet total 236 → 188** (the launchd watch tick is `--once` per 60 s; the cache write lives in full-fleet `rig status` — `rig status <name>` skips it)
- [ ] Residual (advisory, non-blocking): the remaining 188 carry genuinely-open leads (the riir-train 113 include stale `**Claimed:** stubs with unparseable epochs — the lease-grace read treats them as expired, not live — plus true OPEN files); their per-file adjudication is each repo's own lane, same as pre-i135
