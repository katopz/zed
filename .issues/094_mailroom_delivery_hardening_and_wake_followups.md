# Issue 094 — mailroom delivery hardening + the follow-ups the 089/090 fixes surfaced

**Status:** OPEN — filed 2026-12-03 by zed-38fc5058@amo during the fix-all-issues lane (089/090 landed in `3c62f26de9`). Rows A + B LANDED 2026-12-03 (see the sections); rows C/D remain open — C needs a decision (verdict lane), D is a design change.
**Claimed:** zed-38fc5058@amo, 1796394000, expires 2026-12-05T00:00:00+00:00 — rows A + B; both landed. C/D unclaimed (C: decision first; D: fresh-context lane).

## A. Mailroom per-row tolerance (from the 090 lane's report, verified reads) — DONE

- [x] `Mailroom::claim`: a row that fails to parse after its rename is renamed BACK to `new/` (loud line) and the loop continues — the old behavior propagated the parse error and aborted the batch, leaving every earlier rename claimed but never delivered. A non-NotFound rename error now skips-and-logs instead of aborting the other inboxes' claims.
- [x] `Mailroom::scheduled` + `peek`: lenient per-row reads (skip-and-log, bad row stays on disk) — one corrupt row used to fail the whole inbox, which through the arm leg read as "nothing is armed" and unpinned live threads. Both now return `Vec<Envelope>` directly (no Result); all callers updated.
- [x] `Mailroom::scheduled_inboxes()` public API (sorted, broadcast `_all` + `_any` excluded) replaces the bridge's layout read (`agent_mail_bridge.rs`'s local fn deleted).
- [x] Tests: `a_corrupt_envelope_never_blinds_claim_to_its_neighbors` (good mail still delivered, corrupt row stays visible in new/ across re-claims; mutation-checked), `corrupt_rows_are_skipped_by_peek_and_scheduled_not_failed_as_a_batch`, `scheduled_inboxes_lists_parked_inboxes_sorted_without_the_broadcast`. 177 agent_mail / 871 agent green, clippy clean.

## B. Parked threads keep their view (from the 089 lane's report) — DONE

- [x] `crates/agent_ui/src/agent_panel/fork.rs` `is_thread_evictable`: returns `false` for `acp_thread.is_waiting_for_mail()`, so a parked thread keeps its ConversationView (eviction was one of 089's three root causes; the registry-snapshot rendering covers it, but the direct path is better when the view exists). `test_waiting_for_mail_thread_not_cleaned_up` pins it, mutation-checked: disabling the guard fails the test, and clearing the flag restores cleanability.

## C. External ACP (Claude) threads and the mail bridge — needs a decision before code

- [ ] Nothing registers external ACP sessions (Claude via `agent_servers`) in any `NativeAgent`, so the poller never claims their mail and `lookup_saved_threads` only searches the in-process store. The owner's fleet runs Claude lanes heavily (075/080/082 lineage is native-lane machinery). Decide: route external-agent mail through `ThreadMetadataStore`/per-agent connections (how does a Claude thread's inbox name bind to its ACP session across restarts?), or declare external lanes out of the mail-wake contract and document it. Investigate before implementing; the wrong binding would double-deliver.

## D. Restart/window-close delivery (from the 090 lane's report)

- [ ] Cold-start host relies on `home_project`, which sets only when a native connection is created. A window reopened with no native thread started still has no host — the `[stall]` log names it now, but a due wake still won't deliver until a native thread exists. Consider: the zed-wake launch path (or the first poller tick) could seed a host project without a user-visible native thread. Real app restart/window close variants are untested (090's test covers view close only).

Related: 089, 090, 075, 080, 082 (lineage in the bridge comments), 092.
