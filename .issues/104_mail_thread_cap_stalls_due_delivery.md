# Issue 104: mail-thread cap stalls due-mail delivery for every unclaimed inbox — lanes appear stale (boss@amo owner report 2026-12-07)

**Status:** OPEN — routed to the zed agent-mail implementation lane (routing pattern per Issue 102: implementation rides the runner lane, not the filing session). Evidence measured on amo, 2026-12-07 08:08–08:10 +07.

**Claimed:** zed-fleet@amo (this session), 1796607193, expires 2026-12-08T00:00Z — implementing all four requests: the cap split in `crates/agent/src/agent_mail_bridge.rs` (pinned keep-alives vs the open-cap, preserving issue 099's model-pool guard), a `dead_letter`-style retire seam in `crates/agent_mail`, the stall one-liner, and the live-address disambiguation.

## Symptom (owner-visible)

- Owner screenshot (2026-12-07 ~08:0x +07): the **boss@amo** lane displayed **stale** in the Zed UI.
- Measured the same minute the lane is NOT dead: `agent-mail rig status` amo reads `boss lane: last tick 2 min ago · 516 tick(s) total · 285 open item(s) in 18 repo(s), 75 stale inbox(es)`; the boss Zed thread (`boss@amo`) is `generating` with 5 queued messages and a live subagent.
- The staleness is the DELIVERY side, not the lane: due mail that no live thread claims can never start a turn, so every such lane reads as stale — the dark-inbox appearance class at box scale.

## Machine evidence (`~/Library/Logs/Zed/Zed.log`, amo)

Repeating every ~15–50 s from at least 08:08:06 through 08:09:35 +07 (≥4 cycles observed):

```
WARN [agent::agent_mail_bridge] agent-mail: [stall] 66 due inbox(es) ([…66 names…]) cannot be delivered: the mail-thread cap is reached
INFO [agent::agent_mail_bridge] agent-mail: [discover] due mail waits for 66 inbox(es) no live thread of this agent claims: […same 66…]
```

Notable names in the 66: `amo`, `orchestrator`, `golfktp`, `amo-idle-i932`, `zed-boss`, `zed-600a1d37`, `zed-fde254c1` (full list in the log lines; deliberately not re-typed here).

Contrast arms on the same tick — delivery works ONLY for SAVED threads:

```
INFO  [agent::agent_mail_bridge] [resume] opening saved thread <uuid> for inbox zed-3054d07a   (×3 saved threads)
INFO  [agent::agent_mail_bridge] [deliver] N envelope(s) start a turn on session <uuid>
WARN  [agent::agent_mail_bridge] [stall] inbox zed-s284-i720r5 holds waking mail but names no saved thread (miss #1); the mail stays parked
```

Reading: the bridge resumes saved threads fine; the remaining 66 due inboxes have no live claiming thread, and OPENING threads for them is refused wholesale by the mail-thread cap. The cap is saturated by the box's stale-inbox population (agent-mail independently counts **75 stale inbox(es)** on amo the same minute), so the due set — which includes live, wanted lanes — starves behind it.

## Defects this exposes

1. **Cap semantics** — the cap gates the DUE-INBOX set, not concurrent thread-open work: stale inboxes consume delivery budget owed to live lanes.
2. **No drain** — nothing retires a dead inbox, so the due set only grows (75 stale and climbing).
3. **Log spam** — the full 66-name list prints on every stall tick (~every 20 s); no streak counter, no one-line summary.
4. **Address confusion** — the stall list carries `zed-boss` (a DEAD inbox) while the live boss address is `boss@amo`; nothing tells an operator which spelling is live. Mail sent to the dead spelling is swallowed silently.

## Requests (zed agent-mail lane)

- [ ] Cap split: due mail to inboxes with NO saved/live thread parks WITHOUT consuming the mail-thread cap; the cap bounds concurrently-OPENING mail threads only.
- [ ] Drain seam: stale-inbox retirement (no saved thread + no delivery for ≥ N days) — loud, archived (never hard-delete peer mail), and subtracted from the due scan.
- [ ] Stall summary: one line with streak + cap (`[stall] 66 inboxes · streak 12 min · cap K`); full list only on first occurrence or on demand.
- [ ] Disambiguation: when a stalled inbox name collides with a live thread's mail_address family (`zed-boss` vs `boss@amo`), print the live address beside the stall.

## Adjacent (neither subsumes)

- Issue 102 (overflow handoff): turn-END mechanics; this is PRE-turn delivery starvation.
- Issue 103 (post-turn stop adjudication): turn-boundary decisions; orthogonal.

## Provenance

Session zed-37dfeed9@amo, epoch 1796605948, box amo (macOS 27.2.1, M5 Ultra); running binary `/Applications/Zed` (pid 1272, ~105% CPU — busy, not wedged; the filing session executes inside it). Rig census at evidence time: amo 1 exclusive job running (sprint!319 T4 attempt-7), load 9.0–9.4/30 — box busy but not the cause: the stall names the cap, no resource pressure.
