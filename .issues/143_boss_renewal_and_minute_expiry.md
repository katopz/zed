# 143 — Boss offers work with a live renewal or minute-precision expiry
**Status:** RESOLVED · 2026-12-17 · agent_mail
**Lease closed:** codex-143, 1797481972, expires 2026-12-19T04:32:52Z

A comparison of the fleet cache with the canonical claim checker found seven
live items offered for duplicate work. Five use renewal rows and two have a
UTC expiry without seconds.

- [x] Honor the newest dated lease, including labeled renewals and minute precision.
- [x] Preserve expiry grace and unrelated closure behavior. Test against the seven cases.
