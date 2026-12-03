# Issue 094 — mailroom delivery hardening + the follow-ups the 089/090 fixes surfaced

**Status:** OPEN — filed 2026-12-03 by zed-38fc5058@amo during the fix-all-issues lane (089/090 landed in `3c62f26de9`; the agent_mail-side leftovers below were out of that slice's write scope). Row B LANDED 2026-12-03 (same session); rows A/C/D remain unclaimed — fresh-context lane preferred.

## A. Mailroom per-row tolerance (from the 090 lane's report, verified reads)

- [ ] `Mailroom::claim` (`crates/agent_mail/src/agent_mail.rs`): `read_envelope` failing on ONE file returns `Err` for the whole inbox batch AFTER earlier files were already renamed into `cur/` — those are lost (claimed but never delivered). Should skip-and-log the bad file and continue with the rest.
- [ ] `Mailroom::scheduled`: one unparseable `later/` row fails the whole inbox. Should return per-row results.
- [ ] The bridge currently works around both by listing `later/` via `mailroom.home()` (`scheduled_inboxes` in `crates/agent/src/agent_mail_bridge.rs`), which couples the bridge to the `inbox/<name>/later` layout. A public `Mailroom::scheduled_inboxes()` is the proper home; move the logic into agent_mail and have the bridge call it.
- [ ] Test: one corrupt envelope in an inbox with two good ones — both good ones deliver; the corrupt one is logged and left in place; `scheduled` returns the good rows.

## B. Parked threads keep their view (from the 089 lane's report) — DONE

- [x] `crates/agent_ui/src/agent_panel/fork.rs` `is_thread_evictable`: returns `false` for `acp_thread.is_waiting_for_mail()`, so a parked thread keeps its ConversationView (eviction was one of 089's three root causes; the registry-snapshot rendering covers it, but the direct path is better when the view exists). `test_waiting_for_mail_thread_not_cleaned_up` pins it, mutation-checked: disabling the guard fails the test, and clearing the flag restores cleanability.

## C. External ACP (Claude) threads and the mail bridge — needs a decision before code

- [ ] Nothing registers external ACP sessions (Claude via `agent_servers`) in any `NativeAgent`, so the poller never claims their mail and `lookup_saved_threads` only searches the in-process store. The owner's fleet runs Claude lanes heavily (075/080/082 lineage is native-lane machinery). Decide: route external-agent mail through `ThreadMetadataStore`/per-agent connections (how does a Claude thread's inbox name bind to its ACP session across restarts?), or declare external lanes out of the mail-wake contract and document it. Investigate before implementing; the wrong binding would double-deliver.

## D. Restart/window-close delivery (from the 090 lane's report)

- [ ] Cold-start host relies on `home_project`, which sets only when a native connection is created. A window reopened with no native thread started still has no host — the `[stall]` log names it now, but a due wake still won't deliver until a native thread exists. Consider: the zed-wake launch path (or the first poller tick) could seed a host project without a user-visible native thread. Real app restart/window close variants are untested (090's test covers view close only).

Related: 089, 090, 075, 080, 082 (lineage in the bridge comments), 092.
