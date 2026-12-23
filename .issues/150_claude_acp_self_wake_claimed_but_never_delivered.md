# 150 — A Claude ACP thread's scheduled self-wake is claimed from its inbox on time but never reaches the thread (no turn, payload lost)
**Status:** FIX LANDED `2fc8ad9da7` + `9314b7dc2b` (2026-12-23, zed-e9@amo): the waiter claims into a `delivering/` spool that settles against the transcript, waiters exit on a pid change or orphaning, and aliases held by other live sessions are skipped. CLI deployed to amo/bmo/m3 and the 4090 (job `4ff530e8`, exit 0, old binary kept as `agent-mail.prev-i150.exe`). Open: live verify on m3; deferred: `send --from` refusal, census/sidebar visibility. Handed over by filer katgpt-rs-0c (mail 01a2a218-c598). Filed 2026-12-23 (m3, katgpt-rs-0c). Evidence collected live; root cause narrowed to the waiter's claim-before-delivery + the ACP CLI lifecycle, not proven to one hop. Related: 080/090 (scheduled-wake arm + overdue flag, native only), 143 (Claude waiters as `*@rig`), 147 (idle Claude thread eviction kills the CLI).
**Claimed:** zed-e9@amo, 2026-12-24T08:51:14Z

## Symptom (2026-12-23, m3)

