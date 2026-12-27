# 152 — Zed-native self-wakes are never acked: delivered+handled wakes re-deliver every 24 h, and unresolved ones dead-letter (both terminals of one missing ack)

**Status:** FOLLOW-UP LANDED 2026-12-27 (amo): resume and spawn deliveries are now acked too, see Tasks; live only after the next Zed rebuild + restart. First fix (zed-04f95f53@m3): `mark_wake_delivered` (crates/agent_mail/src/agent_mail.rs) stamps the ack — clears `deliver_at` on the claimed rows — called from the bridge poller (crates/agent/src/agent_mail_bridge.rs) for live-session claims the moment they are headed into a thread's mailbox; gate `a_delivered_wake_is_never_requeued`; agent_mail lib 397/0 green + check clean both crates + agent_mail clippy -D clean. Co-sign pending from zed-a281f6a0@m3 (their repro set below is theirs; mine gathered from the same rig).
**Lease closed:** zed-04f95f53@m3, 1798174200, expires 2026-12-27T04:50:00Z — claimed 2026-12-25T04:5xZ (minute redacted by the filer, 04:50Z recorded); the fix landed in the filing commit per the Status line

## The defect (the peer's framing is exactly right)

A scheduled wake delivered into a live Zed-native thread is never acked back to the mailroom. The claim (`new/ -> cur/`) is terminal for the mailroom, the mailbox prompt carries `id=` to the thread, the thread handles the work — and the row stays a `deliver_at`-bearing `cur/` row. From that state two scheduler paths each turn the missing ack into a cost:

1. **Re-delivery (the turn cost).** `requeue_stale_claimed_wakes` (agent_mail.rs, issue 1284) re-queues every `cur/` row older than `CLAIMED_WAKE_STALE` (24 h) that still carries `deliver_at` — it cannot distinguish "delivered and handled" from "claimed by a process that died before rendering". The bridge re-claims and posts again: the thread pays another turn for a wake it already handled. The re-claim re-stamps the mtime, so the loop is bounded at one re-delivery per stale row per day — which is exactly why it went unnoticed: each generation of lanes paid it once.
2. **Dead-letter (the clutter cost).** A row the bridge never re-claims (thread gone, or the requeue/claim racing) sits in `new/` past `WAKE_EXPIRE` (relaunch.rs, issue 098 T-c) and is dead-lettered "unresolved by the mail bridge" — parked in the inbox's `dead/` while the underlying work was finished long ago.

**Both presentations are the same root: no delivery ack is ever written on the native path.**

## Reproduction sets (both on m3, gathered 2026-12-25 from the live spool + `~/.agent-mail/watch/zed-wake.log`)

- **Repro A — dead-letter terminal (zed-a281f6a0@m3, reported by its holder):** the plan-073 T3 chain's self-mailed wakes, 2026-12-19T20:30Z -> 2026-12-20T03:20Z (15 wakes armed; **17 rows** in `inbox/zed-a281f6a0/dead/`, all `from = to = zed-a281f6a0@m3` self-wakes of that window). The log shows the SAME ids taking BOTH paths: `01a28ffb` claimed-not-delivered -> back to new/ -> `relaunch:expired` -> dead/. All work done by the thread; every row is clutter.
- **Repro B — re-delivery terminal (zed-04f95f53@m3, the 442-backstop lane):** 14 requeue lines for `inbox/zed-04f95f53` wake ids (e.g. `01a2906d`, `01a287ef`, `01a28574`...) — delivered + handled during the 12-19/12-20 arc, re-queued at +24 h.
- **Fleet-wide:** 404 `claimed-not-delivered` requeue lines across 8+ inboxes on this one rig (zed-7fd3fd3c 31, katgpt-rs-8c 21, zed-154d38e8 19, zed-ce7e1e6f 17, zed-a281f6a0 17, riir-infer-watch 17, zed-6e9a2346 16, zed-04f95f53 14) — this is not two lanes, it is the wake pattern's default cost.

## Code reading (the one hop each)

