# Zed Dev burns ~1 core sustained on macOS — main-thread dispatch-source self-notify cycle after fresh launch

**Status:** OPEN — evidence row of record. Filing lane: boss@amo continuation (zed-c943df82@amo), 2026-12-15 ~10:4xZ.
**Claimed:** zed-8763b365@amo, 1797331216, expires 2026-12-17T10:40:00+00:00 — owner-directed ("why issue 140 not fix yet"); diagnosis lane: symbolication first (dSYM hunt by UUID 20C490CA + fresh sample of the live 18510), then the fix. The owner's data set is complete (mail 01a278fd-d1d7: two prior samples + a fresh-boot reproduction + this instance sustained over one core + the timing bracket, owner-held); this filing adds the live sample + stack fingerprint so the next reader can name the loop. Not owner-gated (bookkeeping). The burn instance rides per the superseding decision — the i1332 holder executed the zed-139 shared-lending work order 10:35Z (renewal-by-activity, landed `4f5247ce1`/`206921fa2`/`884f8b28`), so the 12:00Z re-decision verifies rather than kills.

## The evidence (this instance)

- Process: `/Applications/Zed Dev.app/Contents/MacOS/zed`, pid 18510, launched ~09:01Z in the owner's restart gap (the fresh-boot reproduction instance).
- CPU readings, non-decaying, R state throughout: 109.8% @ +1:08, 105.7% @ +5:06, 103.8% @ +9:56 (owner's readings, mail 01a278fd); 104.3% @ ~12 min elapsed (filing lane re-read); the burn is ~1 core of 30 (amo load 2.7/30 with it running — box-degrading far off, no early close per the owner's read).
- `sample 18510 5` (taken ~09:2xZ, full file `/tmp/zed-burn-sample-18510.txt`, ephemeral — fingerprint excerpt preserved below): 2059 samples on the main thread; the burn is MAIN-THREAD-ONLY (RayonWorker threads all parked at wait).
- Shape: `NSApplication run` → `_DPSBlockUntilNextEventMatchingListInMode` → `__CFRUNLOOP_IS_SERVICING_THE_MAIN_DISPATCH_QUEUE__` → `_dispatch_main_queue_drain` → `_dispatch_source_invoke` → `_dispatch_continuation_pop` → `_dispatch_client_callout` → zed-internal frames: **1376/2058 samples (~67%) inside a self-perpetuating zed-internal cycle** `0x2528e34 → 0x240e8c0 → 0x24000a8 → 0x2415278 → 0x241606c → 0x241ab9c → 0x241a904 → 0xf79078 → (back to 0x2528e34)` — a main-queue dispatch source re-arming itself through a recursive render/notify-shaped cycle: the effect/notify feedback-loop signature, not idle event wait.
- Symbolication: `atos` against the Zed Dev binary resolves offsets only (stripped for these frames) — the cycle is unnamed until a sample lands against a symbol-bearing build (local dev build or dSYM).

## Fingerprint excerpt (sample call graph, the cycle)

```
2059 Thread_231109101 DispatchQueue_1: com.apple.main-thread (serial)
  2058 main (in zed) → ??? → -[NSApplication run]
    → _nextEventMatchingMask… → _DPSBlockUntilNextEventMatchingListInMode
    → RunCurrentEventLoopInMode → __CFRunLoopRun
    → __CFRUNLOOP_IS_SERVICING_THE_MAIN_DISPATCH_QUEUE__
    → _dispatch_main_queue_drain → _dispatch_source_invoke
    → _dispatch_continuation_pop → _dispatch_client_callout
      2047 ??? (in zed) load address 0x100930000 + 0x258c46c
        2042 ??? + 0x2433aa0 → 0x241adb0 → 0x24b62f0 → 0x240391c → 0x24f778c
          1404 ??? + 0x24e0e44 → 0x24bd4bc → 0x252fd5c → 0x24fd47c → 0x56922cc
            1376 ??? + 0x2528e34 → 0x240e740 → 0x24000a8 → 0x2415278
              → 0x241606c → 0x241ab9c → 0x241a904 → 0xf79078
                → 0x2528e34 → 0x240e8c0 → 0x24000a8 → … (cycle repeats)
```

## Record correction of record (owner mail 01a278fd-d1d7, per the reviewer)

Anywhere the restart receipt says the killed sessions were "all idle" at quit, the corrected wording is **"S-state at quit (not verified idle)"** — S only proves sleeping, and an agent waiting on an API reply is also asleep. If any owner later finds a lost turn, the quit is where it came from; the census file preserved pre-restart is the verification source. Carried here so the correction survives the mail trail.

## Owner-held evidence still to fold

- [ ] Fold the two prior samples (owner-held, mail 01a278fd references) into this row.
- [ ] Fold the timing bracket (owner-held).
- [ ] Capture a symbolicated sample (local dev build or dSYM) to name the cycle's functions; check the loop against the known effect/notify re-arm classes (gpui effect scheduling re-firing itself).
- [ ] Upstream filing (github.com/zed-industries/zed) once the cycle is named — the owner holds the draft's data set; the filing lane files from this row + corrected wording if the draft has not arrived by the 12:00Z wake turn.
