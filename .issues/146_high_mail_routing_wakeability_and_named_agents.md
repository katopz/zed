# 146 — `*@rig` routes by a provider field that is constant-glm: true-provider writes, wakeability receipts, named + provider-qualified targets

**Status:** OPEN — filed 2026-12-20 (m3, owner directive after the i144 routing missed its codex target); verdict-gated design (Claude session `607d67bf-b381-49b5-ac86-23f7dfffcab7` r1 REVISE, corrections folded before filing). Follows 046, 124, 127, 138, 143, 144.
**Claimed:** zed-83@amo (zed i146 T1+T2), 1797768239, expires 2026-12-22T12:05:00Z

**Numbering record:** 144 was allocated twice — `18f95c01c5` filed the rig-run issue as 144 (closed + removed in `9e2cb3f6ee`), then `ab4384bc75` filed cap-by-agent-type as 144 again and moved `.highwater` to 145. The reuse stands recorded here rather than renumbered (one citing lane, live claim on the file); the counter skips to 146.

## The incident (2026-12-20, evidence first-hand on m3 + amo)

m3 routed a task to "the codex agent on amo" via `*@amo` (the documented free-agent alias). Receipt: `mailed`, `resolved_to: katgpt-rs-c9`. The owner read "nothing moving"; minutes later the recipient DID wake and claim (`10ad2a1d45`) — but it is a **zed-native GLM thread**, not codex. Delivery+wake worked; the provider preference was silently dropped.

Live registry at the incident (`~/.agent-mail/live/*.json` on amo): **all 17 entries carry `"provider":"glm"`** — including `claude-518`, a Claude session. With every entry tying at GLM, `live_agents()`' provider-route rank (143's codex-first law) cannot distinguish lanes and resolution degenerates to `live_rank` + freshness.

## Findings (source-checked at the verdict)

**F1 — the provider field is written wrong, at the write site.** The serde default `default_live_provider()` (`agent_mail.rs:416`) only fires when a file LACKS the field — the amo files literally say `"provider":"glm"`, so a writer writes it: `write_live_entry()` (`agent_mail.rs:573-575`) always passes `Provider::Glm`, and the native mail bridge calls it every ~5 s for every inbox it lists (`crates/agent/src/agent_mail_bridge.rs:856`). Provider-aware writers already exist (landed `dae699f489`, 2026-12-18, issue 143): codex threads hosted in Zed write Codex (`codex_mail.rs:95`), idle Claude waiters write Claude (`agent_mail.rs:1738`). Two candidate causes on amo, check both before fixing:
  - (a) amo's installed build predates `dae699f489` — plausible: `/Applications/Zed Dev.app` is a dev build whose build date was NOT verified (the ssh check dropped mid-run; note `~/.cargo/bin/agent-mail` there is Dec 18 15:39, AFTER the pin, but the CLI is not the poller — the Zed app is).
  - (b) the native bridge's list includes inboxes other writers own — each refresh overwrites the same `<name>.json` with glm, clobbering the correct value. `claude-518` carrying glm is the direct evidence for (b): its own writer would have written claude.
  Both can be true at once. **Fix:** provider becomes a REQUIRED argument at every `write_live_entry` call site; delete the GLM-defaulting shortcut; the bridge SKIPS names another writer owns (or merges rather than overwrites). Do NOT add an `Unknown` variant — `Provider` is an ordered enum the 143/144 per-provider caps count by; a new variant spreads into cap arithmetic. Keep the serde default for reading old files only.

**F2 — no wakeability contract on `*@rig` resolution, and the receipt over-promises.** Mostly a side effect of F1: the provider-aware writers already encode "can this be woken" (the Claude entry exists only while its waiter is blocked; `codex_mail` removes entries for status-less threads). An unwakeable external session only looks like a valid target because the wrong writer (the native bridge) keeps a fresh entry on it. The NEW part is the receipt: it must report the resolved target's provider and wake path, and a target with no wakeable entry falls back to the shared `_any` inbox (the EXISTING behavior, `agent_mail.rs:688-694`) with a TYPED receipt (`resolved_to: "_any"`, `reason: "no-wakeable-candidate"`) — never a bare `mailed` for a parked envelope. Default fallback-to-`_any`, not refuse (refusing drops work; the boss is a router, not a worker); `--via-boss` stays an opt-in flag that re-parks to the boss inbox with a note instead.

**F3 — no named workspace agents, and no provider-qualified free-agent address.** The owner's actual ask was "the codex agent on amo" — a PROVIDER-QUALIFIED free-agent target, which `*@rig` cannot express today; and separately a stable named target (`zed@rig`) for deterministic routing. The alias substrate exists: `session_aliases()` (`agent_mail.rs:1518`) + `forward_target()` already map names to sessions. **Fix:** (i) `*@rig --provider codex` (provider-qualified resolution over `live_agents()`' true providers — depends on F1); (ii) `agent-mail register <name>` — a thin CLI over the aliases mechanism (never a new registry), liveness-gated: the name resolves only while its session's entry is fresh, collision refuses.

## Tasks

- [ ] T1 — F1: settle (a) vs (b) on amo (read the Zed Dev.app build date vs `dae699f489` 2026-12-18 11:44+07; identify which writer owns `claude-518`), then provider-required writes at every site + the bridge skip/merge rule; test: the bridge cannot overwrite a Codex- or Claude-written entry
- [ ] T2 — F2: typed delivery receipt (provider + wake path; `_any` fallback carries `reason: "no-wakeable-candidate"`); `--via-boss` opt-in re-park; tests for the parked-class receipt
- [ ] T3 — F3: `register` CLI over aliases + provider-qualified `*@rig --provider <p>`; if this grows, split into its own issue
- [ ] T4 — settings/docs: the wakeability + routing contract documented wherever 046/143 documented theirs; the `zed@rig` / `boss@rig` conventions stated (boss = router-of-first-resort for work routing; its ~10-min tick makes it the reliable backstop)