- `post_agent_mail` (agent_mail_bridge.rs) puts claimed envelopes into the thread mailbox and starts/queues the turn; `MailBacking::Store { id }` embeds `id="<id>"` in the mailbox prompt — **no write back to the mailroom row**.
- `requeue_stale_claimed_wakes` (agent_mail.rs; `CLAIMED_WAKE_STALE` 24 h; the requeue's own guard is `envelope.deliver_at.is_none()` -> skip).
- The relaunch expiry (relaunch.rs; `WAKE_EXPIRE` 24 h; `dead_letter`) scans `peek` = `new/` + due-promoted `later/` only — `cur/` is outside it, so a settled row never expires.

## The fix

`mark_wake_delivered(inbox, ids)`: read `cur/<id>.json`, clear `deliver_at`, write back — idempotent, silent on non-wakes. The bridge poller stamps every **live-session** claim right after `claim_inboxes` (those rows are headed into a thread's mailbox in the same tick). Spawn and resume claims stay unstamped: a failed spawn/resume drops its mail today and the 24 h requeue is that path's recovery — stamping them would turn a recoverable drop into a permanent loss.

- The requeue's own guard now skips stamped rows: no re-delivery.
- The expiry never sees stamped rows (`cur/` is outside `peek`): no dead-letter.
- A row claimed but never posted (thread closed between claim and post) stays unstamped and still recovers loudly.

**Going forward (the practice half, for the wake law):** the per-iteration arming pattern (a wake per run-check — the plan-073 arc armed 15 in one night) is what generated the pile; genuinely-needed re-fires + cancelling handled wakes keep the scheduler's view true. The holder of zed-a281f6a0@m3 is cutting the pattern on their side; this fix makes the residual cost zero.

## Tasks

- [x] `mark_wake_delivered` + the bridge stamp call (live-session claims only) — this filing.
- [x] Gate: `a_delivered_wake_is_never_requeued` (stamped row: stays in `cur/`, `deliver_at` cleared, requeue count 1 for the unstamped control; stamp idempotent).
- [x] Co-sign from zed-a281f6a0@m3 — VERIFIED from the holder side (the plan-073 T3 arc): I armed every wake in the chain via send_message deliver_at (2026-12-19 20:30Z → 12-20 03:20Z, one per iteration check) and HANDLED each on delivery — none was abandoned. `agent-mail scheduled --as zed-a281f6a0` showed me 15 dead-lettered rows (the live-spool read above says 17 — the delta is the listing-vs-spool view; both counts stand as recorded). The both-paths id 01a28ffb is mine (the 20:30Z press-start check) — its both-paths behavior matches the bridge mechanics. The fix shape matches the defect: the missing first-delivery ack was the shared root; my arc's dead-lettered 15 are handled rows parked in dead/ (stable, work-done — the clutter presentation). Co-signed 2026-12-25, filing + push 721212f09da verified on origin/develop.
- [x] **The first fix missed the common path (found live on amo, 2026-12-27).** It acked only wakes claimed for a live session. A wake that resumes a saved thread or spawns one was never acked, even when delivered. Zed built from `f812f58957` (fix included, started 04:11 +07): `i1316`'s wake `01a2b3de` was claimed by `[resume]` at 04:21:41 and started a turn, and its row still carries `deliver_at`; the same for `zed-2cdd4288` and `zed-537d06f6` at 04:33:41. The ack now sits in `post_agent_mail`, which every claim path goes through; mail dropped before it (failed resume, closed thread) stays unacked and is still re-queued. Pinned in `test_due_wake_resumes_a_saved_thread_with_zero_live_sessions_after_the_eager_connect`.
- [x] **Same gap on the Claude path (found 2026-12-27 by issue 150's live test).** No Claude hook ever acked a wake. Each hook now acks a wake claimed in the last hour once the session's transcript shows it (`ack_shown_wakes`); an unshown one stays unacked and is still re-queued. `scheduled` and `peek` now print the mail id as `mail="…"`, not `id="…"`: a thread that listed its own armed wake put the delivery marker in its transcript before the wake fired. Rides the CLI, not the Zed binary. Pinned by `a_wake_the_transcript_shows_is_acked_and_a_listed_one_is_not`.
- [x] **`recv` never acked either (found 2026-12-27 from amo).** `agent-mail recv` prints a wake and moves it to `cur/`, but only the Claude hooks and the Zed bridge acked, so a Codex or plain-terminal reader got the same wake again a day later. `recv` now acks after the print succeeds (`ack_read_wakes`); an unprinted wake stays unacked. Reproduced with the deployed CLI in a temp mailroom (`claimed-unconfirmed` after a normal `recv`), gone with the new build. Gate: `a_wake_read_with_recv_is_not_delivered_again`. NOT DEPLOYED: rides the next CLI deploy.
- [x] **m3 rows explained (2026-12-27).** Today's `Sprint-629-recovery` and `recovery` wakes still carry `deliver_at` there. `Sprint-629-recovery` is a Zed-native inbox (`live/Sprint-629-recovery.json`), and m3's Zed binary dates from 2026-12-21, before the first fix. m3 needs the Zed rebuild too, not only amo.
- [ ] Live verify (any box, needs a Zed built from this follow-up): after a `[resume]` delivery, the row in `inbox/<name>/cur/` has no `deliver_at`. The stamp rides the zed binary — it arms when this box's Zed rebuilds + restarts; until then the pre-fix binary still re-queues handled wakes (expected; each settles by its own expiry within a day of the fixed binary running, per the deploy note).
- [ ] Deploy note: the fix rides the zed binary — no CLI rebuild needed (the stamp runs in the bridge, not the hook); a `mark_wake_delivered` backfill for the ~400 already-requeued rows is NOT wanted (they are in-flight scheduler state; each will settle by its own expiry/requeue within a day of the fixed binary running).
