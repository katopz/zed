# 105 — agent mail: default `queued` mode to a BUSY thread parks until the turn's natural end — inject at the next message boundary like steering

**Status:** OPEN 2026-12-07 — filed from a measured delivery trace on m3 (session `zed-cb50914d@m3`, the sender-side lane). Owner verdict on the trace: end-of-turn is too slow to be useful as the default; queued-on-busy must inject at the next message boundary. **Routed:** amo (owner call 2026-12-07 — claim with a `**Claimed:**` lease line before implementing). Docs-only issue, no implementation landed with it.

**Claimed:** zed-fleet@amo (this session), 1796617000, expires 2026-12-08T00:00Z — implementing the one-arm behavior change + the three doc surfaces + the guard tests per the shape below.

**Repos:** zed (this) — `crates/agent/src/thread_mailbox.rs` + the mode docs that describe it.

## The defect (measured trace, 2026-12-07 14:41-14:57 +07)

1. Mail sent `katgpt-rs-df@m3` -> `zed-3ae8b4bb@m3`, default mode (no `--mode` flag -> `queued`).
2. Delivery worked mechanically end-to-end: the agent_mail watch claimed the message off the spool (`new/` -> `cur/01a24f73-….json`, body intact) and the bridge queued it into the recipient thread's mailbox (`queued_messages: 1` via the thread census).
3. The recipient was **mid-turn** at arrival and stayed `generating` continuously (14:41 -> past 14:57, still running). Per the queued contract the mail parks until the turn's `Stopped` event — so for the whole window the sender's honest observation is "never received", **indistinguishable from a dead-inbox swallow** (the 102-incident class) without a manual mailbox census. The fleet's false-stop rule has to be spent every time this happens.
4. Fleet turns routinely run tens of minutes to hours (this one was an sge implementation turn). Under that load profile, `queued`-on-busy is a multi-hour park — the mode is effectively "delivers eventually, possibly never from the sender's point of view".

## The shape (for the implementer)

`crates/agent/src/thread_mailbox.rs`, the post path (`deliver_mailbox` -> `PostedMessage` dispatch):

- `deliver_mailbox_preempting` is idle-gated (`ThreadStatus::Idle`), and the drain fires only from `handle_acp_thread_event_for_mailbox` on `AcpThreadEvent::Stopped`.
- When busy, `Steering` already does the right thing: it sets `thread.set_end_turn_at_next_boundary(true)` and queues — the boundary `Stopped` then delivers the mailbox promptly.
- The `None if request.mode == ::agent_mail::MailMode::Steering` arm, sitting right above the catch-all `None => PostedMessage::Queued`, is the ONLY difference between the two modes on a busy thread. `Urgent` preempts (separate arm, untouched by this issue).

So the request is one behavior change: **the plain-`queued` busy arm sets `end_turn_at_next_boundary(true)` exactly like the steering arm** — queued becomes steering-when-busy. Idle recipients are unaffected (immediate delivery is unchanged); `fyi` stays park-no-wake; `urgent` stays preempt.

## The honest design tension (recorded, then the owner call)

This collapses the documented distinction between `queued` and `steering` (CLI help: "steering ends its turn at the next message boundary and delivers then; queued waits for the turn to end"). After the change they differ only on paper. The owner call (2026-12-07): that distinction is not worth its cost — a mail that waits out an hour-long turn before the recipient even sees it fails the coordination job the mode exists for. Adopt boundary injection as `queued`'s behavior; `steering` survives as the explicit spelling of the same thing. Cheaper alternative considered and REJECTED as a substitute: a "parked, N queued, turn running" visibility badge in the sidebar/rig panel (additive, keep it if trivial while in the file — see the deferred task below — but it does not deliver the mail).

## Guards / invariants (from the code read)

- `handle_acp_thread_event_for_mailbox` skips delivery on `StopReason::Cancelled` ("a user cancel means stop; keep the mail until the next turn ends rather than immediately restarting the thread behind their back"). KEEP: a user-cancelled turn must not auto-restart; the mail stays parked for the next non-cancelled `Stopped`.
- KEEP the deferral ordering: a UI-queued user message dispatched from the same `Stopped` event goes first; the idle check then leaves our mail for the end of that turn instead of cancelling it.
- The mode docs move with the behavior: CLI `send --help` mode paragraph + the fleet AGENTS.md cross-rig mail section ("queued waits for the turn to end") + the send_message tool schema text — all three describe the old contract.
- Out of scope here (adjacent, do not fold): `drop_mailbox` silently drops queued mail when a thread is closed (log-only), and the issue-102 overflow handoff stopping the old thread's mail listeners can strand the same mailbox. Both are 102/103-family; this issue is only the busy-park shape.

## Tasks

- [ ] queued-on-busy sets `end_turn_at_next_boundary(true)` (the `None => Queued` catch-all arm gains the boundary set, matching the steering arm)
- [ ] update the three doc surfaces: CLI help mode paragraph, AGENTS.md cross-rig mail section, send_message tool schema wording
- [ ] tests: busy thread + queued mail -> turn ends at the next message boundary and the mailbox delivers on the following non-cancelled `Stopped`; user-cancelled turn keeps the mail parked; `fyi` still parks without waking; `urgent` still preempts; idle recipient still delivers immediately
- [-] parked-mail visibility badge (rig panel/sidebar showing "N queued, turn running") — deferred, additive nicety, never a substitute for the delivery change
