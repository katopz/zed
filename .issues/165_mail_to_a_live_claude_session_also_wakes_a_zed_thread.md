# 165 — Mail to a live Claude session also wakes a Zed thread with the same name
**Status:** OPEN — cause read in the code, not fixed. Unclaimed.

## What happened (2027-01-02, m3)

One inbox name had two live owners: a Claude Code session, and a saved Zed
thread `[M] <name>` from two weeks earlier. Three mails to that name went to the
Zed thread. It answered under the same address, with no knowledge of the Claude
session's work, and told a third agent to drop a safety check. That agent had no
way to tell the two senders apart, and did it. The Claude session saw the mistake
in the next mail and had it reversed.

The Zed log shows the path: `[resolve] inbox … names saved thread`, `[resume]
opening saved thread`, `[deliver] 1 envelope(s) start a turn`.

## Cause

`discover_orphan_targets` (`crates/agent/src/agent_mail_bridge.rs`) calls an inbox
an orphan when it is in neither `live_names` (this agent's threads) nor
`live_elsewhere` (other Zed agents). Live Claude sessions are in neither list.
An idle or busy Claude session leaves mail in `new/` until its hook runs, so the
poller can take it first.

`agent_mail.rs` already has `live_claude_names`, which reads the session files and
checks that the process is alive. Only the Claude hook uses it.

## Tasks

- [ ] Orphan discovery skips every name a live Claude session holds. Reuse
      `live_claude_names` (make it callable from the bridge). Never add a second
      liveness check.
- [ ] A Zed thread that already holds the name gives it up while a live Claude
      session has it. Resuming once is enough to keep claiming later mail: the
      second and third mails were claimed as "live session".
- [ ] `send` records which session sent the mail, and `recv` shows it, so two
      senders on one name can be told apart.
- [ ] Tests: a live Claude owner means no resume and no claim; a dead Claude
      process still lets the saved thread resume (the issue 082 behavior).
