# Issue 088: the rig queue has no tenancy — one submitter's stream can monopolize a rig; add a tenant field + per-tenant quotas + a fairness check

**Status:** OPEN — filed 2026-12-02 as the ROUTE of seal-sprints sprint!303 T10 (`../../seal-sprints/.issues/303_partner_ready_decoupling_prep.md`; the partner-ready decoupling prep; design of record: seal-sprints `.proposals/003_partner_opening_sge_run_bin_only_license_surface.md`, AGREE round 2). Filing-only route — implementation is UNCLAIMED; claim here with a lease line before working.

## The gap (read from `crates/agent_mail/src/jobs.rs` at the filing tip)

Today any lane on any rig can submit, and the queue is submitter-blind:

- `sort_queue` orders by `(urgent, est tier, submitted_at, id)` — there is no per-submitter dimension anywhere in the sort key.
- `admit` walks that order and greedily fits Shared jobs into the remaining capacity: a single tenant submitting a steady stream (est-tiered, always at the queue head) keeps re-filling the rig; other tenants' jobs starve behind it with no census saying so.
- An Exclusive job is tenant-attributed nowhere: `rig status`, the tiered queue's panel flags (`no est` / `over est`), `fleet_web`, and `fleet-cache.json` all show jobs, never tenants — nobody can see WHO is holding the box.
- `--key` (the duplicate-run dedup, refereed by the orchestrator rig) is open membership: any submitter can join any key's shared run. Once partner tenants exist (sprint!303 T11/T12 put partner presses on dedicated per-game rigs), a cross-tenant key-join is a leak surface — a foreign tenant joins another tenant's run and shares its result semantics.

sprint!303 T10's law: **extend this queue, never build a parallel one** in seal-sprints/tools (or anywhere else).

## The ask — three rows, each independently gated

1. **Tenant field.** `JobSpec.tenant: Option<String>` + `rig run --tenant <name>`. Unset = the owner's first-party traffic — byte-identical submits today (the unarmed shape: no tenant means no quota, no fairness rank, no join restriction). Carried everywhere the job travels: the referee's key records, `move_job_local` (issue 085 re-homing), start/end lifecycle mail, `rig status`, the boss watchdog + `fleet-cache.json`, and `fleet_web`'s queue rendering.
2. **Per-tenant quotas.** Per-tenant caps enforced in `admit`: max concurrent RUNNING Shared jobs per tenant, and a max QUEUED share per tenant per rig (a tenant cannot park 40 queued jobs ahead of everyone's). Config home: per-rig rows in `~/.agent-mail/rigs.json` (the scheduler already reads it; no new daemon — agent-mail stays a std-only CLI). A Shared job from a tenant at its cap WAITS even when it fits. Exclusive stays quota-agnostic by nature (it takes the whole box) but gains tenant attribution in every surface above.
3. **Fairness check.** Anti-starvation inside a tier, deterministic and tie-pinned (the existing `submitted_at`/`id` tie rules stand): the sort key gains a per-tenant waiting-age rank UNDER the tier est key (e.g., the tenant whose oldest job has waited longest gets the next slot inside that tier), or an equivalent per-tenant round-robin within the tier — pick one, pre-register the order cells. Plus a standing census: one per-tenant `waited-vs-ran` line on `rig status` (the fairness claim must be observable, not asserted).

With tenants live, `--key` joins become same-tenant-only: the referee records the key's owner tenant; a cross-tenant join refuses TYPED (naming both tenants), never silently forks. This half is GATED on row 1 landing — until then `--key` behavior is unchanged.

## Constraints

- Std-only CLI; no daemon, no port (the crate's charter).
- Unset-tenant byte-identity: every existing queue order, admit decision, and referee record is bit-identical when no tenant is set (pinned by test).
- Determinism: the fairness rank is a pure function of the queue state; tie behavior pinned like the incumbent sort.
- Non-goals: tenancy is ACCOUNTING + FAIRNESS, not a security boundary (auth rides the rigs' SSH keys and sprint!303 T12's per-rig service accounts); no per-tenant GPU reservation policy until evidence asks for one.

## Tests

- Quota refusal arms (at-cap tenant waits; cap released on job end); queued-share cap arms.
- Fairness order cells: two tenants interleaving submits under one tier — the boost fires for the waited-longest tenant and the order stays deterministic; unset-tenant byte-identity over the whole sort+admit surface.
- Referee: cross-tenant join refusal + same-tenant join identity (after row 1).
- Surfaces: `rig status`, fleet-cache, fleet_web carry the tenant column; `move_job_local` carries the tenant; mail carries it.
- Malformed input: `--tenant` with junk/empty refuses at submit, never queues.

## Binary note (the fleet route)

The fleet installs agent-mail from its own clones (issue 085's note stands): `cargo build --release -p agent_mail` rides the orchestrator lane — amo first, then bmo/4090 per the binary route — before any rig enforces quotas or renders tenants.
