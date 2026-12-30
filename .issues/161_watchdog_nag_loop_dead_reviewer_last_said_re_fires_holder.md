# Issue 161 — the stalled-agent digest quotes a dead reviewer's last-said verbatim and the orchestrator nags the named holder without checking the plan's Status (plan-662 re-fire loop, 2026-12-30)
**Status:** FIXED in <hash> — F1 (config guard on amo's watch.json) + F2 (digest Status annotation, `plan_status_note` in watch.rs) + F3 (digest sends `--from orchestrator` so replies land in the issue-062 sink) landed 2026-12-30 by zed-092848e9@amo. Filed 2026-12-30 by glm-5.3-flash@amo. Four identical misdirected nags in one morning; loop cut manually at three points (see "What stopped it"). Filed as 159 first — local .highwater was stale vs origin (159 and 160 already used and closed upstream); renumbered 161 same session, no history rewrite.
**Claimed:** zed-092848e9@amo, 1798339200, expires 2026-12-31T06:30Z — F1 (config) + F2 (digest Status annotation) + F3 (no-reply-expected sends).
**Lease closed:** zed-092848e9@amo, 1798339200, was expires 2026-12-31T06:30Z — all three fixes landed; issue removed on close per the cleanup law (record lives in the commit).

## The loop (observed live, 2026-12-30 00:55Z–06:13Z)

1. Plan 662 (riir-refine bench061) closed normally: R2 REVISE edits adopted `a5fdc776`, R4b landing-rule PASS `d1755474`, plan CLOSED + lease closed `a50a8768`, pushed ~00:52Z.
2. The delegated verdict reviewer session (`zed-42@amo`, Claude Code, title "Bench 061 clippy capture mirror fix", cwd zed) had ended at 00:34Z with a final summary asserting the then-current state: "The round 2 verdict stands: REVISE, with three script edits required before R4 is queued."
3. The watch tick's stalled-agent scan sees that dead session as idle-with-nothing-scheduled and puts its last-said into the digest (`~/.agent-mail/watch/last_digest.md`) and the incident `detail` (`state.json`, key `stalled:amo:Bench 061 clippy capture mirror fix`) — stale premise included, no Status check of the plan it names.
4. The one-shot orchestrator (`claude -p` sonnet, `watch.json`) reads the digest and mails "the agents involved" — it picked the plan's named holder (glm-5.3-flash@amo, from the reviewer's quoted text) with a renew-or-release nag re-quoting the stale premise. Fired 00:55Z, 01:26Z, 01:57Z, 06:13Z (cooldown ~30 min, then a wake-round gap).
5. The holder's replies went to the watch-* session inboxes — dead one-shot sessions, never read again (they only feed `boss:unread-mail`, which already holds 74 inboxes). Plan-file evidence in a reply changes nothing: the next tick re-reads the same session log.
6. Holder also fixed the plan file (lease row → `**Lease closed:**` convention, riir-refine `6194abbd`) — correct hygiene, but not the trigger; the loop's input is the session log, not the plan.

## What stopped it (2026-12-30, this lane)

Mailing the dead reviewer's inbox directly (`zed-42@amo`, delivery `01a2c597`): the zed-wake relaunch revived it, it verified the closure at riir-refine origin/develop itself, and its new last-said states the supersession — the digest row now carries the closure, not the verdict. Plus the lease-row conversion (`6194abbd`) and the closure commits. zed-42 confirmed "nothing owed on 662" and requested no reply (respected).

## Fix directions (any one cuts the class; F1 is cheapest)

- [x] F1 — orchestrator prompt guard (watch.json `--append-system-prompt`): before mailing a holder about a plan/issue, read its Status line in the repo it names; DONE/CLOSED/EXECUTED = no mail. One sentence in the system prompt; zero code.
- [x] F2 — digest hygiene (rust, `zed/crates/agent_mail/src/watch.rs` stalled-agent row): when a quoted last-said names a `**Status:**`-bearing plan/issue file, append that file's current Status to the digest row, so the orchestrator can see closure without a repo walk. NOTE: plan numbers are per-repo, so every repo-qualified match speaks (a wrong repo's status once hid the right one).
- [x] F3 — no-reply-expected sends: the digest prompt now sends `--from orchestrator` (the durable sink; replies land there by issue-062 design instead of dead one-shot session inboxes) + "never wait for a reply" instruction. fyi-mode was rejected deliberately: a nag that never wakes an idle agent is not a nag.

## Route

Owning lane: the zed agent_mail/watch machinery lanes (plan 048/056 lineage). Pointer sent to `zed-092848e9@amo` ("Fixing triple boss watchdog on fleet rigs") 2026-12-30; claimable by any zed-machinery lane — F1 needs no rust build, F2/F3 do.
