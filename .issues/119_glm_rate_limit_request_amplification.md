# 119 — GLM rate limits this week: overflow forks amplify requests into an exhausted quota
**Status:** FIXED in 29afdcc4b8 — awaiting live confirmation (amo/m3 install)

## Evidence (amo Zed.log, 2026-12-10 14:15–14:42)
- Keys: Primary `retry_after 9226s` (5h window), Tertiary `433695s` (~5 days), Quaternary `157450s` (~1.8 days): weekly quota exhaustion, so every wasted request counts.
- One rate-limited over-threshold thread (c0a31ba8, 408k tokens) went backoff ×3 → i112 `overflow_backoff_exhausted` → 2 cutoff-summary calls → bare fork → 4 key probes → title/metadata 2+2 calls → successor's first turn. That's about 10 requests per event, all into a 429.
- 5 re-probe bursts (20 pings) in 11 minutes: one per fork.

## Root cause
`d8a787162c` (i112, 2026-12-09) forks an overflowed thread once its backoff is exhausted, regardless of the error class. For a rate limit this re-opened the issue-007 death spiral the guard comment warns about.

## Fix
- [x] `overflow_backoff_exhausted` excludes rate limits (`LlmCallData::api_error_rate_limited` ← `session_limit::is_provider_rate_limit_text` over `last_api_error`). Non-rate-limit failures (broken stream, 5xx) still hand off per i112.
- [x] `reset_key_session` re-probe bursts limited to one per `KEY_REPROBE_COOLDOWN` (10 min) per provider (`claim_key_reprobe`).
- [x] Title/metadata generation does not retry a rate-limit rejection.
- [x] Single availability channel per provider (`health::key_gate`): while every enabled key is backed off, exactly one in-flight request (the scout) may reach GLM; every other thread's request/retry fails locally with a 429 carrying the earliest reset (no network). Upstream-attested windows get at most one scout per `ATTESTED_SCOUT_INTERVAL` (5 min); a lost scout is reclaimed after 120 s. Before, `select_from_candidates` failed open per request, so each running thread's "Attempt n of 4" retry sent its own doomed request (owner report 2026-12-10: checks fire while threads are running, every thread checks).
- [x] New-thread `reset_key_session` probes skip entirely while any key is healthy.
- [ ] Live: after install, `grep -c "reset_key_session probe"` stays ≤ 4 per 10 min and no "orchestrating handoff summary then forking" follows a rate-limit stop.
