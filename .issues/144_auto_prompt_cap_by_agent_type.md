# 144 — The continuation cap should cap by agent type: per-provider cap values, role exemptions (verdict / boss / default-trigger), and a configurable route threshold

**Status:** OPEN — filed 2026-12-20 (owner directive, m3); design issue, no code touched. Follows 124, 127, 138, 141, 142, 143.

**Claimed:** katgpt-rs-c9@amo (zed i144), 1766203100, expires 2026-12-22T05:05:00Z

## The ask (owner spec, verbatim structure)

1. **2 caps for zed native (GLM)** — the GLM lane's own cap value.
2. **2 caps for codex** — the Codex lane's own cap value.
3. **2 caps for claude** — the Claude lane's own cap value.
4. **No cap for subagents, for all providers** — already true since 138; keep it.
5. **No cap for call-verdict** — a verdict-call session (the delegated reviewer leg, e.g. the Claude verdict sessions behind `request_verdict`) must never be priced, regardless of which transport spawned it (native subagent, ACP external, or claude_code CLI).
6. **No cap for boss** — the fleet boss lane (agent-mail `boss`, the hourly re-fire driver) must never be priced; a capped box must not park the one lane that re-fires every other lane.
7. **No cap for the default trigger agent**, fallback chain codex (token left > 75%) -> claude (token left > 75%) -> glm. The chain exists (issue 143's `successor()` / `provider_route.rs`); the **75% left** reading must be the default and **configurable**. (Today `USAGE_ROUTE_THRESHOLD = 0.60` used is a hardcoded `const` — that is 60% used, not 75% left, and nothing can change it without a rebuild.)

Everything configurable via settings (`~/.config/zed/auto_prompt.json` + env equivalents, the established surface).

## Current state (read at `bbe19b9a015`, 2026-12-20)

| spec row | today | gap |
|---|---|---|
| per-provider caps | 143 landed per-provider **lanes** (`PriceClass::Priced/Codex/Claude`, `lane_at_cap`), but the cap **value** is one shared setting: `max_active_continuation_threads` (default `DEFAULT_MAX_ACTIVE_CONTINUATION_THREADS = 3`) is read as `census.cap` for **every** lane (3+3+3) | three separate cap values, default 2/2/2 |
| subagents exempt | `PriceClass::of` -> `Subagent`, never priced (138) | none — keep |
| verdict exempt | not modeled. A claude_code ACP reviewer session lands in `External` (excluded) today, but the classification is **incidental** — a verdict leg spawned through any priced path (native GLM reviewer, a future in-product verdict agent) would be priced | an explicit `PriceClass::Verdict` (or a role marker) set at spawn: the verdict leg declares itself, exclusion is by design, not by transport accident |
| boss exempt | not modeled. The boss is a top-level GLM thread -> `Priced` in the GLM lane; at a full GLM lane the boss **skips its re-fires** (it reads the published snapshot) — exactly backwards: the box loses its recovery driver when it is fullest | a boss role marker (session-title/inbox match or an explicit registration at boss-lane install) -> never priced, and the sweep must never auto-fork or cap-toggle it |
| default trigger + route | `provider_route::RouteInputs::successor()` routes codex -> claude -> glm, gated on `USAGE_ROUTE_THRESHOLD` and lane room; GLM fallback always eligible | threshold default 0.75-left (see below), configurable; decide whether the default-trigger path is exempt from lane-cap refusal (see the open question) |

## Design notes

- **Settings shape** (`auto_prompt.json`, env mirrors the existing pattern):

  ```json
  {
    "max_active_continuation_threads": 2,
    "max_active_continuation_threads_glm": 2,
    "max_active_continuation_threads_codex": 2,
    "max_active_continuation_threads_claude": 2,
    "route_usage_threshold_left": 0.75
  }
  ```

  The legacy shared key stays the fallback for any lane without its own row. Env: `ZED_AUTO_PROMPT_MAX_ACTIVE_CONTINUATION_THREADS_GLM/_CODEX/_CLAUDE`, `ZED_AUTO_PROMPT_ROUTE_USAGE_THRESHOLD_LEFT`. `0` = unlimited per lane (the existing semantics). The sweep (`census_tick`) iterates `Provider::ALL` already (143's per-lane sweep) — it needs a per-lane `cap_for(provider)` instead of the shared `census.cap`; the `Census` snapshot carries per-lane caps so `agent-mail` CLI readers (boss, watchdog, `*@rig` router) route on the same numbers.
- **Threshold semantics:** the owner reads the gate as "token **left** > 75%"; the code stores "fraction of window **used**". Pick ONE spelling in the setting name and document the conversion: `route_usage_threshold_left = 0.75` means prefer a provider while its used fraction is under 0.25. Default flips 0.60-used to 0.25-used (75% left). `USAGE_SNAPSHOT_MAX_AGE_SECS` staleness behavior unchanged.
- **Role seams (rows 5-6):** prefer an explicit declaration over title sniffing — the verdict spawner stamps the session (ACP metadata or an agent-mail registration) and the census maps it to the exempt class; the boss lane registers itself the same way at install. Exempt classes stay **listed** in the census (visible, `class: "verdict"/"boss"`) but never priced, mirroring `Subagent`/`External`. The sweep must also refuse to auto-fork, cap-toggle or auto-stop an exempt thread — a parked boss is the 2026-12-11 fleet-at-cap incident's failure mode (the recovery lane itself was the thing parked).
- **Open question (row 7, adjudicate at implementation):** "no cap for the default trigger agent" — either (a) the default-trigger successor is admitted past its lane's cap (the trigger never dies on cap; caps then only throttle ordinary chains), or (b) it means only the routing chain + threshold change (the fallback exists; make 75%-left the default + configurable). The route already refuses codex/claude only on lane-at-cap and always falls through to GLM, so (b) is mostly done once the threshold moves; (a) is the stronger reading and changes `blocks_continuation` for a default-trigger applicant class.

## Tasks

- [ ] T1 per-lane cap settings: `AutoPromptConfig` fields + env mirrors + `cap_for(provider)`; the census snapshot carries per-lane caps; the sweep, `fork_admission`, `park_stop_over_cap` and the boss's snapshot readers all move to per-lane reads; defaults 2/2/2 (the legacy shared key still honored when a lane has no row)
- [ ] T2 tests: per-lane admission (GLM full while Codex open admits on Codex), legacy-key fallback, `0` = unlimited per lane, snapshot round-trip with per-lane caps
- [ ] T3 `PriceClass::Verdict` + `PriceClass::Boss` (or the role-marker equivalent): spawn-site declaration, never priced, listed in the census + journal, never auto-forked / cap-toggled / auto-stopped; tests for each exempt class at a full lane
- [ ] T4 route threshold: `route_usage_threshold_left` default 0.75 (configurable, env mirror); `USAGE_ROUTE_THRESHOLD` consumers (`is_preferred`, `successor`, the `*@rig` router, boss re-fires) read the setting; update the doc comment + the tests that pin 0.60
- [ ] T5 adjudicate the row-7 open question (owner call if it reaches reading (a)); record the decision in this file
- [ ] T6 settings docs: the `auto_prompt.json` template row + the env table wherever 124/143 documented theirs; retire resolved rows per the noise rule at close
