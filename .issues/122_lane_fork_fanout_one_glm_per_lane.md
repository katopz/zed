# 122 — Boss lane fans out: an overflowed mail lane forks a new GLM thread on every wake
**Status:** FIXED in a1a3ede460 + d15b72c215 — awaiting live confirmation (amo install)

## Evidence (amo Zed.log + threads db, 2026-12-10)
- `[M] boss` (f6d43707, 467354 tokens > 320000 fork gate) owns inbox `boss`. Every boss mail wake → turn → stop → auto_prompt forks a new-thread continuation.
- `sidebar_threads`: 10 continuations with `continued_from_session_id = f6d43707` between 09:24Z and 12:01Z, 5 of them generating at once (screenshot: "Boss lane … continuation" ×5). The same fan-out shape appears on 7 other sources (7–10 children each).
- Each stop spawns its own stream-cap retry loop (cap 2, 7–8 generating). After 240 deferrals (~20 min) the issue-018 "bounded override" dispatches every one of them anyway, so the queued forks land together and each starts its own chain. GLM quota burns.

## Root cause
1. The stream-cap queue has no lane identity: N forks from the same chain queue N independent loops, and each one escalates past the cap on its own.
2. The issue-018 escalation is fine for one starved chain, but here it releases N duplicates of the same lane.
3. (Underlying) An overflowed mail lane keeps its inbox, so new mail wakes the overflowed source rather than its successor.

## Fix
- [x] Lane = root of the `continued_from_session_id` chain. A background fork waits (no escalation) while any other thread in its lane is generating: one GLM stream per lane at a time.
- [x] A lane keeps at most one queued fork; a newer fork from the same lane supersedes the older queued one (the older loop drops with a log line).
- [x] Unit tests: lane root walk (cycle-bounded), decision precedence (lane busy beats escalation).
- [x] Inbox handoff to the successor (root cause 3) — d15b72c215. The forward machinery (7113670a9e) already existed but never fired: a continuation is first saved as a draft with no session id, so the link change was invisible to the later save; and it forwarded only `zed-<id>`, never the mail-spawned name (`boss`). Both fixed; a test covers the draft-then-session order.
- [ ] Live: after install, `~/.agent-mail/forward/` gains rows and the log shows `now forwards to its continuation`; no lane has more than 1 generating thread (`sidebar_threads` children of one source do not overlap), and `superseded` lines show up in place of repeated `bounded override` lines for the same lane.
