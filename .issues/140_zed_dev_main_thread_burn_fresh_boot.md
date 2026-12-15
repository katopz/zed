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


## T+2h11m re-sample (2026-12-15 ~11:18Z, filing lane)

- pid 18510 still alive, **58.0% CPU at 2h11m elapsed** (was 104–110% through the first ~12 min, 106% at ~T+1h35m per the rig's heavy read) — the burn DECAYS over hours rather than holding a flat core.
- Fresh 3s sample (`/tmp/zed-burn-sample-18510-t2h.txt`): the SAME fingerprint persists — identical entry offsets (`main → +0x5e60178 → +0x525fc9c → +0x5ec4b20`) and the cycle frame `0x2528e34` still present — but its weight fell to **74/1487 (~5%)** from **1376/2058 (~67%)**; the deep-cycle frame `0x2415278` now 59 hits. The loop yields/idles between spins at the tail; it is the LAUNCH WINDOW that carries the full-core burn.
- Symbolication attempt CLOSED for this build: the Dev app UUID `20C490CA-…` ≠ the freshly-built local debug binary `B4B8614D-…` (`/Users/katopz/git/zed/target/debug/zed`, completed 10:47Z) — different bytes, no address mapping. Naming paths of record: (a) owner folds the draft (may already carry the naming), (b) reproduce the fresh-boot scenario with a symbol-bearing build in the app seat — that replaces the burn instance, a burn-lifecycle decision that stays with the owner while the burn rides per the superseding decision; (c) upstream dSYM for the Dev build (none shipped).
- Escalation-framework read: the decay confirms the owner's call — box-degrading far off; the 12:00Z rides-branch record stands unchanged.

## T+2h53m — the burn SELF-RESOLVED (2026-12-15 12:00Z, the 12:00Z wake verification)

- pid 18510 at 12:00:12Z: **S state, 4.9% CPU, 2h53m elapsed** — idle-class without any intervention. The full arc on THIS instance: 104–110% (launch window, first ~12 min) → 106% (~T+1h35m) → 58% (T+2h11m, ~5% sample duty) → **4.9% (T+2h53m)**. The burn is a start-path episode that decays to baseline over ~2.5–3h; instance A's 3.5h+ sustained read and this instance's ~3h resolution bracket the tail together.
- Consequences: the live-observation phase CLOSES — no further samples owed on this instance. The 12:00Z re-decision is moot-by-resolution (nothing to kill; the escalation concern lapses). The open items stay exactly two: the named-cycle step (needs a symbol-bearing build in the app seat at a FRESH trigger — the repro path, owner-lifecycle) and the upstream filing once named. The preserved samples (`/tmp/zed-burn-sample-18510.txt` launch-window, `/tmp/zed-burn-sample-18510-t2h.txt` decay-tail) remain the evidence set.
- Watch state: burn watch CLOSED (self-resolved); the fingerprint row above stands as the diagnosis of record.

## ROOT-CAUSED + FIXED 2026-12-15T11:1xZ (commit `6fbed3507d`, dev-build validated)

The cycle is the rig panel's perpetual window redraw: **the not-quiet per-rig indicator and every running-job row used `with_rotate_animation`**, and on this fleet a rig is ~always not-quiet and a job ~always running — so gpui re-dirtied the whole window EVERY animation frame and redrew it at vsync rate forever, with `RigPanel::render` → `render_mail` → `Row::render` (the expensive mail list) as the per-frame cost. ~1 core sustained, exactly the owner's readings. The dispatch-source shape: the display-link `WindowFrameSource` fires `step` each tick; `invalidator.is_dirty()` was always true; `draw` → `flush_effects` → `apply_notify_effect` (the animation's notify) re-armed the loop.

How it was named (the symbolication path the filing lane lacked): the binary is stripped with no dSYM and the deps objects were pruned, so offsets were a dead end — instead the bug was REPRODUCED in a dev-profile build (symbols) launched with `--user-data-dir /tmp/zed-burn-data-copy`, an APFS copy of the owner's live `~/Library/Application Support/Zed` (the clean-dir repro did NOT burn — the trigger is fleet state, not code-path alone: with no running jobs the panel never spins). Sample of the repro: `step` → `Window::draw` 795/852 main-thread samples → `RigPanel::render` → `render_mail` → `Row::render`. Fix: static `LoadCircle` icons at both animation sites (rig_panel.rs ~329 and ~1337) — the RUNNING meta + static pending glyph carry the state. **Measured: 105.3% → 3.6% CPU** on the same data + HEAD after the fix; `cargo test -p rig_panel` 11/11.

The fix ships to the owner's instance on the next Zed Dev rebuild + relaunch — until then their instance keeps burning (it runs the 00:45 binary).

En-route fix (same commit): two redundant `.hover()` calls on `Row::render` output (inbox-folder + mail-envelope rows) tripped gpui's `hover style already set` debug_assert — dev-build startup CRASH with the real data dir (release silently ignores it; that is why the owner never saw it). Both removed; `Row::render` owns the hover style.

## Owner-held evidence still to fold

- [x] Fold the two prior samples (owner-held, mail 01a278fd references) into this row — DONE by owner@m3, commit c6764055fa (instance A 85-96% continuous 3.5h+; fresh-boot instance B 55.2→63.1% non-decaying; verdict b8498da5).
- [x] Fold the timing bracket (owner-held) — DONE by owner@m3, same commit c6764055fa (triggers within ~1h of start, sustains 3h+ — start-path defect; session-state theory killed).
- [ ] Capture a symbolicated sample (local dev build or dSYM) to name the cycle's functions; check the loop against the known effect/notify re-arm classes (gpui effect scheduling re-firing itself).
- [ ] Upstream filing (github.com/zed-industries/zed) once the cycle is named — the owner holds the draft's data set; the filing lane files from this row + corrected wording if the draft has not arrived by the 12:00Z wake turn.

## Fold 2026-12-15 — the two prior samples + the timing bracket (owner@m3, verdict b8498da5 evidence set)

Folded verbatim from the preserved draft (~/.agent-mail/zed_burn_issue_draft.txt):

    BODY:
    - Instance A (pid 54472, Dec 11 i127-era dev build): 85-96% of one core CONTINUOUSLY 3.5h+, state R, all children idle; sample preserved at ~/.agent-mail/zed_54472_sample.txt — the burn is the main queue draining a self-rescheduling dispatch source into a repeating zed-internal frame cycle; the editor was nominally idle.
    - REPRODUCED on fresh instance B: 55.2% R at +1:08, 63.1% at +5:15, NOT decaying (start-up indexing ruled out); killed per pre-registered condition, host left without Zed Dev running.
    - Impact: agent-session-host posture on a shared build rig taxes an exclusive-quiet-window venue continuously (load avg held 8+); two merge gates poisoned + cancelled before the cause was found.
    - Offer: full thread sample + spindump of a fresh repro on request.
    - TIMING BRACKET (boss cross-check): instance A had been up 3h28m with the burn continuous the whole observed window; instance B re-entered the burn within ~1h of fresh boot (55% by +1:08) — so the defect triggers within ~1h of start AND sustains 3h+. This kills any long-lived-session-state theory: it is a START-PATH defect (start-up indexing itself was also ruled out — the spike does not decay). The two samples bracket the trigger window.
