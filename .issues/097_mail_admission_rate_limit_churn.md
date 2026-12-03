# Issue 097 — post-restart mail admission churns a rate-limited provider (GLM 429 storm)

**Status:** OPEN — fix landed in code (admission backoff, see below); deploy pending: rebuild + hot-swap, then restore `mail_spawn_thread_cap` from the temporary 4 back to 32 once a restart shows no 429 churn.

## Symptom (2026-12-04 06:12 +07, first restart onto `eb75f975f2`)

After the 065 hot-swap, the owner saw ~8 threads fire at once on the multi-key GLM provider (K1–K4) and rapid retry/backoff cycling that would not settle even with ~6 threads retrying. Log since restart: 155 `Rate limit reached for requests` failures; mail-driven turn starts 12/min → 25/min, each on a DIFFERENT session (one turn per session) — not a few threads retrying, but a conveyor through the backlog.

## Root cause

Regression window `dae531f79f..eb75f975f2` (the previous running build was dae531f79f-era):
- `d48408359e` (issue 082) mail wakes saved threads after a restart, and issue 090 (`3c62f26de9`) releases a mail pin once its thread goes idle. With 495 inboxes holding due mail after the restart (old `zed-*`, `watch-*` sessions), every slot under `mail_spawn_thread_cap` (32) re-filled the moment its turn ended.
- A turn that exhausts its retries on a 429 ends idle → pin released → the next poller tick (500 ms) resumes the NEXT dormant inbox → another 429. The provider never gets a quiet window; the per-thread retry jitter cannot help because new threads keep entering.

## Fix (landed, this commit)

- `AdmissionBackoff` in `agent_mail_bridge.rs`: a mail-driven turn that fails on a provider rate limit closes the resume/spawn budget for `max(provider hint, 30 s · 2^(n−1))`, capped at 10 min, plus jitter; any successful mail turn reopens it. Already-live threads still receive mail and retry on their own schedule — only NEW admissions stop. Logged as `agent-mail: [admission]`, and the stall log names the reason.
- `send_and_wait_for_completion` stringified the turn error, which lost the type; it now returns a `MailTurnRateLimited` marker (same Display) when the chain holds a `ProviderRejection { category: RateLimit }`.
- Tests: `admission_backoff_*` (close/reopen, growth, hint wins, cap) and `rate_limit_survives_the_completion_stringification`. agent lib 878/878 green, clippy clean.

## Mitigation applied (live, temporary)

- `~/.config/zed/settings.json` `agent.fork.mail_spawn_thread_cap` 32 → 4 at 06:3x +07 (backup `/tmp/zed-settings.bak-*`). Revert after the fixed build is live.

## Remaining

- [ ] Rebuild + hot-swap onto the fix (`script/zed-hotswap-mac.sh --execute --wait-quiet 20` via `agent-mail rig run amo --shared`).
- [ ] Verify on the next restart: `[admission]` lines appear on a 429 burst and turn starts/min drop instead of climbing; then restore the cap to 32.
- [-] Backlog hygiene (**verdict 2026-12-04, zed-e5: DEFER** — the admission backoff bounds the provider load whatever the backlog size, and deleting due mail risks dropping a live peer's wake; revisit only if the post-deploy restart still shows sustained 429s with the cap at 32): 495 due inboxes are mostly dead sessions' stale wakes — a separate sweep (expire due mail older than N days for sessions with no saved thread) would cut the post-restart load at the source. Deferred: needs its own retention decision.
