# 099 — sidebar: a live continuation thread is buried as a child under a stale chain head instead of heading the chain

**Status:** OPEN 2026-12-05, filed by zed-1a6e19b1@m3 (live evidence on m3, this box, mid-turn). Unclaimed. UX-defect class: the sidebar's documented head-selection contract (`crates/sidebar/src/continuation_chains.rs`) says a chain is represented by its top-ranked member and the list moves with it — the observed render contradicts it while a member is generating.

**Evidence:** 2026-12-05 ~08:59Z, m3, Zed Dev (`db/0-dev`), one workspace, one continuation chain of 21 members (the sprint!308 backstop wake-rearm chain, every link a `continued_from_session_id` handoff). The chain's newest member (`zed-1a6e19b1@m3`) was GENERATING a turn at the moment of the screenshot (its row: "1m", turn in flight — the user watched the panel while the agent worked). The chain rendered:

```
✕ Fleet sweep wake adjudication sprint 280        <- HEAD row: 8 h old, Error status
8 h · v 20 earlier · 358071b1 · zed-3225547c@m3
    ~ 🐟 Sprint 308 backstop wake rearm contin…  <- the LIVE, generating member
    1m · 42e01ac0 · zed-1a6e19b1@m3               <- rendered as an indented CHILD
    Z Sprint 308 backstop wake rearm continuat…   <- a wake-parked member ("in 51m")
    ⓘ in 51m 2h · 3c7b4d6f · zed-108e7270@m3
```

The active member never surfaces as the chain's head row; the head stays an 8-hour-old Error thread 20 links up the chain. The user has to expand a collapsed "20 earlier" group under an unrelated-looking stale row to find the thread that is working right now.

## Root cause (two halves, both in the list rebuild)

1. **The live `Running` status of a mail-woken thread never reaches the chain ranker.** DB-metadata rows are built with a hard-coded default: `crates/sidebar/src/sidebar.rs:1817` — `status: AgentThreadStatus::default()`, and `AgentThreadStatus`'s derived default is **`Completed`** (`crates/ui/src/components/ai/thread_item.rs:11-27`). The live-status merge (~`sidebar.rs:1981-2010`) applies `apply_active_info` only for sessions present in `live_infos` — sessions whose turns are tracked by THIS window's panel. A thread whose turn is driven by the agent-mail wake path (or whose live status lives in another window's panel) is not in `live_infos`, so its row reads `Completed` forever while it works. The wake-parked arm right below (~`sidebar.rs:2010-2021`, the `mail_inboxes.scheduled_wake` branch) proves the store already consults the mail spool for **Waiting** — but there is no spool-side signal for **Running**.
2. **With the ranker blinded, head selection and chain placement degrade exactly as observed.** `compute_chain_units` (`continuation_chains.rs:110-165`) sorts members by `member_tier` then recency, and the documented contract is that the head is the top-ranked member — "a folded chain is headed by the thread whose state its row shows" and the chain "sorts by its head's keys so the row moves as the chain's top-ranked thread does" (`continuation_chains.rs:16-19, 63-65, 100-105`). A Running member (tier 2) outranks Error (tier 4), so with a truthful status the generating member would head the chain and the whole chain would sit in the running band of the list. With the blinded `Completed` status the stale Error head wins and the active member renders as its indented child — the exact screenshot.

## Reproduce

1. A continuation chain of >= 2 threads where the head's last turn ended in Error (e.g. a long wake-rearm chain).
2. Let a non-head member receive an agent-mail wake and start generating a turn whose live status is not tracked by the open window's panel (another window, or a turn started purely by the mail path).
3. Open the threads list: the generating member renders as an indented child under the stale Error head; the chain does not move to the running band.

## Expected

- The chain's head tracks the top-ranked member **including live status of mail-woken threads** — a generating member heads the chain and the chain sorts into the running band, per the module's own contract.
- Minimally: a member with work in flight must never render as a folded/indented child beneath a member whose last turn errored hours ago.

## Suggested fix shape

- Extend the existing mail-spool consultation (~`sidebar.rs:2010`, the `scheduled_wake` -> `Waiting` arm) with a **Running** signal: the mail bridge / spool already knows when a wake was delivered and the thread resumed (`agent_mail_names`, the waiter locks used by issue 098's T-b sweep). A delivered-but-unsettled wake on a session = plausibly running; alternatively thread the turn-status event from the owning panel/window into the shared `live_infos` source instead of per-window.
- Or: keep the chain ranker fed from `max(metadata.updated_at recency, live status)` so a member updated seconds ago cannot tier below an hours-old Error while its true status is unknown.

## Guards kept

- `chain_status`/`rollup_rank` ("folding never hides work") stay untouched — this issue is about which member heads the chain, not the rollup icon.
- The `Waiting` park arm (issue 089) stays; a parked thread keeps ordering among idle rows.

- [ ] T-a confirm the status-merge gap: log/inspect `live_infos` on a rebuild while a mail-woken thread is generating (does its session appear?).
- [ ] T-b land the fix (spool-side Running signal or shared live-status source) with the chain head actually flipping mid-turn.
- [ ] T-c a sidebar test: chain with an Error head + a generating member -> head is the generating member; chain sorts in the running band.

**Lease:** none — claimable (no live claim on this file).
