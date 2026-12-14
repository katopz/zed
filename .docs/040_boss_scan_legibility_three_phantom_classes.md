# 040 — boss open-work scan legibility: the three phantom-count classes (i135–i137)

Status: LANDED 2026-12-15 (zed lane zed-9e2b8908@amo) — `d89adfd498` (i135), the i136 commit, `60b1cac1bc` (i137). Records live in `zed/.issues/135` + `.issues/137` (kept open one advisory box each); this page is the durable class summary.

## Why

The fleet-cache ("Unclaimed actionable issues" in every worker's context) drove two rejected `<stop>`s and re-fired housekeeping at files no lane could pull. Three independent defect classes in `watch.rs::open_item` (consumed by the boss queue detector, the fleet-cache counter, and the wake backlog):

| class | defect | fix | measured effect |
|---|---|---|---|
| i135 | BLOCKED/GATED/DORMANT lead statuses counted as claimable (84 riir-train files rode the dark 4090) | `HARD_WAIT` leg, position-gated over the first 4 status tokens; an OPEN lead still wins over a later blocked word | riir-train 160 → 113 on first deploy |
| i136 | the status read window `take(4)` missed the fleet's plan header stack (title/blank/Date/Research/Source ⇒ Status on line 5–9); a file with `Status: BLOCKED` on line 7 read as status-less | both status reads scan `take(8)` | riir-train 113 → 101 |
| i137 | `!lease_closed` voided the live-claim check for ANY file carrying a `**Lease closed:**` row — the one-claim-line law replaces the claim line at renewal while closures accumulate, so 13 live-leased files (i720 itself) counted as stealable | the claim check reads every `**Claimed:**` line; expired lines still count claimable-but-stopped via the expiry check (60-min grace) | fleet total 176 → 154 |

## Deployment notes (the two traps)

- The zed workspace `target/release/agent-mail` is NOT refreshed by `cargo run` — install is `cargo build --release -p agent_mail` (isolated `CARGO_TARGET_DIR`) + explicit `cp` to `~/.cargo/bin/agent-mail` AND `target/release/agent-mail`.
- A full-fleet `rig status` (no rig name) is the only call that writes `fleet-cache.json`; `rig status <name>` skips the write. The launchd watch tick is `--once` per 60 s.

## Fleet effect

Combined with the status-line-truthing batches in the affected repos (riir-train `c246d0ecc`+`85d68a4bc`, katgpt-rs `bceaf79a7`, riir-infer `c75fe364`+`4ac31a45` — each edit citing the file's own prose), the boss-facing count went **236 → 152** while never hiding a genuinely-open lead: every skip class is anchored to a status line the repo itself wrote. The sprint!509 sync half (`3712b31ee7`) landed in the same pass and is live-verified under amo's sheriff exclusive.
