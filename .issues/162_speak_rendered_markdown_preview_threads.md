# 162 — Speak the rendered markdown — speaker icon + "Speak" context menu in markdown preview and agent threads (consumes `react speak`)
**Status:** FIXED AND INSTALLED ON M3 — 7c3043894b plus a99a0663f8. Waiting on the owner: restart Zed on m3, then the live click check below.
**Lease closed:** zed-89@amo, 1798728811, expires 2027-01-01T02:53:31Z
**Lease closed:** codex-speak@amo, 1798621856, expires 2027-01-01T08:00:00Z
**Lease closed:** codex-2c68f1f15b3d@amo, 1798622870, expires 2027-01-01T08:27:50Z
Taken over on the owner's direct request. That lane's live check (job `01a2c648`) failed with exit 101, the notice had no inbox to land in, and the lane has been idle since 2026-12-30 16:29 +07.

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

- [x] Menu tests extended (new MENU_ITEM rows for Speak / Speak Selection); accessor unit test: multi-chunk thread message renders to plain text with no markdown syntax in the output.
- [ ] Manual, in the restarted m3 app: preview right-click Speak reads rendered text (no markdown syntax spoken); thread message Speak reads the message; Speak Selection reads the selection; second press stops; closing the view/thread kills a running speak; binary missing = toast + no-op.
- [x] Changes confined to the named crates, shared Markdown speech helper, user setting and workspace dependency wiring.

## Implementation and verification (2026-12-30)

The preview and assistant response share the user-only `markdown_preview.speak_command` argv setting.
It defaults to `["react", "speak", "--stdin"]`. Use the absolute executable path if the GUI lacks
the Cargo bin directory on PATH. Project settings cannot override the command. Each view owns
one cancellable task with a kill-on-drop child. Stop applies to the entire view.

Whole-content speech parses each Markdown chunk independently and reads inline code, image alt
text and table cells. It skips code blocks, raw HTML blocks, metadata, non-text attachments
and assistant thoughts. Selection speech follows the rendered Copy capture.

Eight distinct targeted tests passed across two runs on amo, including the preview menu without
a selection, message and thinking selections, multi-block join, literal stdin, failure paths and
the Darwin child kill/reap test. Clippy passed for markdown, markdown_preview and agent_ui libraries.
The preview test linker warned about compact unwind table size. The automated tests do not
establish audible playback or cancellation through a live editor.

## Follow-up fixes and m3 install (2026-12-31)

`a99a0663f8` fixes three faults the first round of tests did not cover:

- The default command could not resolve on m3, whose login shell PATH lacks `~/.cargo/bin`. The default now falls back to `~/.cargo/bin/react`. An explicit `speak_command` is used as written.
- Leaving a thread kept its view in `retained_threads`, so the voice went on with no Stop button. Parking a thread now stops speech.
- Closing a preview tab did not stop the voice, because the view outlives its tab (what holds it was not established; the speech menu was ruled out). `on_removed` now stops it. Moving a preview to another pane also fires `on_removed`, so that stops speech too.

Tests watch a real child process through Stop, preview close and leaving a thread. The preview-close test failed before its fix, and the thread test fails with its fix removed. On amo: markdown 192, markdown_preview 42 and agent_ui 749 passed; clippy with warnings denied passed for the three crates.

m3: `react` installed at `~/.cargo/bin/react` (180 voices, `speak --stdin` exit 0; nobody confirmed hearing it). Zed bundle `a99a0663f8` (rig job `01a2cca6-6629`) swapped into /Applications, backup `.prev-582dd2fbd2`. The running m3 Zed is still the old build until the owner restarts it. amo's installed Zed was not changed.
