# Issue 157 — codex and claude thread rows show only a bare thread-id hash: the mailable agent name is never displayed nor searchable for non-native lanes

**Status:** FIXED `e1814326eb` and running on amo since 2027-01-02 04:48 +07 (bundle `3f1727e9de`). Open for one look at the sidebar by a person: agents on amo have no Screen Recording permission.
**Lease closed:** zed-b2@amo, 1798396108, was expires 2026-12-28T18:28:28Z
Scope: all of this issue (crates/sidebar, crates/agent_ui).

## Symptom

In the agent sidebar's thread list, the badge per row depends on the lane:

- **Native (GLM)** rows show the mail address: `82232604 · zed-d70d3ecb@m3` (screenshot, the `[M] katgpt-rs-e1` row).
- **Codex** rows show only the short thread id — `dfa4beed`, `d7841d70`, `4c8d4309`, `8c0edeed` — no `codex-…@rig` badge, even though the fleet mails these threads by name every day (`codex-15e7e4157b80@m3` is a real inbox name in mail records; `jobs@bmo` completion mail names codex-shaped inboxes routinely).
- **Claude**: same missing badge (owner report; the mailable name exists for claude CLI sessions via their hooks — e.g. `katgpt-rs-93@m3`-shaped inboxes — so a named ref exists there too).

Consequences the owner hit directly:

1. You cannot tell WHICH thread a piece of mail (`codex-15e7e4157b80@m3`, a job-done receipt, a `@`-ref) belongs to without opening threads one by one — the UI never shows the mapping.
2. **Search does not match agent names for codex/claude threads at all**: the sidebar's address-match arm is gated to native threads (`sidebar.rs:2166-2167`, `thread.metadata.agent_id.as_ref() == ZED_AGENT_ID.as_ref()`), so typing `codex-15e7e4157b80` finds nothing. Copying the address for a ref (the badge's whole point — "Mail address (click to copy)") is likewise native-only.

## Root cause — the badge and search are gated `is_zed_thread` / `== ZED_AGENT_ID`, and the name resolution they call is native-only by construction

`crates/sidebar/src/sidebar.rs` (at `a41cc2af730`):

- Badge render (`sidebar.rs:6974-6984`): `let is_zed_thread = thread.metadata.agent_id.as_ref() == ZED_AGENT_ID.as_ref();` then `is_zed_thread.then(|| Self::badge_thread_mail_address(...))` — non-native rows get `agent_id: None` and render only `short_thread_id`.
- Search (`sidebar.rs:2166-2191`): the address-match arm carries the same `== ZED_AGENT_ID` gate before it ever tries to match.
- `badge_thread_mail_address` (`sidebar.rs:4203-4226`) → `thread_mail_address_with_fallback` (`sidebar.rs:4157-4178`): asks the **`Agent::NativeAgent`** connection for `mail_address(session_id)` — the downcast to `NativeAgentConnection` fails for codex/claude connections — then falls back to `agent::native_thread_mail_name(session_id)`, which hard-formats `zed-<id8>` (`agent_mail_bridge.rs:1353-1363`). Wrong prefix for every other lane even if it were called.

The data to fix this already exists per lane:

- **Codex**: the inbox is a PURE derivation of the ACP session id — `session_record::codex_thread_inbox(&thread_id)` (`agent_mail/src/session_record.rs:108-116`, `codex-` + the last 12 alphanumerics; why the tail and not the UUIDv7 head is documented in-rule). `codex_mail.rs` already binds that name to the session in the shared `SessionStore` (`bind_hosted_session`, `codex_mail.rs:157`) and the live registry, so the exact string mail uses is reconstructible with zero I/O from `thread.metadata.session_id`.
- **Claude**: mailable names are hook-registered (`claude waiter hook`, `agent_mail.rs:509`; `~/.claude/sessions/<pid>.json` aliasing) and live in `SessionStore::load(session_id).names` / `find_by_inbox` (`session_record.rs:266-295`) and `live_agents()` for live sessions. ⚠ Registration gap: a **Zed-hosted** claude (ACP) thread has no `bind_hosted_session` equivalent — only codex does (`codex_mail.rs:157` is the sole caller; its own header says "Claude Code sessions from their own hooks; codex-acp has neither [native poller nor hooks]"). So claude badges need the store lookup first AND a registration act for Zed-hosted claude threads, or the badge stays empty for unregistered claude threads (which is at least honest — today it shows a hash that answers to nothing).

