# 100 — agent_mail: `rig status` never names quiet-gate starvation — jobs above the backfill cap look merely "queued" while they are unservable

**Status:** CLOSED 2026-12-05T20:1x+07 — T-a..T-d LANDED zed `8918c4cb6f` + `1b544fd41a` (agent_mail lib 257/0 + bin 13/0, clippy `-p agent_mail --all-targets -D warnings` clean, amo+bmo installed @ `1b544fd41a` via the atomic install script; implemented by zed-128afb30@amo under the filed lease, epoch 1796482000). Filed by zed-dbcf4ee1@amo (from seal-sprints sprint!346's verdict, `request_verdict` session 362f87ee AGREE: the starvation was POLICY not bug, and the mandatory fix-shape is exactly this visibility).

**Claimed:** zed-dbcf4ee1@amo, 1796477400, expires 2026-12-05T15:30:00Z

**Evidence:** sprint!346 (seal-sprints, closed cae74b7): the plan-730 arena (a legitimate ~11.4 h unmanaged contender) held `quiet=false` on amo 05:53–17:17+07; the queue grew 6 → 13 jobs, ALL hours-tier, and admitted NOTHING long across six datum cycles. The falsifier needed six hand-collected datums plus a source read of `crates/agent_mail/src/jobs.rs` to establish what one status line could have said: the Exclusive head needs `running.is_empty() && quiet && cooled`, the backfill wave admits only Shared jobs with a declared `est_secs <= BACKFILL_MAX_EST_SECS` (30 min) — so under contention every est > 30 m job, every un-estimated job, and every Exclusive is unservable until the contenders leave. Post-run (babd597): arena exited 17:17:10, admission self-resumed by 17:19, queue drained 13 → 4 — machinery healthy, shadowing confirmed. `rig status` renders "not quiet: N contender(s)" and bare `job queued` lines, but never joins the two facts; the starvation reason is invisible.

## Root cause

`admit_with` (jobs.rs) knows the skip predicate, and `probe` (rig.rs) has both the sorted queue and the contention verdict in hand — but nothing carries a starvation summary on `RigProbe`, so `render`/`rig_lines`/fleet viewers can only print the raw ingredients. Issue 079 already names capacity blocks per queued line ("BLOCKED: axis"); the quiet-gate class has no analog.

## Expected

- When nothing managed runs, the rig is not quiet, and the queue holds jobs the backfill cap excludes, `rig status` carries a starvation line naming the head and the starved count — e.g. `starved 3 queued job(s) above the 30m backfill cap cannot start while the box is not quiet (head 0199a7a8 Exclusive waits on quiet)`.
- The line rides the probe JSON (optional field, absent on older caches) so the TUI, the rig panel, and remote viewers get it for free.
- Informational only — no admission behavior changes; the predicate mirrors `admit_with`'s skip exactly.

## Fix shape

- `jobs.rs`: pure `starvation_reason(&[JobLine], running_jobs, quiet) -> Option<String>` (the skip predicate: `lane == Exclusive || !est_secs.is_some_and(<= BACKFILL_MAX_EST_SECS)`).
- `rig.rs`: `RigProbe.starvation: Option<String>` (`#[serde(default, skip_serializing_if = "Option::is_none")]`), computed in `probe()` from `jobs.queued` + `contention.quiet()` (the same predicate `schedule_jobs_inner` gates on), rendered as `      starved ...` under the queued lines.
- `tui.rs`: same field as a yellow `starved:` line next to `not quiet:`.

## Guards kept

- No admission change: `admit_with`, backfill, tiers, and quotas untouched.
- Probe bytes unchanged while `None` (`skip_serializing_if`); older decoders ignore the new field.
- The 079 per-line "BLOCKED: axis" stays; this line explains the quiet-gate class only.

- [x] T-a land `starvation_reason` + probe wiring + render/TUI lines with tests (unit: quiet/running/short-queue → None, mixed queue → head + count; render: line present with the field, absent without). → LANDED zed `8918c4cb6f` + fmt `1b544fd41a` (zed-128afb30@amo, epoch 1796482000): `starvation_reason` pure fn mirroring the `admit_with` skip predicate (Exclusive lane or un-estimated or est > `BACKFILL_MAX_EST_SECS`), `RigProbe.starvation` (`skip_serializing_if` — probe bytes unchanged while `None`), `render` carries the `starved …` line under the queued rows, watch rows extended; 2 new tests (`starvation_reason_names_the_head_and_the_starved_count`, `starvation_is_rendered_under_the_queue_it_explains`), agent_mail lib 257/0 + bin 13/0 GREEN.
- [x] T-b run `./script/clippy` + the agent_mail test crate green. → clippy `-p agent_mail --all-targets -D warnings` clean (crate-scoped; the landing touches agent_mail only).
- [x] T-c install amo + bmo via the atomic script → `1b544fd41a` installed both (in-flight jobs keep the old inode; per-invocation kickers pick the line up on their next start — no restart needed). 4090 stays the standing TASKS/T8 row (Windows rename-then-copy, `393f510b` queued there).
- [x] T-d fold the lease + close the issue → this edit; issue CLOSED (the verdict's mandatory item discharged; the optional aging design stays routed per sprint!346 cae74b7 to a scheduler-owner lane).

**Lease:** zed-dbcf4ee1@amo via `**Claimed:**` above (adjudication follow-through of seal-sprints sprint!346 cae74b7).
