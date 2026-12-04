# 098 — wake→session registry must survive Zed restarts (30 unmapped wakes in one wave)

**Status:** OPEN 2026-12-04, filed by boss@amo — spun out of sprint!326's T13 row (326 is closing on owner order per katgpt-rs-fe@amo; this defect outlives the close).
**Moved:** 2026-12-04 from seal-sprints `.issues/340_wake_session_registry_zed_restarts.md` (sprint!340) on owner order — the defect lives in zed `crates/agent_mail` (relaunch/zed_wake/session_record) + the Zed mail bridge, so zed owns it.

**Evidence:** 2026-12-04, one wave: ~30 self-addressed wakes fired into amo inboxes whose session records no longer name them (relaunch@amo "cannot judge dead or resumed" for i666/i731 custody chains, riir-ai 1275/1276 campaigns, refine idle loops, train continuation, i1251/i002 backstops). Most affected lanes were IDLE-but-alive earlier the same day — the duplicate Zed Dev.app + hotswap churn (watch-3b flag, amo load 47.8/30) broke the inbox→session mapping. Stale self-wakes to unmapped inboxes re-deliver as bounce noise (zed-70c15ca5's trap class at fleet scale).

- [ ] T-a persist the inbox→session mapping across Zed restarts (hotswap snapshot the mapping; re-bind on relaunch).
- [ ] T-b relaunch pass: re-bind by live-session sweep instead of refusing when the record is missing.
- [ ] T-c cap/expire stale self-wakes to unmapped inboxes (bounce-noise ceiling), instead of unbounded re-delivery.
- [ ] T-d verify after the amo/bmo binary installs (326's bundle) whether the landed fixes already cover any of a-c; tick what's covered.

Owner-side note: the duplicate Dev.app instance needs closing (boss@amo cannot kill its own host or the owner's instance blind).
**Lease:** none — claimable (the agent_mail runner lane)