## Fix direction

- [x] Badge for all lanes (also "Copy Agent ID" in the row menu) — claude shows its newest name that no later session has used, not `names[0]`: 58 of 215 recorded names have had more than one session. Original: (`sidebar.rs:6974-6984`): drop the `is_zed_thread.then(...)` gate; resolve per `agent_id` — native → the existing path; codex → `session_record::codex_thread_inbox(session_id)` (+ `@rig` via the cached `cached_self_rig()` the file already uses); claude → `SessionStore::load(session_id)` first `names` entry (render-path I/O law: the store read is disk I/O — cache per thread like `cached_self_rig`, refresh on the existing liveness cadence; an unregistered claude thread renders no badge, never a guessed name).
- [x] Search — same resolver; the shared parts (`codex-`, `katgpt-rs-`, `@rig`) alone match nothing. Original: (`sidebar.rs:2166-2191`): widen the address-match arm to the same three-lane resolver. Keep the documented substring-not-fuzzy rule (the comment at `sidebar.rs:2163-2165` — every address shares a prefix, fuzzy would match everything); matching on the bare inbox name (no `@rig`) should also hit, so `codex-15e7e4157b80` finds the thread.
- [x] Claude registration half — **NOT NEEDED:** Zed-hosted claude threads already record themselves through their hooks (95 of the 97 claude rows since 2026-12-14 have a record; the other two have no session id). Original: bind Zed-hosted claude threads into the shared session records (a `bind_hosted_session` twin beside `codex_mail.rs:157`, wired from the claude ACP thread view the same way), so store lookups actually find them.
- [x] Tests — sidebar 195 passed, agent_mail 426 passed. Original: (a) codex — badge/search resolve `codex_thread_inbox(session_id)` from metadata alone, no live connection needed (the pure-function contract); (b) claude — a recorded session surfaces its `names[0]`, an unregistered one renders no badge and matches nothing (no guessed name); (c) native behavior unchanged (existing tests keep passing); (d) search matches the bare inbox name substring and does not fuzzy-collide across the shared prefix.
- [ ] On amo's screen: read one codex row and one claude row on screen, then remove this file. Threads silent for 14 days have no record, so no badge.

## Evidence

- Screenshot (m3, 2026-12-27): six OpenAI-icon rows with bare short ids (`dfa4beed`, `d7841d70`, `dc12f884`, `4c8d4309`, `8c0edeed`, `09995f65`), one Zed-icon row `[M] katgpt-rs-e1 · 82232604 · zed-d70d3ecb@m3`.
- Mail records naming non-native threads: `codex-15e7e4157b80@m3` (owner-cited, matches `session_record.rs`'s `codex-` + 12-char shape), `katgpt-rs-93@m3`-shaped claude inboxes (fleet rig status / jobs mail), `jobs@bmo` receipts addressed to `zed-edbca277@4090` / `katgpt-rs-61@amo`.
- Code at `a41cc2af730`: `sidebar.rs:6974` (badge gate), `sidebar.rs:2166` (search gate), `sidebar.rs:4157-4226` (native-only resolver + `zed-<id8>` fallback), `agent_mail_bridge.rs:1353-1363` (`native_thread_mail_name`), `session_record.rs:108-116` (`codex_thread_inbox`, pure), `codex_mail.rs:1-11` (the lane map in codex_mail's own header), `codex_mail.rs:157` (the only `bind_hosted_session` caller), `session_record.rs:289-295` (`find_by_inbox`).
- Related lanes: issue 132 (codex mail for Zed-hosted threads — the binding this issue reads), issue 046 (live-registry status/kind view).
