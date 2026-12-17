# 142 — Native continuation cap parks Codex before auto_prompt can decide
**Status:** FIX PUSHED · UI CHECKS QUEUED · 2026-12-17 · Zed agent UI · follows 124, 127 and 138
**Claimed:** codex-142, 1797481144, expires 2026-12-19T04:19:04Z

## Verification at `92abd3f853`

The census and both admissions use the same applicant classification. A delayed
fork with a missing or mismatched source defaults to priced. Recovery checks
each blocked successor. The sweep already selects only priced sessions.
Codex inbox delivery runs separately in `agent_ui/src/codex_mail.rs`. The
native mail spawn budget and untargeted boss re-fires still reserve capacity
for native top-level work. Manual requests and stream limits are unchanged.

The 11 census tests passed with defaults off, including admissions below,
at and above capacity and with no limit. Library Clippy passed with warnings
denied. The no-default binary test target separately warns at main.rs:303.
The installed application has not been replaced.

- [x] Verify the pinned UI Clippy and GPUI run on amo, job `01a2823c-db38-7266-9dbe-019c723e1b0b`. Check the executed test names before closing. Registration reported a delivery-only inbox. — VERIFIED 2026-12-17: the job ran green (9/9 census/admission tests incl. `test_continuation_census_never_prices_external_threads`, sweep/re-enable/dormant/lineage), execution log checked by zed-2ea08a34@amo.
- [ ] Confirm the rebuilt application records applicant=External and an admitted stop with three active native peers. — App deployed on amo + m3 (`6993837724` build, 20261217.064456); awaiting a live codex-at-cap stop to observe. Codex lane to close on first occurrence.

## Observed on m3

A Codex conversation ended with a Summary listing M2–M4 and no stop marker.
The user had to resume the conversation manually. The model ended its turn
voluntarily. Zed then bypassed the automatic decision about the next turn.

Local evidence from Zed.log and continuation_census.log, normalized to UTC on
2026-12-17, session prefix 01a2822d (matched by title in the census).

| UTC | Observation |
|---|---|
| 04:07:19 | Sweep switched off a different thread at 4 active. The breakdown includes this Codex session as generating. |
| 04:07:44 | This thread logged EndTurn with auto-prompt disabled. Cause of the toggle unknown. |
| 04:08:29 | Automatic stop parked with 3 other active, 6 dormant, cap 3. |
| 04:12:16 | Same stop verdict after the substantive review. No automatic decision ran. |

The first two responses also contained explicit stop markers. Use the last
event to reproduce. Parking records END_FLEET_CAP through note_cap_parked_stop.
This is a boss signal, with no guarantee of a same-thread retry. The blocked
overflow successor recovery path requires an empty thread and a banner.

## Separate deployed behavior from current source

The installed Zed Dev bundle (CFBundleVersion 20261214.174350) embeds
`5cc4acebb2`, the only full SHA in the executable resolving to a local commit.
The running process uses that bundle path. This revision predates both
`b6f519a39e` (external census exclusion) and `3bd6ffd4c8` (Codex inbox
delivery). Its stop and fork gates use only the other threads’ count.
At 04:18:42 and 04:23:12 UTC the same session was admitted at 2/3 and
reached decide_with_llm. This is the below-cap control for the parked events.

The operator retired unstarted DMG job e3fa9eef and queued replacement
`1e27c289` against `83367956b3`. Git confirms this descends from
`92abd3f853` with an identical crates tree. The build uses the checkout
at launch. Verify the actual embedded SHA with
`git merge-base --is-ancestor 92abd3f853 "$built_sha"` before testing.
Do not swap the bundle while sessions are active (see .docs/034).

Use a fresh Codex session on the verified build. Set SESSION_ID to its full
ID. This journal check requires at least one matching 3/3 decision and fails
on any matching refusal. Also confirm normal decision handling in Zed.log.

```sh
awk -F '\t' -v id="${SESSION_ID:?}" '
$2 == "stop" && $5 == id && $4 ~ /^threads: 3 active .* \/ cap 3( |$)/ && $6 ~ /^applicant=External( |$)/ {
    print $1, $3
    seen++
    if ($3 != "admitted") bad++
}
END { exit (!seen || bad) }
' "$HOME/.agent-mail/continuation_census.log"
```

At 6c583cf7fa, agent_mail/src/census.rs partitions other threads by PriceClass.
In crates/agent_ui/src/auto_prompt/continuation_cap.rs, gate_view omits the
requesting view. park_stop_over_cap then tests the other threads' count without
checking the requester's class. At 3 active native top-level threads an external
requester can still be parked even when census accounting is correct.
auto_prompt/mod.rs returns None before deciding. fork_admission has the same
count-only predicate. This is a source finding pending runtime reproduction.

## Reproduction and acceptance

- [ ] Record the running build revision. Enable auto-prompt on a Codex ACP thread. Set cap 3 and keep three native top-level threads generating. End the Codex turn normally below the overflow threshold, with open work, no wake and no stop marker.
- [ ] Assert Codex reaches normal decision handling without END_FLEET_CAP. The decision may still choose to stop. Verify the census excludes Codex and the sweep leaves it enabled.
- [x] Use the existing PriceClass policy for applicant eligibility independently of the count of other threads. Exercise external ACP and subagent stops and automatic forks at capacity. Check wake admission and blocked successor recovery for the same distinction.
- [ ] Keep a fourth native automatic continuation blocked at 3/3 and admit it at 2/3. Preserve manual bypass, disabled threads, explicit stops, wake suppression, and independent stream limits.
- [x] Log applicant class and gate outcome together so a future incident distinguishes legacy accounting from admission denial.
