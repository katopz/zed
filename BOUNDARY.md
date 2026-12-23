# zed — boundary contract

> The single source of truth for what may live in and depend on this repo.
> Audited by the `boundary-guard` skill + `../riir-ai/scripts/ci_boundary_contract.sh`
> (workspace gate — is the dep graph what this file says, and is this file still
> honest?). Cross-repo rules LINK to their one canonical home — never copied.

**Visibility: public.** Upstream is `zed-industries/zed`; this fork ships public
source at `katopz/zed`. Public-leaf law applies: path-deps into the private
family (`../riir-*`, `../katgpt-*`) are FORBIDDEN — this fork must build and
publish without leaking private-local paths into its manifests.

## Owns

The **Zed editor dev fork** — the daily-driver build (`Zed Dev.app`) for the
rig's agent sessions. Upstream base plus a local feature lane maintained on
`develop`:

- `auto_prompt` — context-overflow detection, pending-question detection, the
  summary-handoff state machine, async decide windows (plans 001–010, 019–026,
  026 async, 028)
- `open_ai_compatible` multi-key lane — per-key 429 backoff, `reset_key_session`
  on new-thread creation, key-health UI, priority rotation, next-limit
  prediction ring (plans 001–008, 012, 027, 030)
- `agent_board` + web UI, war-room panel, activity bars (plans 013–015, 024 + 059)
- verdict-reviewer lane — `claude_code` offscreen backend + GLM native-subagent
  secondary reviewer + opt-in Fable-advisor route (`agent.verdict_advisor`,
  default-off), owner-gate decisions, gated-stop verdict routing + teardown
  housekeeping (plans 029, 014, 036; issues 067, 069)
- thread/session ergonomics — continuation indicator, pin sidebar, resume toast,
  stream-cutoff summary-first, subagent retry (plans 007, 009, 011, 021, 032, 035)
- Work Remote lane — `crates/agentd` (`zed-agentd`, std-only detachable ACP
  mux + session journal, runs on the remote host; also embedded in
  `remote_server` as its `agentd` subcommand so it deploys with the server)
  and `crates/work_remote`
  (menu action + `DetachableRemoteAgents` toggle), hooked into upstream via
  `agent_servers/src/acp/detachable.rs` (plan 037)
- cross-rig agent mail — `crates/agent_mail` (`agent-mail`, std-only CLI:
  maildir inbox per agent, SSH-over-Tailscale delivery, Claude Code hooks for
  inject + idle wake; no daemon, no port) (plan 043); + the boss watchdog lane
  (hourly fleet housekeeping, false-stop forensics, stale-mail pickup — plan 056)
  and the verify lane (`rig run --verify-manifest`: BLAKE3-pinned baseline
  manifests, ratio-to-baseline guard-set verdicts, cross-session fork ceiling,
  orchestrator verify ledger — issues 055/056/058); + the tenant queue
  (`--tenant`, per-rig quota rows in rigs.json, per-tenant fairness rank under
  the tier key, same-tenant-only `--key` joins — issue 088) and job-worktree
  isolation beside the source repo (`--worktree`, sibling path deps resolve;
  issue 087/093) or under one per-job mirror root (`--mirror repo@sha` pinned
  siblings, undeclared path deps fail — issue 095); a per-rig `git_root`
  (rigs.json) names where a rig's clones live, driving both the submit-time
  resolvability probe and the runner's worktree root search — issue 151); + dead external-session
  relaunch (hook-written `sessions/<id>.json` record; the `zed-wake` tick
  queues a bounded headless `claude --resume` for a fired self-wake whose
  session has no live claimer — issue 096); + the rig seat model (issue 139:
  every booking declares a 5-core default ask; a per-rig Shared-only reserve
  (`min(5, 20%)` of cores) keeps an instant-start slice for exclusives; a
  `--load-invariant` Exclusive keeps the seat + the foreign-poison defense
  and LENDS the rest of the box to managed Shared work, while a plain
  Exclusive keeps the full-drain timing contract; per-rig `max_shared_seats`
  (default 5) caps the shared pool; spawn injects thread-cap env vars from
  `--cores` on shared/LI bookings only; queued-job seat reclass via
  `rig set --cores/--mem/--lane/--load-invariant/--gpu-serial`)
- rig panel + fleet surfaces — `crates/rig_panel` (job/mail/log sections + the
  Boss section: watchdog heartbeat, tracked incidents with next gated action,
  recent-actions feed, open-work snapshot; issue 091) and the thread-status
  surfaces (`crates/sidebar` + the mail bridge: spool-derived Waiting/overdue
  indicators, self-delivering due wakes, honest chain-status rollup — issues
  089/090/092)
- fleet web — `crates/fleet_web` (`fleet-web`: read-only origin serving rig
  status/queues + Zed thread history mirrored by `fleet-web publish`, blake3-signed
  requests only) and `crates/fleet_web/edge` (Fastly Compute app: GitHub login,
  Preact + signals SSR, short edge cache; no Fastly storage — the account has no
  KV) (plan 051)
- agent-infrastructure `.agents/skills/` (gpui-test, lint-creator,
  zed-cherry-pick) and the root `.rules`

Local plans live in `.plans/` (numbered `NNN_*`, the rig convention).

## Does not own

| Concern | Correct home |
|---|---|
| GPU training / distillation / self-evolve | `../riir-train` |
| Inference substrates / game runtime / riir-gpu kernels | `../riir-ai` |
| Mining/corpus lanes (riir-refine batches, boundary-guard cadence) | `../riir-refine` |
| Chain / storage / SDK / dApps | the respective `../riir-*` repos |
| Upstream Zed features and platform crates | upstream `zed-industries/zed` — carried via the fork, never re-owned here |

## May depend on

| Crate | Location | Condition |
|---|---|---|
| (none cross-repo) | — | All path deps are intra-repo (`crates/*`, 245 crates). Measured 2026-10-26: zero `../riir-*` / `../katgpt-*` path deps in any manifest. Keep it that way — the public-leaf law forbids family path-deps from this repo |

## Inherited boundaries (links)

- Workspace contract: `../riir-ai/BOUNDARY.md`
- Boundary-guard skill + gate: `../riir-ai/scripts/ci_boundary_contract.sh`
  (auto-enumerates every `*/` repo with a root BOUNDARY.md)

## Drift ledger (target vs actual)

None open.
