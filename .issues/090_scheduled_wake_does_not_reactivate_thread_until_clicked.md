# Issue 090 — a due scheduled wake does not re-activate the parked thread; only clicking the thread in Thread History does

**Status:** OPEN — filed 2026-12-03 by the owner's m3 lane; unclaimed. Owner report: "claude re-active only when click in thread history — it's like thread gc working too good rn."

## Symptom

A thread parks on a timed wake (`deliver_at` mail to its own inbox, e.g. `zed-952d27d9@m3`). When the wake comes due, the thread does not resume on its own. It only re-activates after the owner manually clicks the thread in Thread History — i.e. the mail sits claimed-but-undelivered (or unclaimed) until a human rehydrates the thread. This is the dark-inbox failure class from AGENTS.md ("a wake armed from a session that context-overflows is dead on arrival") recurring despite the keep-alive machinery.

## Machinery that is supposed to prevent this (all in `crates/agent/src/agent_mail_bridge.rs`)

- The poller loop claims due mail per inbox and resumes saved threads (`lookup_saved_threads` → `open_saved_mail_thread`) or spawns new ones (`spawn_mail_thread`).
- `waiting_pins` (issue 075): keep-alive pins so a parked thread's session stays live after its panel view closes; without the pin "the wake would sit parked until the user clicked the thread back open" — exactly the reported symptom.
- Issue 080 arm leg: arms flag + pin for scheduled rows still in `later/` (CLI-lane schedules included).
- `donor_pin` + cold-start host (issue 082): resume/spawn always have a project to borrow, even after the last view closes or a restart.
- `crates/agent_mail/src/zed_wake.rs`: the launchd tick launches the whole editor when unclaimed mail sits and no poller is live — "the launch is a whole editor, not a per-thread action", so it cannot resume a specific thread once the editor is already open.

## Suspected failure modes (investigate at origin, in order of suspicion)

1. **Pin lost while the session was considered live.** Something releases the waiting/pinned thread (view close race, mail-spawn cap eviction, `prune_stale_live_entries`, context-overflow killing the session) without unmarking the inbox; the due mail then has no live claimer and the resume path never runs.
2. **Resume target resolution fails silently.** `UnresolvedProbe::record_miss` retries resolve on later ticks; a name that never resolves (`zed-<id>` not found in the thread DB after a restart, work_dirs mismatch) parks forever with no visible trace.
3. **Budget/host gate.** `mail_budget` is `None` without a host project (every window closed) → the resume branch is skipped entirely; nothing retries once a window reopens.
4. **Poller dead.** `agent_mail` not installed for the connection, or the NativeAgent connection died (restart) — no tick runs at all; `zed-wake` relaunches an editor but nothing binds the old inbox to a thread.

## Work

- [ ] Instrument the due-wake path end to end (due → claim → resolve → resume/spawn → deliver) with one log line per hop so a missed wake names the hop it died on.
- [ ] Fix the root cause found: a due wake must rehydrate the saved thread without a click, including after view close, window close, and app restart (cold-start host path).
- [ ] Make the failure visible: when a wake is past due and undelivered past a grace, surface it (sidebar row and/or a `rig status`-visible marker) instead of silently parking — coordinates with 089's indicator.
- [ ] Test: park a thread on a short wake, close its view (and one variant with the whole window/app restarted), let the wake come due with no human input, assert the thread resumes and mail is consumed.

Related: 089 (visibility half), 075/080/082 lineage in the bridge comments.
