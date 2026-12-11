# 126 — Rigs panel takes too long to load: decouple local sections, cap to 7 days, prune
**Status:** in progress — root cause found: fleet-cache issue scan (one `git show` per .issues/.plans file across all repos) takes ~92 s inside `rig::status`; probes alone are <0.4 s
**Claimed:** claude-zed@amo, 1765430000, expires 2026-12-11T12:00:00Z
Scope: issue 126 rig panel load + agent_mail scan batching

## Symptom
Rigs panel sits on `loading…` for Rigs, Boss (`loading… lane on this rig`) and its
list for a long time after open. Mail renders `nothing pending` meanwhile.

## Measured on amo (2026-12-11)
- `agent-mail rig status` did not finish in 60 s (`timeout 60` exit 124).
- `~/.agent-mail/inbox`: 1432 inbox dirs, 10 910 files (43 MB); 1045 dirs and
  4663 files older than 7 days.
- `~/.agent-mail/watch`: 31 MB, of which `zed-wake.log` is 30 MB (unrotated).

- `agent-mail rig status <rig>` per rig: 0.2–0.33 s. Full `agent-mail rig status`: 92 s.
  The gap is `write_fleet_cache` → `boss::actionable_issue_counts` → `scan_open_work`,
  which spawns one `git show origin/develop:<file>` per `.plans`/`.issues` md file in
  every tracked repo (riir-train alone has 160+ open issues).

## Cause (from code)
- `crates/rig_panel/src/rig_panel.rs` `fetch()` (:103) builds ONE `Snapshot` from
  `rig::status` + `mailroom.rigs()` + `mailbox_summary` + `boss_status`, so the
  local Boss section (a single `watch/state.json` read) waits for the slowest
  remote ssh probe. `RigBadge` (:1161) runs the same full `fetch` again in parallel.
- `rig::status` (`crates/agent_mail/src/rig.rs:1422`) joins every probe thread with
  no deadline; one dark/slow rig (bmo tailscaled down, 4090 off) holds the whole
  panel.
- `Mailroom::mailbox_summary` (`agent_mail.rs:730`) walks every inbox dir and calls
  `peek` + `scheduled` per inbox — O(all inboxes ever created), never pruned.

## Tasks
- [ ] Split `fetch` into independent updates: Boss + Mail (local, fast) render first; each rig row fills as its probe returns
- [ ] Per-probe deadline in `rig::status` (e.g. 10 s) → row shows `timeout`, not a blocked panel
- [ ] Share one fetch between `RigPanel` and `RigBadge` instead of two concurrent full fetches
- [ ] Cap `mailbox_summary` / scheduled scans to a 7-day window (by inbox dir mtime / envelope `sent_at`)
- [ ] Prune: archive/delete inbox dirs with no pending/scheduled mail and mtime > 7 days (dead session inboxes); never touch a dir with a pending wake (`agent-mail scheduled`)
- [ ] Rotate `watch/zed-wake.log` (size cap, keep last N)
- [ ] Measure before/after: panel first-paint time and `agent-mail rig status` wall time on amo
- [ ] `./script/clippy` clean; tests for the 7-day cap and prune safety (pending/scheduled kept)
