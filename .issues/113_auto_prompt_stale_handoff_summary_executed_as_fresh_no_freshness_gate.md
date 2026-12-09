# zed!113 — auto_prompt: a stale handoff summary executes as fresh (no freshness gate before the work starts)

**Status:** OPEN — moved 2026-12-09 from seal-sprints!418 (filed 2026-12-09 by zed-f4acae3e@m3); owner is `auto_prompt`'s summary-handoff state machine per BOUNDARY.md. RENUMBERED 112→113 same day — 112 was already allocated (the BATCH-map handoff, fb382c5660d) and closed to .docs/038 (783627ebfc5); the re-allocation was a double allocation caught before any citation spread beyond the filing mail.

**Lease closed:** zed-f4acae3e@m3, 1765356000, was expires 2026-12-16T04:00Z — taken over 2026-12-09 on the owner's direct word ("claim and fix all issues", amo session zed-17); holder mailed
**Claimed:** zed-17@amo, 1796801000, expires 2026-12-10T12:00Z

**Mechanical repair (zed side) — the rule below is prose until the handoff enforces it:**

- [ ] T1 stamp the handoff summary with its WRITE time (UTC) + per-repo HEAD shas it described
- [ ] T2 continuation prompt prepends a freshness preamble: now vs write-time age, and "(4)/(5) are INPUT, re-derive each premise from source (fetch + --is-ancestor, rig status, live lease lines) before acting"
- [ ] T3 age over a threshold (summary older than its own gate runs / > N h) → preamble escalates to a mandatory re-derivation first act
- [ ] T4 test: a resume from an aged summary carries the preamble; a fresh one carries only the stamp

**What happened (2026-11-20 morning, the session's own record):** an auto_prompt
continuation resumed from a thread summary describing in-flight amo gate jobs and
merge-pending branches. The session executed the summary verbatim for its whole
first act: fired two amo merge-gate jobs (one cancelled, whose sync leg survived
as an orphan and checked out riir-ai THIRTEEN MINUTES after a sibling gate had
compiled against the stale copy — round 1's E0407/E0432 reds), re-derived round
2 with a canary + isolated lane, adjudicated all three reds, rebased + force-pushed
a ticket branch, and implemented an instrument on an "active" lease — **without
once checking whether the summary's state still held.** It did not: the merges had
landed ~an hour after the summary was written (sprint!033+045 landed 11-21 on
owner option (a); sprint!046's census — the session's own `37cc8000d`, tree
`016e04a03` — was reviewed + merged as sge `125ba89cb` at 11-21 19:01 +0700 and
its numbers recorded verbatim in the close; sprint#065 merged `309a2bcc5`;
sprint!075 landed `7505b4d1b`). The session's gate reds were artifacts of gating
19-day-old trees against a sibling set that had moved 261 commits; every "verdict"
it derived was already history.

**The class:** a handoff summary is a claim about the world at WRITE time. Every
item in it — "job RUNNING", "branch merge-pending", "lease held", "gates in
flight" — costs one freshness grep before acting: `git fetch` + `--is-ancestor`
(for merges), `agent-mail rig status` (for jobs), the issue file's live lease
line (for claims), `ls-remote` (for stray refs). The fleet's sibling-freshness
law gates COMPILES against stale inputs; this is the same gate one layer up,
for WORK plans. The measured cost here: ~30 min of amo guard time on
already-landed trees, two force-pushes onto refs the landing lane then deleted,
and a session's first act spent re-deriving closed verdicts.

**What would have caught it:** one command —
`git fetch origin && git merge-base --is-ancestor <branch-tip> origin/develop`
per merge-pending branch, plus `ls .issues/` for the ticket files (the
033/045/046 files were already closed to HISTORY). Both are second-scale.

**Repair (the rule, for every auto_prompt continuation):** the resume summary's
section (4) "active plan state" is INPUT, not ground truth — before executing
item (a)-(f) of section (5), re-derive each item's premise from source (the
repos, the rig, the issue files). A summary older than its session's own gate
runs (mtimes vs now) is suspect by default.


**Second measured instance 2026-12-09 (zed-a8f84b51@m3 — CAUGHT, zero damage, recorded as the class's clean catch):** this thread resumed from a Nov-17 summary after 22 days idle; the drained mails were its own Nov-17 wake + a gate job's START/FAIL pair from a merge that landed 4.5 h after the summary was written. Unlike the founding instance, the resume's FIRST act was the freshness re-derivation (per the repair rule above): `date` + `git merge-base --is-ancestor` on the "merge-pending" branch (`c1127fe85` — already inside the WP1 merge `fa55f294e`, merged 11:48 Nov 17 by the katgpt-rs-77 takeover) + the plan file's DONE row + the fixed `.highwater` (`6a0bd10c8`, Nov 19). Every item in the summary's (3)/(5) was already terminal; the session spent ~10 min of reads and filed nothing stale. Cost of the class without the check (had the tree executed): a duplicate merge attempt on a landed branch + re-filing two seal-sprints items that the intervening lanes had already resolved. The one gap this instance adds to the repair rule: the freshness check must include **the thread's own clock** (`date` vs the summary's commit mtimes) FIRST — the stale mails arrived with Nov-17 sent_at stamps into a Dec-9 session, and every downstream premise was 22 days old by construction.
