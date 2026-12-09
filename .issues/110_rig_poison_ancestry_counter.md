# Issue 110 — rig foreign-poison policy: ancestry capture + per-source fire counter escalation
**Status:** OPEN — filed 2026-12-09 from the live gguf_scan incident on bmo; fleet-hardening, unclaimed.
**Claimed:** zed-17@amo until 2026-12-09T08:30Z

## Measured basis (the incident, 2026-12-09 00:50–00:57Z)

- A foreign slice-scan loop fired from amo (192.168.10.1) onto bmo via bare ssh: >=3 observed fires (00:50Z argv 12 type-ids, 00:51Z argv 11, 00:54Z argv 11), each ~99% CPU + ~14.6 GB RSS for <=120 s (remote `timeout 120` wrapper), cadence ~2–3 min — an agent session re-firing per turn.
- It poisoned bmo's EXCLUSIVE lease (i1275 T2 cell-of-record venue, lease to 2026-12-09T17:30Z): sprint!326 T5's foreign-poison policy auto-cancelled the poisoned job AND named the remote source — correct, but instance-level detection cannot see the DRIVER. Resolution cost 3 cross-session mails + a manual bmo evidence pass before the loop self-terminated (~00:57Z) and lane attribution closed via the replacement script's own docstring (self-identifies the i1272 lane).
- Two of the holder's leased jobs were lost (the original cell + re-book `01a2583c-d8d6`); a third re-book failed on the StateLock the cancelled process left behind (remedy named by design).

## Gap

The per-source escalation loop is manual. Instance-level detection cannot see the loop driver; what is missing is ancestry evidence + a counter that escalates to the SOURCE rig without the 3-mail round trip. Fold candidate from the lease holder (zed-8c75d475).

## Spec

- [ ] T1 — ancestry capture at poison-cancel, victim-rig side, BEFORE the process self-exits (fires live <=120 s): pid + full argv + parent chain to sshd + `lsof` peer IP + `date -u` stamps, folded into the cancel mail (sprint!326 T5 already names the remote source — keep that as the counter input).
- [ ] T2 — per-source fire counter keyed on the named remote source; after N fires from one source inside a window, mail the SOURCE rig's adjudicator lane (or the fleet boss) with the captured ancestry + a stop demand — the incident self-resolves without the round trip.
- [ ] T3 — staged-source tripwire in the same capture: when the poison process is an interpreter running a staged file under /tmp (the incident's shape: `python3 /tmp/gguf_scan.py` — staged SOURCE on a bin-only rig), flag it in the same mail (the bin-only law is behavioral today; nothing detects the violation).
- [ ] T4 — e2e fixture: a planted poison process produces a cancel mail WITH ancestry, and a counter escalation after N fires; a negative proves distinct sources never pool into one counter.

## Records

- Holder's incident row: riir-infer `.issues/1275` (re-venue row folds the ancestry result; currently "from 192.168.10.1" only).
- Disclaimers on file: zed-7d768dd6@amo (i1241, transcript-checked record) and the diagnosing session (this box's previous lane, transcript clean) — attribution closed at LANE level (i1272) via bmo-staged evidence (`/tmp/i1272_gguf_dtype_census.py` v2 docstring + `/tmp/i1272golden/`), pending the lane's session-level confirmation.
