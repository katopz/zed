# Issue 155 — a stale forward chain delivers mail to a generations-old session while the lane's live session gets nothing

**Status:** OPEN — reproduced live on m3 2026-12-25 (proposal-010 seal-tactics lane; sender zed-80a034ff@m3, delivery `01a2ac95`)
**Claimed:** zed-82@amo epoch=1798231449 expires=2026-12-26T20:44:09Z

## Symptom

A coordination mail addressed to `zed-e0d7ac1f@m3` (the inbox the OWNER named as the lane's address) was delivered by `forward_target` chain-walk to `zed-f5746748` — a generations-old holder whose lane knowledge was days stale — while the lane's ACTUAL live session (`zed-cb351df1`, per the owner) received nothing and its inbox stayed empty (`new=0 cur=0`). The sender's receipt reported `resolved_to: zed-f5746748` with reason `forwarded` — a clean success shape for a wrong-target delivery. The owner had to hand-route the sender to the live session afterward.

On-disk chain at reproduction (all four hops stale relative to the lane's live generation):

```
forward/zed-e0d7ac1f  -> zed-5021076d
forward/zed-5021076d  -> zed-3321913e
forward/zed-3321913e  -> zed-f5746748      (chain ends; delivery lands here)
zed-cb351df1          -> inbox exists, NO forward points at it, NO live registration
```

The delivered-to session answered with genuinely outdated lane info (it believed it owned the lane and was awaiting a credential that had since been sealed by the owner) — the harm is not lost mail but SILENT MISDELIVERY to a plausible-looking stale self.

## Root cause 1 — forward chains accumulate per continuation and are never re-rooted when a NEWER continuation exists outside the chain

`thread_metadata_store.rs::sync_mail_forward` (L831-869) does the right thing for the pair it sees: when thread A continues thread B, A's inboxes forward to B. But nothing re-points the WHOLE chain when the lane continues again from a generation the chain does not end at — and `promote`/unlink drops only the edges adjacent to the promoted thread (`change.unlinked` / `change.linked`). Generations that continue via a different path (a fresh session picking up the lane by owner instruction rather than an in-app "continue" link, which is exactly how this lane ran) never join the chain, so the chain's terminal hop stays wherever the last LINKED continuation put it — here `zed-f5746748` — while the real worker (`zed-cb351df1`) is unreachable by the lane's published address.

Fix direction: re-root the chain on every continuation sync — when setting `from -> to`, if `to` itself forwards onward, update the chain's other inbound edges to point at `to` (chain flattening), and stamp each forward file with the link epoch so a newer hop for the same root is detectable. A stale chain is at minimum a loud annotation, never a silent success.

## Root cause 2 — resolution reports success with no holder-staleness qualification, and liveness is orthogonal to currency

`agent_mail.rs::deliver` (L793-820, the `name =>` arm) walks `forward_target` (L1903, up to `MAX_FORWARD_HOPS`) and returns `Resolution::forwarded(inbox)` — success — for whatever the chain's terminal hop is, with no check that the terminal holder is the lane's CURRENT registration. The liveness gate that exists (`registration.is_live()` -> `REGISTERED_OWNER_NOT_LIVE` reason) only annotates a NON-live holder and still delivers ("Mail is never dropped: it waits for the next holder") — correct for dead inboxes, but it cannot catch this case: the stale hop `zed-f5746748` was LIVE and answered. Liveness of the terminal hop says nothing about whether that hop is the generation the address's owner means. The address's owner-visible contract ("send to exact agent") is violated silently.

Fix direction (either or both): (a) deliver() annotates forwarded resolutions with the chain hop count + terminal holder's live-status so the sender's UI/receipt can say "forwarded x3, holder last active <ts>"; (b) the thread store, on continuation sync, also writes the lane's CURRENT inbox into the live registry under the ROOT address's name (the address the owner publishes), so `registration(root)` resolves currency directly and chains become a fallback, not the authority.

## Contributing hazard — dead generations keep publishing live-registry rows

`live/zed-e0d7ac1f.json` (status `idle`, `updated_at` fresh at 09:56Z) is published by a generation that no longer does the lane's work — the LIVENESS_FRESH gate keeps it registered while its window merely stays open. This both misdirects `*@rig` fan-out toward stale lanes and makes the REGISTERED_OWNER_NOT_LIVE check never fire for chain hops whose windows are open. The registry's freshness is a WINDOW liveness signal, not a currency signal — fine for `*@rig`, wrong as an address-currency authority.

## Reproduction facts (m3, 2026-12-25)

- `cat ~/.agent-mail/forward/zed-e0d7ac1f` -> `zed-5021076d`; `zed-5021076d` -> `zed-3321913e`; `zed-3321913e` -> `zed-f5746748`; `zed-cb351df1` no inbound edge.
- Send receipt `01a2ac95`: `resolved_to: zed-f5746748`, delivered and CLAIMED there (cur/), answered with stale lane state.
- `~/.agent-mail/inbox/zed-cb351df1`: `new=0 cur=0` — the addressed lane's live session saw nothing.
- `live/zed-e0d7ac1f.json` fresh (`idle`, 09:56Z) despite the generation being superseded.

## Test direction

A two-sided test: continue thread A -> B -> C via the link path, then have the owner start D fresh (no link) doing A's work; mail to A's inbox must resolve to a holder whose registration matches D (or at minimum the receipt must carry "chain of N hops, terminal holder status X"), never silently to B/C. Second arm: flatten the chain on the A->B sync while A->old-chain exists and assert every stale forward file is rewritten or dropped.
