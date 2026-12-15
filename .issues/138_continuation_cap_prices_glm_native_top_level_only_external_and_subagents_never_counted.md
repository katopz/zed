# 138 — continuation cap prices GLM-native top-level threads only: external agents and subagents are never counted

**Status:** IN PROGRESS — filed 2026-12-15T02:56Z (zed lane @m3, owner directive 2026-12-15: "limit the agent cap only GLM aka zed native agent and dont limit subagent cap for all").
**Claimed:** zed-56@amo, 1797303360, expires 2026-12-15T14:00:00+00:00

## Premise

The continuation cap (i124, `max_active_continuation_threads`, default 3) exists to protect ONE budget: the GLM account's 5-hour usage window. But the census prices with no agent-kind discriminator — `AgentPanel::continuation_census` (`crates/agent_ui/src/agent_panel/fork.rs`) walks every root conversation view in every panel and `arm_signals` (`crates/agent_ui/src/auto_prompt/continuation_cap.rs`) prices `generating || chain_pending || fork_queued` against the cap for ALL of them. Two classes price against the wrong budget:

1. **External agents** — Claude Code verdict reviewers (`AgentPanel::external_thread_background`, plans 029/036), collab and custom ACP agents — are root conversation views. A generating reviewer occupies a GLM cap slot while billing a DIFFERENT account, and the box stands down under the fleet's continuation-cap law (AGENTS.md "Continuation cap stand-down") with zero GLM demand. Live shape 2026-12-15 02:44Z: m3 read `3 active / cap 3` and the overflow successor stood down while the queued work was GLM-owned.
2. **Subagents** — excluded today only INCIDENTALLY, by view structure: a subagent's `ThreadView` is hosted inside its parent's card (`conversation_view/subagent_card.rs`, `thread_view.rs` "hosted by a container that provides its own framing"), never a panel-level conversation view, so `conversation_views()` never sees one. Nothing in the census NAMES that law. Any future change that lets a subagent thread become a retained/active conversation view silently starts pricing them — and a fleet-level subagent cap would wall batch lanes (i274: ~30 subagents in one parent).

**Owner law (2026-12-15):** the cap prices **only GLM (Zed-native) top-level threads**. **Subagents are never counted and never capped, for every model** — their fan-out stays governed per-parent by the i122 per-lane stream cap alone. This issue writes both halves into the census as enforced invariants, not incidental structure.

**Live evidence (amo journal 2026-12-15T02:05Z, zed-56@amo):** `stop parked` + `sweep switched-off` at `6 active (+3 dormant) / cap 3`; the generating rows include Claude Code sessions `56a72bc8` and `8c5d7ecb`, so the box stood a GLM thread down while external agents filled the cap.

## The discriminators (both already in the tree)

- Native (GLM / "Zed Agent") vs external: `ThreadView::as_native_connection(cx)` (`crates/agent_ui/src/conversation_view/thread_view.rs`) — `acp_thread.connection().downcast::<agent::NativeAgentConnection>()`; `Some` = native, `None` = external/custom. The same fact at the agent level is `Agent::is_native()` (`crates/agent_ui/src/agent_ui.rs:569`).
- Subagent: `AcpThread::parent_session_id().is_some()` (`crates/acp_thread/src/acp_thread.rs:4057`) — the same predicate `ThreadView::is_subagent()` reads (`thread_view.rs:1613`). Covers native subagents AND ACP subagents (`subagent_association`).

**Price predicate:** `native connection && parent_session_id().is_none()`.

## Design — filter at the producer, every consumer inherits it

The filter goes at the census producer seam so all gates converge on the priced count with ZERO consumer changes:

- `armed_thread()` (`crates/agent_ui/src/auto_prompt/continuation_cap.rs`) returns `None` for (a) any thread with `parent_session_id().is_some()` and (b) any thread whose connection does not downcast to `NativeAgentConnection`. `AgentPanel::continuation_census` then lists only GLM top-level threads; `Census::active` / `active_count()` / `at_or_over_cap()` keep their arithmetic untouched.
- Consumers that inherit the law unchanged: the fork gate (`fork_admission`), the stop-time park (`park_stop_over_cap`), the cap sweep (auto-prompt off/on — it can no longer even SEE an external thread, so it can never toggle a Claude reviewer), the snapshot publish (`census_tick`, `~/.agent-mail/continuation_census.json`), `agent_mail::watch`'s wake-delivery admission and the boss re-fire gate (`read_fresh_snapshot` -> `active_count()`/`at_or_over_cap()`), and the handoff provenance line.

**The census must say what it skipped**, or a stand-down becomes unexplainable post-mortem ("the box parked at 3/3 — but a Claude reviewer was streaming; was that the cause?"): `Census` gains `excluded_external: usize` + `excluded_subagent: usize` (serde default), the excluded rows' titles join the gate journal lines (`continuation_census.log`), and `provenance_line()` appends `(+N external · M subagent not priced)` when either is non-zero. Dormant external/subagent armed rows count in the excluded numbers too (they are listed-but-unpriced today; after the filter they are excluded-and-counted).

## Tasks

- [ ] producer filter in `armed_thread()` + the pass-through in `AgentPanel::continuation_census`: skip subagents (`parent_session_id().is_some()`) and non-native connections, per the price predicate above
- [ ] `Census.excluded_external` / `excluded_subagent` counts + `provenance_line()` suffix + gate-journal exclusion rows (`crates/agent_mail/src/census.rs` + `continuation_cap.rs`)
- [ ] tests: (a) external reviewer Generating + 2 GLM actives -> a 3rd GLM continuation ADMITS; (b) external Generating alone -> everything admits; (c) a subagent `ThreadView` that reaches a conversation view (forced fixture) never prices; (d) excluded counts + provenance suffix roundtrip through the snapshot; (e) the sweep toggles no external thread (it observes none)
- [ ] assert the subagent exclusion as a LAW, not structure: a unit test pinning that a subagent-shaped `AcpThread` (parent set, native connection) is refused by `armed_thread` even if it somehow arrives as a conversation view
- [ ] stand-down law text: `~/.config/zed/AGENTS.md` + the fleet AGENTS.md cap paragraph redefine census `active` as **GLM-native top-level threads only; subagents unlimited for every model** (both boxes amo + m3)
- [ ] amend i124's decision row ("subagent streams are NOT counted") to cite this issue: the exclusion is now the producer-enforced price predicate, and the external-agent half is new law

## Non-goals

- No change to the i122 per-lane stream cap, the dormant/active split, the ±1 accepted race, or `cap == 0` unlimited.
- No fleet-wide cap summing (i124's open question stays open, unchanged).
- No subagent cap anywhere — this records the NEGATIVE law (never count, never cap), it adds no limit.
- No change to external agents' own behaviour (reviewers keep spawning; they just stop pricing against the GLM window).

## Related

i124/i127 (the cap + the active/dormant split), i122 (per-lane fan-out — the subagent-governing lane), i121 (awaited jobs), plans 029 + 036 (the Claude verdict reviewers — the external-thread class that motivated this), i274 (subagent batch lanes — what a subagent cap would have walled), `.docs/040` (the i135/i136/i137 scanner-legibility class — unrelated, cited only as the numbering neighbour).
