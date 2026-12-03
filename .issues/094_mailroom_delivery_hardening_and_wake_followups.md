# Issue 094 — mailroom delivery hardening + the follow-ups the 089/090 fixes surfaced

**Status:** OPEN — filed 2026-12-03 by zed-38fc5058@amo during the fix-all-issues lane (089/090 landed in `3c62f26de9`). Rows A + B LANDED 2026-12-03 (`496de7cd6f`, `79e37fb0d0`); row C DECIDED 2026-12-03 (Route B, Claude verdict AGREE — decision recorded in the section); row D remains open (fresh-context lane).
**Claimed:** zed-38fc5058@amo, 1796394000, expires 2026-12-05T00:00:00+00:00 — rows A + B + the C decision; all landed/recorded. D unclaimed (fresh-context lane; C's follow-up (ii) gates on it).

## A. Mailroom per-row tolerance (from the 090 lane's report, verified reads) — DONE

- [x] `Mailroom::claim`: a row that fails to parse after its rename is renamed BACK to `new/` (loud line) and the loop continues — the old behavior propagated the parse error and aborted the batch, leaving every earlier rename claimed but never delivered. A non-NotFound rename error now skips-and-logs instead of aborting the other inboxes' claims.
- [x] `Mailroom::scheduled` + `peek`: lenient per-row reads (skip-and-log, bad row stays on disk) — one corrupt row used to fail the whole inbox, which through the arm leg read as "nothing is armed" and unpinned live threads. Both now return `Vec<Envelope>` directly (no Result); all callers updated.
- [x] `Mailroom::scheduled_inboxes()` public API (sorted, broadcast `_all` + `_any` excluded) replaces the bridge's layout read (`agent_mail_bridge.rs`'s local fn deleted).
- [x] Tests: `a_corrupt_envelope_never_blinds_claim_to_its_neighbors` (good mail still delivered, corrupt row stays visible in new/ across re-claims; mutation-checked), `corrupt_rows_are_skipped_by_peek_and_scheduled_not_failed_as_a_batch`, `scheduled_inboxes_lists_parked_inboxes_sorted_without_the_broadcast`. 177 agent_mail / 871 agent green, clippy clean.

## B. Parked threads keep their view (from the 089 lane's report) — DONE

- [x] `crates/agent_ui/src/agent_panel/fork.rs` `is_thread_evictable`: returns `false` for `acp_thread.is_waiting_for_mail()`, so a parked thread keeps its ConversationView (eviction was one of 089's three root causes; the registry-snapshot rendering covers it, but the direct path is better when the view exists). `test_waiting_for_mail_thread_not_cleaned_up` pins it, mutation-checked: disabling the guard fails the test, and clearing the flag restores cleanability.

## C. External ACP (Claude) threads and the mail bridge — DECIDED (Route B) 2026-12-03

- [x] **DECIDED: Route B — the hooks own the wake for live external sessions; dead external sessions are out of the bridge contract for now.** Claude-verdict AGREE round 1 (reviewer session `b3fef1d1`, claude_code+advisor, 2026-12-03): `Mailroom::claude_hook` (`agent_mail.rs:1338`) already wakes a LIVE Claude session via the async+asyncRewake `Stop` hook (blocks until mail is claimable, exits 2, resolves session name/id/aliases so mail to an earlier session name still lands) — the "parks forever" premise was wrong for live sessions. Route A (bridge routes external mail) REJECTED with a stronger reason than the design cost: the hook path and a bridge claim would RACE on the same inbox. Corrections: (i) Zed-hosted ACP Claude sessions loading the user's `~/.claude` hooks is UNVERIFIED; (ii) the reviewer found no `claude_session.rs` in agent_servers (the 067-era path differs); (iii) the timed-wake law wording lives in the owner's personal AGENTS.md (owner-owned file — carried as a watch item below, not edited).
- [ ] **Follow-up (i) — verification item:** confirm a Zed-hosted ACP Claude session loads the asyncRewake `Stop` hook and actually WAKES on a `deliver_at` mail (real-boot test asserting the session wakes, not just that mail is claimed). Needs a real app run, not code.
- [ ] **Follow-up (ii) — dead-session relaunch:** a due wake with the external lane's process dead (app quit/crash/reboot) has no launcher — the external-lane equivalent of `zed_wake`, gated on row D's host seed landing first.
- [ ] **Watch item (owner-owned file):** the personal AGENTS.md timed-wake law should say which mechanism wakes which lane class (hooks for live external sessions, bridge for native). Per the `.docs/038` precedent (048's fyi row), owner-owned files are carried, not edited, by agents.

## D. Restart/window-close delivery (from the 090 lane's report)

- [ ] Cold-start host relies on `home_project`, which sets only when a native connection is created. **Verified structure (2026-12-03, pre-claim investigation):** `set_mail_home_project` is called ONLY from `NativeAgentServer::connect` (`native_agent_server.rs:47`), and `Agent::NativeAgent.server()` (`agent_ui.rs:595`) mints a NEW `NativeAgentServer` per call — so NativeAgents (and their pollers) exist per CONNECTION-CREATING thread, not per workspace; a window reopened with zero native threads has no poller at all, and `Mailroom::claude_hook`'s promoted mail just sits until one starts. The `[stall]` log names it now. Two candidate shapes, decide before coding:
  - **(a) Panel-level eager connection:** when an AgentPanel attaches to a workspace, start a native connection purely to host wakes (host project seeds via the existing `connect` path; the poller comes up with it). Cost: a connection per workspace window even when unused, plus cleanup-on-window-close, and the `MailInboxes.live_elsewhere` dedup must treat these host-only agents like any other poller (the machinery exists — claims are atomic renames, so worst case mail lands once).
  - **(b) Resume-without-agent:** resolve saved threads from `ThreadMetadataStore` and attach them to a lazily created connection at resume time. Cleaner liveness story, bigger redesign of the resume path (Route-A-adjacent).
  - Real app restart/window close variants are untested (090's test covers view close only). C's follow-up (ii) (dead-external-session relaunch) gates on this row landing a host seed.

Related: 089, 090, 075, 080, 082 (lineage in the bridge comments), 092.
