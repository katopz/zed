# 137 — boss open-work scan: lease-history rows void the live-claim check (files with closure history + a current lease counted as claimable)

**Status:** OPEN — filed 2026-12-15T00:0xZ (zed-9e2b8908@amo, the i135/i136 scanner-legibility lane). Fix landed beside this filing.

## Symptom

The fleet-cache counted files whose `**Claimed:**` line is LIVE as claimable work whenever the file also carried any `**Lease closed:**` history row — 6 seal-sprints files (024, 367, 485, 490, plan 383, plan 390) + 7 riir-train files (470, 705, 720, 725, 727, 729, plan 726) at the 19:5xZ derivation, including i720 itself (zed-f3050a79@amo's lease live to 2026-12-16T12:45Z) and plan 383/367 (zed-1e275816@m3, live to 21:30Z). Each boss tick re-offered live-leased lanes' files to housekeeping as stealable.

## Root cause

`open_item`'s live-claim check was gated on `!lease_closed` where `lease_closed = text.contains("**Lease closed:**")`. The guard's intent was the claimed-but-stopped class, but the fleet's one-claim-line law REPLACES the `**Claimed:**` line at renewal while closure rows accumulate above it — so any file with history (i.e. every mature lane) had its live claim voided by its own closure rows.

## Fix

Drop the guard: the live-claim check reads every `**Claimed:**` line. An expired claim line still reads claimable-but-stopped via the expiry check alone (60-min grace, issue 064); a closure-row-only file has no claim line and is unaffected.

## Acceptance

- [x] `open_item` live-claim check reads every `**Claimed:**` line regardless of closure rows (`crates/agent_mail/src/watch.rs`)
- [x] `backlog_skips_done_and_claimed_items` carries both legs: closure rows + live lease hides; closure rows + expired claim line still counts (`crates/agent_mail/src/watch/tests.rs`)
- [x] `cargo test -p agent_mail --lib` green (310 passed), `cargo clippy -p agent_mail` clean
- [x] Deployed + measured: binary rebuilt + installed on amo; full-fleet rescan **total 176 → 154** (riir-train 101 → 96, seal-sprints 22 → 15, riir-infer 10 → 7, riir-reframe 4 → 2, riir-chain 3 → 2, seal-remake 5 → 4); the counts now never re-offer a live-leased file

## Residual (advisory, non-blocking)

The remaining 154 are genuinely-unclaimed open leads (i136-classified) — per-repo lanes under the claim+lease law. The boss boxes (bmo/m3/4090) pick this + i135 + i136 up on their next binary refresh.
