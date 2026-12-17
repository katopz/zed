# 144 — rig-run register-time est loss → days/1d placeholder starvation (the tier-head blocker class)

**Status:** OPEN — filed 2026-12-17 in seal-sprints as sprint!542, REFILED here same day (owner call — agent-mail is zed-owned, `crates/agent_mail`) by zed-9d148698@amo from the seal-sprints sprint!520 closing lane's r21 queue wait (the de-jam round measured it live on three jobs across two lanes + two rigs).
**Claimed:** zed-9d148698@amo, 1797475755, expires 2026-12-19T06:00:00Z

## The fault (measured 2026-12-16T20:3x–02:4xZ, amo)

Jobs that arrive at the referee WITHOUT a register-time est get bumped to days/1d placeholders by the no-est sweep. That is the documented behavior — but this week it bit three LIVE jobs whose bookings DID carry `--est`: zed-7f6ce1b5@amo's i1327 PD cells (`7e52be23` amo 4h, bmo likewise) and zed-9ea9ecf0@amo's i1335 T3 gate cell (`438cf8b3`, honest 2h, flagged days/1d). The placeholders sank them to the tier head as DAYS rows, starving every queued exclusive behind them (seal-sprints sprint!520's r21 sat #3 for hours) while the exclusive lane sat idle — the head-blocked-with-idle-lane shape.

## The remedy that worked (the runbook)

`agent-mail rig set <rig> <job> --est <honest>` re-tiers IN PLACE (no cancel/resubmit, id and notify survive); the shortest-first sort then reorders the tier immediately. Both holders confirmed their jobs were alive and re-tiered on the ping; the tier resolved 2h → 2h30m → 4h honestly. Detection: the tier panel's `no est`/placeholder flags, or a peer de-jam ping — the seal-sprints sprint!520 lane's pings caught it this time (both holders answered within minutes).

## The asks (the fix lanes)

- **(a) Why register-time est drops**: the booking carried `--est` but the referee's sweep still read no-est — find where the est is lost between `rig run --est` registration and the sweep's read (the argv parse vs the stored record), and pin it. Owner of record: the agent-mail lane (`crates/agent_mail`); the finding rides this issue until a lane claims it.
- **(b) The intake note**: a booked job landing in days/1d with a REAL est inside the hours band is a fault signature — the panel already flags no-est; the same flag should fire on the placeholder-after-booking class.
- **(c) The de-jam ping protocol** worked (peer pings + `rig set` re-tier, no cancels); record it as the standing remedy in the tiering law's next touch (the tiered-queue owner decree 2026-11-12, katgpt-rs AGENTS.md §Tiered queue, gains one line).

Evidence: seal-sprints sprint!520's r21 queue-wait rows + this week's rig status outputs (both holders' confirmations 02:47Z 12-17).

Session: zed-9d148698@amo, 1797475755
