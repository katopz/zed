# Issue 131: once i118 hosts a view-less mail session, its sidebar row vanishes from its own group and loses its metadata title

**Status:** OPEN — P2 display defect, live on develop since 2026-12-10 (4 days) — three sidebar tests red at HEAD on amo, green on the no-rig-config boxes. Bisected to the exact commit; mechanism and fix direction below. Kin of i129 (status-truthfulness family) and i118 gap 7 (the hosting change that broke it).

## The contract that broke (pre-i118, all three green)

`test_view_less_session_hosted_elsewhere_spins_its_own_group`, `test_view_less_session_shows_running_then_completed_from_the_mail_registry`, `test_view_less_thread_error_clears_on_its_next_turn` (crates/sidebar/src/sidebar_tests.rs): a session no panel view owns — kept alive by a mail pin — renders from its poller snapshot, routed by its SAVED thread metadata: the row lives in the group that lists its thread (`route_viewless_infos`), carries the metadata title, and spins while the snapshot says generating. i092's contract: "the mail registry carries its transitions and they must repaint the row like a view-attached thread's".

## Bisect (amo, this box — runs the tests against a live ~/.agent-mail rig config)

- passes `2dd6751e26` (docs(118) gap 6, 2026-12-10 10:55)
- **fails from `2420a8b1ef`** — `fix(agent_ui): host a background view for view-less mail-driven sessions so their stops reach auto_prompt (i118 gap 7)`, 2026-12-10 11:03 — and every later tip incl. current develop
- intermediate sidebar commits clean: 79dca5d726, c4b1eba8bb, d1c67c8e05, c0c12cb850 all green; d15b72c215 (12-10 19:21) red

Repro: `cargo test -p sidebar --lib test_view_less` on a box with a live agent-mail rig config (amo red ×3; subagent B's round-trip showed green on a config-less box — the panel's mail poller/subscription only arms with a rig config, which is why CI-style boxes never saw it).

Observed failure (first test): the sidebar lists `["v [host-project]", "  New Zed Agent Thread", "v [other-project]"]` — the "Woken Elsewhere" row is GONE from its metadata group (other-project), and an untitled, idle row appears under the host project.

## Mechanism (traced, one link inferred — marked)

1. i118's hosting sweep (`AgentPanel::host_view_less_mail_sessions`, agent_panel/fork.rs, driven by the MailInboxes subscription) parks a background `ConversationView` for every mid-turn session of its native agent that no view owns — exactly the sessions the three tests simulate.
2. The sidebar's `all_thread_infos_for_workspace` (sidebar.rs ~9145) picks the hosted view up as a LIVE info: `title` comes from the LIVE thread (`thread.title()` → the default "New Zed Agent Thread"), status from the live `AcpThread`, group = the host workspace. `is_retained_thread` already marks it background, but the metadata title is never applied to this info.
3. The panel's own poller republishes `MailInboxes.live` from `self.sessions` (agent_mail_bridge.rs `publish_mail_inboxes`), overwriting the test's snapshot with the real state (`generating: false` — the hosted thread is idle in the test; live title). [Inferred link: the exact overwrite that drops the viewless row from the metadata group at render time is not pinned — `route_viewless_infos` still routes by metadata, so either the republished snapshot beats the test's publish, or the two infos race in the rebuild order. A claiming lane should confirm with a debug print or a targeted probe first.]
4. Net: one session, two competing infos — a live (host, untitled, idle) one and a viewless (metadata group, titled, running) one — and the visible outcome is the live one; the metadata-grouped row vanishes.

## Why it is a real defect, not test rot

i118 made hosting the NORM: every mid-turn mail-driven session gets a background view. So in production, every such session's row (a) re-titles to the live thread's default ("New Zed Agent Thread") instead of its persisted metadata title, and (b) regroups under whichever project happened to host it — the row the owner knew ("Woken Elsewhere" under its own project) is unreachable by title or group. Same "the culprit is unreachable" class i129 named. The status side may legitimately prefer the live thread (snapshot and live thread share the same `AcpThread` in production, so they agree there — only the test's fake divergence makes them fight), but title/group must come from the persisted metadata.

## Fix direction

- One row per session, composed not raced: when a view-less session is HOSTED (retained background view), the sidebar should render live STATUS from the hosted view but keep TITLE and GROUP from the thread metadata (`ThreadMetadataStore` by session — the same truth `route_viewless_infos` already uses). Cheapest cut: in `all_thread_infos_for_workspace`, for retained views with a session id, take `title` from the metadata store when it has one; and make `route_viewless_infos`'s metadata routing win over the host-workspace grouping for that same session (skip the live info in the host group when the metadata group routed it, or merge the two infos cross-group the way `merge_live_infos` does within a group).
- Then update the three tests to the hosted contract: publish generating → hosting happens (run_until_parked) → assert the row still lists under its metadata group, with its metadata title, spinning; the host header stays still. Add one new test: a hosted session keeps its metadata title (the i131 regression).
- The green-on-config-less-boxes split means the panel-hosting subscription needs the rig config; keep the tests deterministic — they already drive `publish_mail_inboxes` directly, so the fix should not depend on the live poller.

## Repro

```
cargo test -p sidebar --lib test_view_less     # on amo (live rig config): 3 red
git checkout 2dd6751e26 && cargo test -p sidebar --lib test_view_less   # green
git checkout 2420a8b1ef && cargo test -p sidebar --lib test_view_less   # red — the break
```

**Claimed:** zed-9df24eb6@amo, 1797213800, expires 2026-12-16 — the filing lane bisected it to 2420a8b1ef and owns the i129 sidebar-status family this defect sits in; fixing now.
