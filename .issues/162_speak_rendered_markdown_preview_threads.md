# 162 — Speak the rendered markdown — speaker icon + "Speak" context menu in markdown preview and agent threads (consumes `react speak`; blocked by riir-react 004)
**Status:** IN PROGRESS — consuming riir-react `.issues/004_speak_voice_lane_cli.md` (`react speak "text"` / `--stdin`, which consumes riir-infer `.issues/1392_tts_voice_substrate_ane.md`, the TTS substrate). Filed 2026-12-30 (m3, owner ask: "add speak icon in thread or previewed md ... read it either whole previewed md (not reading tag but read rendered) or select and right click to read ... rn it has Copy/Copy as MD menu item, need speak option there").
**Claimed:** codex-speak@amo, 1798621856, expires 2027-01-01T08:00:00Z

## Ask

1. **Speaker icon** — a NEW hover affordance (there is no preview toolbar today; see the reality check below) beside the markdown preview content and on agent-thread assistant messages. Click = read the WHOLE **rendered** content aloud; second click = stop.
2. **"Speak" context-menu entry** beside the existing entries in both surfaces:
   - `crates/markdown_preview/src/markdown_preview_view.rs` (~L2063 region — the menu currently builds ONLY when a link or a selection was captured)
   - `crates/agent_ui/src/conversation_view/thread_view.rs` (~L8957 region — the thread message menu's Copy / Copy as Markdown rows)
3. **Speak selection** — with a selection active, speak the SELECTED rendered text (right-click already captures it).

## Rendered, not source — the honest current state

- **Selection speak: the plumbing EXISTS.** `capture_for_context_menu` (`crates/markdown/src/markdown.rs` ~L1183) captures `context_menu_selected_text` from **`RenderedText::text_for_range`** (rendered — what the plain `Copy` entry consumes) beside `context_menu_selected_markdown` (rebalanced source — what `CopyAsMarkdown` consumes). A `SpeakSelection` action consumes the SAME capture; both menus already plumb it (`markdown_preview_view.rs` ~L2059, `thread_view.rs` selection entries).
- **Whole-content speak: the plumbing does NOT exist yet.** `RenderedText`/`text_for_range` are private to `markdown.rs` and exist only after layout; `MarkdownElement::rendered_text` (~L1821) and `on_render` are `#[cfg(any(test, feature = "test-support"))]` and draw-based — NOT a production accessor.
- **Preview menu gate:** the preview right-click menu early-returns `None` when there is no link AND no selection (~L2063) — a whole-preview Speak row never shows until that gate is extended.
- **Threads hazard:** `get_agent_message_content` (`thread_view.rs` ~L8976) joins `AssistantMessage` entries/chunks via `to_markdown` — that is SOURCE text; reusing it for speak would read the markup aloud.

**New task — the one real piece of engine work:** a production rendered-text accessor in the `markdown` crate, layout-INDEPENDENT, projected from the parsed markdown events (not from a draw pass), exposed for whole-content speak and covering MULTI-CHUNK thread messages (the join site above switches from `to_markdown` to it for speak). The rendered projection already excludes markup (the `<br>` test at ~L7329) — reuse its semantics; never strip markdown strings by hand. Design note at accessor time: decide how code blocks, tables and image alt text are spoken — a long code block read aloud is technically rendered but probably not what the listener wants; record the choice in the accessor's unit tests. Then: the preview menu gate gains the Speak row (present whenever rendered content is non-empty, selection or not), and the whole-content actions consume the accessor.

## Actions

Join the `actions!` block beside `Copy` / `CopyAsMarkdown` (`markdown.rs` ~L575): `SpeakSelection` (consumes the existing captured rendered selection) and `SpeakContent` (consumes the new accessor for the element/preview/thread message under the menu or icon). Handlers beside `copy_as_markdown` (~L1169); registration beside the `on_action` at ~L3491.

## Backend seam — the CLI; zero audio code in zed

No TTS exists in this tree today (verified: `rg "avspeech|text_to_speech|speech_synthes"` over `crates/` = zero hits). Keep it that way:

- New setting, e.g. `markdown.speak_command` (the thread view may alias the same row): default `["react", "speak", "--stdin"]`. `react` is NOT on PATH by default — riir-react 004 carries the install task; until then the default command hits the missing-binary path below.
- Speak = spawn the command, write the text to stdin, retain the child handle; Speak/stop again = kill the child; **the child is also killed when the preview view or the thread closes** (no orphaned speakers). Missing binary OR a non-zero exit (a `voice`-off `react` refuses loudly — react 004) = one status toast naming the setting + no-op (never a panic, never a silently dead menu item); a zed-initiated stop/close kill is not an error.
- Rationale: the substrate (`react speak`) is private-stack (riir-infer -> riir-react); this fork's origin is `katopz/zed`. The CLI seam keeps the fork rebase-able against upstream; the generic `speak_command` setting is the only piece worth upstreaming later (separate decision, out of scope here).

## Touchpoints (verified this session)

- `crates/markdown/src/markdown.rs` — `SpeakSelection` / `SpeakContent` actions + handlers + registration; the NEW layout-independent rendered-text accessor (the engine half of this issue)
- `crates/markdown_preview/src/markdown_preview_view.rs` — menu build gate (~L2063) + a new speaker-icon affordance (the L1202 `CopyButtonVisibility` row is the CODE-BLOCK copy button, not a toolbar — it is naming precedent only, not the mount point)
- `crates/agent_ui/src/conversation_view/thread_view.rs` — menu row (~L8957) + per-message affordance + the `get_agent_message_content` join site (~L8976) switching to the accessor for speak
- menu-enumeration tests: `crates/agent_ui/src/conversation_view.rs` L12637/L12702 (`MENU_ITEM-Copy as Markdown` rows — extend)

## Gates

- [ ] Menu tests extended (new MENU_ITEM rows for Speak / Speak Selection); accessor unit test: multi-chunk thread message renders to plain text with no markdown syntax in the output.
- [ ] Manual: preview right-click Speak reads rendered text (no markdown syntax spoken); thread message Speak reads the message; Speak Selection reads the selection; second press stops; closing the view/thread kills a running speak; binary missing = toast + no-op.
- [ ] Upstream-rebase cost bounded: diff confined to the touchpoints above + one settings row.
