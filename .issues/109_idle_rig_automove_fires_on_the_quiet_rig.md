# Issue 109 — idle-rig auto-move issues the move on the QUIET rig; every auto-move refuses and degrades to mail

**Status:** OPEN — filed 2026-12-09 by zed-69db75f8@amo; routed to zed-17@amo by mail.

- [ ] Fix the fire path: resolve the BUSY rig (the probe that actually holds the queued job) and pass IT to `job_on_rig`; `movable_queued` already walks every probe — make it (or a sibling) return the owning rig.
- [ ] Idle-rig fit gate: refuse a cross-OS quiet target when the job declares no caps (4090 windows/cuda "fit" macos shell jobs). Rule: caps declared → today's caps check; caps absent → require same `os` as the busy probe.
- [ ] Boss rule `boss:starved:<rig>`: `probe.starvation` (already rides the JSON, sprint!346) persisted `BOSS_MIN_TICKS` with running==0 and !quiet → mail each starved job's `notify` address with the starvation line + contender names/cwd + options (wait / `rig move <id> <quiet>` / resubmit). Deterministic, 0-token; reset_key = starved job-id set. Housekeeping-on-the-same-rig is useless here — the submitters are the addressees.
- [ ] Test the FIRE path: the existing detect-only test (`an_idle_rig_queues_a_fitting_shared_job_as_one_incident`) never exercises `job_on_rig` — plant the job on the BUSY rig's queue and assert the move was issued there (the blind spot that shipped this).
- [ ] On close: HISTORY row + .docs record.

## Evidence (measured 2026-12-09, amo)

The sprint!346 T5 starvation lane worked as coded — and coded wrong:

- `watch.rs` (~L973): `if let Some((busy, job_id)) = idle_rig_parts(&incident.fingerprint)` — `idle_rig_parts` returns `(quiet_rig, job_id)` (watch.rs L1737 comment says so), so `busy` is bound to the QUIET rig. Then `mailroom.job_on_rig(&busy, &job_id, action)` with `JobAction::Move { target: quiet_of(...) }` — i.e. `rig move-local <job> <quiet>` executed ON the quiet rig.
- `jobs.rs:2777 job_on_rig(rig_name, ...)`: `rig_name` is the rig whose LOCAL queue holds the job (`move-local` runs there). The job sits on the busy rig's queue → the quiet rig answers "no such job" → Err → "auto-move refused — falling back to mail" every round.
- `~/.agent-mail/watch/state.json`: 50 recorded actions, ZERO `kind=Move`; `idle-rig:4090:01a256d2…` (the movable s394 job) burned 4 rounds with digest→orchestrator and escalate→owner only. The escalations sit unread in m3's owner inbox (16 waiting).
- The incident's own detail carries the CORRECT command (`agent-mail rig move <busy> <id> <quiet>` — source first) while the auto-move path used the wrong rig; the fix is aligning the path with the detail.
- Second gap: `4090` (windows/cuda) was accepted as the quiet fit target for macos jobs (`s394 gate+land`, `i666 AMO-METAL shards`) because those jobs declare no `needs_caps`; the fit filter checks caps only when declared.

## Immediate state this incident (for context)

- amo queue was head-of-line blocked: Exclusive head `b4b888ca` (i1275 T2, Metal) waits on quiet; contender `snmf_t3_confirm_cell` (foreign i1255 T3, ~4 cores, detached nohup) + occasional editor-hot; per sprint!326 T7 / sprint!346, only ≤30m estimated Shared jobs backfill while the box is not quiet → the 3h/8h20m jobs starved for hours.
- Hand mitigation (the designed move, executed by hand): `agent-mail rig move amo 01a256d2… bmo` — succeeded ("id, key, notify, est, title kept"); bmo was quiet+empty (its foreign i932 exclusive had just ended).
- The i666 shards are pinned (`movable: false`) — only their submitter re-venues them; notified by mail.
