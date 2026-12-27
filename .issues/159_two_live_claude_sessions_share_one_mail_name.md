# Issue 159 — two live Claude sessions can answer to the same mail name, so either can take the other's mail

**Status:** FIXED `e6a9eb1d51`, installed on amo, bmo and m3 2026-12-28 01:5x (GMT+7); open for one live check that a `stalled:` alert reaches its agent — found while fixing issue 157
**Claimed:** zed-b2@amo, 1798396533, expires 2026-12-28T18:35:33Z
Scope: all of this issue (crates/agent_mail).

## What was measured

- Sessions `efd6db98-8a1f` (pid 45133) and `e79f2f9b-d389` (pid 1759) were both alive, and both session records hold the one name `katgpt-rs-e2`. It was the only name shared among the 18 live recorded sessions.
- Over all 206 records, 58 of 215 names have belonged to more than one session. Claude Code's own names end in two hex digits, so a repo has 256 of them.
- `~/.agent-mail/live/` and `waiters/` are keyed by name: there is one `katgpt-rs-e2` entry and one lock for two sessions.

Not observed: a specific message reaching the wrong session. From the code, whichever session claims the inbox first gets the mail.

`live_claude_names` (`agent_mail.rs`) already lists the other live sessions' names, but it reads the `name` field of `~/.claude/sessions/<pid>.json`. Here that field holds a thread title ("Katgpt-rs-14 seal-side coordination thread"), which is not a valid mail name, so the clash is not seen. Confirmed as the cause: all 17 live sessions on amo carry an automatic title, so the guard saw no names at all.

The same field fed `rig status` and the watchdog. Stalled-agent alerts were addressed to titles, which cannot receive mail: 15 were open at 01:4x, most escalated through all their rounds.

## Tasks

- [x] Reproduce with two session files that carry titles and the same recorded alias.
- [x] Done: the later session answers as `<name>-<first 4 of its session id>` for good. Original: give the later session a free name, or a longer suffix, when a live session already holds the one it would record. Mail already addressed to the shared name must stay with the session that had it first.
- [-] Say so in the receipt when a send targets a name two live sessions hold — dropped, new sessions can no longer share one.
- [x] `rig status`, the panel and alerts name each agent by its inbox, with the title beside it.
- [ ] Live check: a `stalled:` alert names an inbox and the mail lands. The 4090 is still on an older build.

The pair that already share `katgpt-rs-e2` keep doing so until one of them ends.

Issue 157's sidebar badge shows a shared name only on the session that used it last, so the other thread has no badge until this is fixed.