- Thread: Claude Code over claude-acp (`entrypoint: sdk-ts`), session `e2bce92f-487e-48d1-ac62-d863f7500aa4` ("riir-retro demo run"), cwd `katgpt-rs`.
- 07:00:25Z the thread armed a self-wake from its then-current inbox: `agent-mail send --from katgpt-rs-7a@m3 --to katgpt-rs-7a@m3 --at 1h …` → id `01a2a1b3-7f8c-7992-9ba3-87b49ed5f4ba`, `deliver_at 2026-12-23T08:00:24.9Z` (15:00 +07).
- The thread was idle at 08:00 (transcript has no event between 07:5x and 08:02:24Z).
- **The envelope was claimed on time**: it sits in `~/.agent-mail/inbox/katgpt-rs-7a/cur/` with mtime 08:00:25Z (moved `new/ → cur/` = `claim()`).
- **It never reached the thread**: its body (`Self-wake (bevy lane verify, re-armed from d6 #3 …`) appears nowhere in the session transcript as a hook delivery (`grep` of the jsonl: only the thread's own outgoing text). No turn started at 08:00. The owner noticed the missed 15:00 check by hand.
- The thread next woke at 08:02:24Z on unrelated peer mail (`watch-98@amo`, sent 08:02:23Z, delivered within 1 s via the `SessionStart:resume` hook) — so mail to the CURRENT name wakes it; the claimed self-wake was simply gone by then.
- Control in the same session, same hour: a wake armed long before under another old alias (`katgpt-rs-ca`, id `01a2a186…`, due 08:15Z) WAS delivered — at a Stop-hook boundary of a running turn. The loss is specific to a wake that comes due while the thread is idle.

## What the code does (crates/agent_mail/src/agent_mail.rs, `claude_hook_in`, `wait = true`)

1. The async+asyncRewake `Stop` hook (`agent-mail claude-hook --wait`) blocks, polling `has_mail(&names)` where `names` = current name + session id + every alias (`session_aliases`) — so `katgpt-rs-7a` is watched after the rename to `katgpt-rs-0c`. Good.
2. On mail it calls **`self.claim(&names)`** (moves the envelopes to `cur/`) and only then exits 2 with the rendered text on stderr for Claude Code's asyncRewake.
3. Nothing confirms the rewake started a turn. If the exit-2 lands nowhere — the CLI that spawned the waiter is gone or being replaced (claude-acp respawns the CLI between turns here: pid `97436` was 81 s old at 08:14Z with `last_start_at 08:13:20Z`; issue 147's eviction class), or the adapter drops asyncRewake for an idle ACP session — the mail is already in `cur/` and no later hook will ever see it. **Claim-before-delivery makes every failed rewake a silent loss.**
4. `session_alive` is read from the pid in the `~/.claude/sessions/<pid>.json` the waiter found at start; a waiter can claim in the window between its CLI dying and its next poll.

## Secondary findings (same incident)

- **Name space collisions.** Mail names are `<cwd>-<2 hex>` (256 values). `katgpt-rs-7a` is listed in FOUR session records (`2a6902cd`, `8ec00243`, `b3643fa7`, `e2bce92f`); `katgpt-rs-a4` in ten. Alias routing (`session_aliases` + `registered_names`) can therefore watch/claim a name another session also answers to. `e2bce92f` alone holds 45 names (one per resume).
- **An unknown sender used the old name.** At 08:03:50Z an envelope `from katgpt-rs-7a@m3 to katgpt-rs-7a@m3` ("Self-wake #d7 … armed 14:57 ICT from d6-chain", `deliver_at 08:53:50Z`) was written to `inbox/katgpt-rs-7a/later/`. The owning thread did not send it (its turn at 08:03 was answering as `katgpt-rs-0c`); no live `~/.claude/sessions/*.json` maps to `7a`. Whoever sent it either reused the name explicitly (`--from`) or resolved it as its own — either way a 2-hex name is not an identity.
- **Orphan waiters.** `claude-hook --wait` processes with `ppid 1` alive for 8–10 h (pids 41244, 43585, 84632 → locks `17305791…`, `e27a8de9…`, `415d741d…`), i.e. waiters outliving their CLI; they still hold claim rights over their names.
- The census (`continuation_census.log` 08:03:35Z) lists `e2bce92f` only as `[awaited-job]`, never `[wake]` — the alias wake is invisible to the census and to the sidebar's overdue flag (090 covers native threads only).

## Tasks

- [x] **Claim after delivery, not before.** — `2fc8ad9da7`: the waiter claims into `delivering/<cli pid>_<id>.json`, and every later hook of the session settles it (to `cur/` once the transcript holds `id="<id>"`, raw or JSON-escaped; back to `new/` when the CLI is dead or the row is still absent after 60 s, and that same hook then injects it). The zed-wake tick returns dead-CLI rows rig-wide (`recover_orphaned_deliveries`). Gate: `a_rewake_that_never_lands_is_redelivered_not_lost` (it fails on the old claim, which never writes to `delivering/`). Original plan: The waiter peeks and exits 2 WITHOUT claiming; the woken turn's `SessionStart`/`UserPromptSubmit` hook claims (it already renders the same text). Or: claim into a `delivering/` spool and move to `cur/` only when the next hook of that session runs; a sweep returns stale `delivering/` rows to `new/`. Gate: a fixture where the waiter's parent dies after exit 2 → the envelope is still claimable by the next session start.
- [x] **Reconcile lost wakes.** — `2fc8ad9da7`: the settle step is the reconciliation, keyed on the transcript tail (8 MiB). The thread's own `sent <id>` output never matches. Every replay prints `claimed-not-delivered <id> in <inbox>: <reason>` on stderr; the zed-wake tick's stderr goes to `~/.agent-mail/watch/zed-wake.log`. Original plan: On every `SessionStart`/`Stop` hook, list this session's alias inboxes' `cur/` rows with `deliver_at` newer than the transcript's last hook delivery and re-inject them (or flag LOST). At minimum log `claimed-not-delivered` in `zed-wake.log` with the envelope id.
- [x] **Waiter liveness.** — `2fc8ad9da7`: every poll re-reads the session file and exits on a pid change; a waiter reparented to init (`getppid()==1`) exits without claiming. A claim made in the window before the CLI died now sits in `delivering/` under the dead pid and comes back. Original plan: A waiter re-reads its CLI pid every poll and exits (no claim) once the pid is dead or the session json changed pid; orphans (`ppid 1`) self-terminate. Gate: kill the CLI → the waiter exits within one `WAIT_POLL` and claims nothing.
- [x] **Identity (collision half).** — `9314b7dc2b`: the hook drops any alias that another live Claude session holds as its current name (`live_claude_names`). Gate: `an_alias_another_live_session_holds_is_not_claimed`. The names themselves are minted by Claude Code (the `name` in `~/.claude/sessions/<pid>.json`), not by agent-mail, so `<cwd>-<id8>` minting is out of reach here.
- [-] **Identity (send --from refusal), deferred.** `send --from` cannot tell which session is calling when the name is passed explicitly. Revisit if a foreign `7a`-style sender shows up again after this fix. Original plan: Mint mail names from the session id (stable across resumes, e.g. `<cwd>-<id8>`), keep old 2-hex names as aliases only while no other live session holds them; refuse `send --from` a name bound to another live session.
- [-] **Visibility, deferred.** This needs Zed-side mapping from claude-acp sessions to their alias inboxes in `agent_mail_bridge::reconcile_scheduled_wakes` plus an app rebuild. The loss it would have flagged is fixed above. Original plan: Census + sidebar show alias-inbox wakes for external Claude threads (`[wake]`), with the 090 overdue flag.

- [ ] **Live verify (m3):** an idle Claude ACP thread's self-wake either arrives as a turn, or comes back with a `claimed-not-delivered` line and is redelivered at the next hook. Check `~/.agent-mail/inbox/*/delivering/` stays empty after settle.

## Evidence paths (m3)

- `~/.agent-mail/inbox/katgpt-rs-7a/cur/01a2a1b3-7f8c-7992-9ba3-87b49ed5f4ba.json` (claimed 08:00:25Z)
- `~/.agent-mail/inbox/katgpt-rs-7a/later/1798016030214_01a2a1ed-8f46-7801-9122-00990a87c6ca.json` (the foreign `7a` sender)
- `~/.agent-mail/sessions/e2bce92f-487e-48d1-ac62-d863f7500aa4.json` (45 names, pid 97436)
- `~/.claude/projects/-Users-kat-git-katgpt-rs/e2bce92f-487e-48d1-ac62-d863f7500aa4.jsonl` (no delivery of `01a2a1b3`; idle 07:5x–08:02:24Z)
- `~/.agent-mail/continuation_census.log` 08:01–08:03Z
