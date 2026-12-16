#!/bin/sh
# zed-dev relaunch burn-verify v3 (sprint!532, verdict 6a16de97 round 3 AGREE;
# payload-fix round per the 13:44Z HOLD — codex-532@amo flagged, decision@m3
# confirmed, zed-26632ae6@m3 landed this fix).
# Fixes over v2: (1) the collector reads `ps -o pid=,%cpu=` (no comm) so awk's
#   default whitespace split makes $2 the REAL %CPU — the -F. form read the
#   tenths digit + path junk (AVG 3.0 on a pegged editor);
# (2) FAIL exits 1 (a FAIL verdict no longer reports job success);
# (3) the mounted bundle is validated (exists + embedded-hash) BEFORE the old
#   app is moved aside, and the old app is MOVED (never rm'd) with rollback —
#   a failed swap cannot strand the editor.
# Also: strays probe is parent-anchored (`pgrep -lP $ZPID`) so another lane's
#   unrelated `python3 -` cannot trip bar 3; PASS requires >=35 samples.
# Runs ON amo as an EXCLUSIVE rig job; staged script path
# $HOME/zed-relaunch/relaunch_burn_verify.sh; durable work dir (never /tmp).
set -eu
WORK="$HOME/zed-relaunch/verify-$(date -u +%Y%m%dT%H%M%SZ)"
DMG="$HOME/zed-relaunch/Zed-c8c3419327f9.dmg"
mkdir -p "$WORK"
echo "work=$WORK" | tee "$WORK/meta.txt"
echo "dmg=$DMG" | tee -a "$WORK/meta.txt"

GREP_PIN() { strings "$1" 2>/dev/null | grep -c c8c3419327f9 || true; }
fail() { echo "FAIL $1" | tee -a "$WORK/verdict.txt"; exit 1; }

# --- preflight ---
[ -f "$DMG" ] || fail "missing-dmg"

# --- quit, mount, VALIDATE the mounted bundle before touching /Applications ---
osascript -e 'quit app "Zed Dev"' || true
sleep 5
MNT="$(mktemp -d)"
hdiutil attach "$DMG" -nobrowse -mountpoint "$MNT" -quiet
SRCDIR="$MNT/Zed Dev.app"
SRCBIN="$SRCDIR/Contents/MacOS/zed"
if [ ! -x "$SRCBIN" ]; then
  hdiutil detach "$MNT" -quiet || true
  fail "mounted-app-missing"
fi
EMBED=$(GREP_PIN "$SRCBIN")
echo "mounted_hash_hits=$EMBED" | tee -a "$WORK/meta.txt"
if [ "$EMBED" -lt 1 ]; then
  hdiutil detach "$MNT" -quiet || true
  fail "wrong-binary-mounted"
fi

# --- swap: move the old app aside (rollback-able), never rm first ---
PREV="$WORK/Zed Dev.prev.app"
if [ -d "/Applications/Zed Dev.app" ]; then
  mv "/Applications/Zed Dev.app" "$PREV"
fi
if ! cp -R "$SRCDIR" "/Applications/Zed Dev.app"; then
  rm -rf "/Applications/Zed Dev.app" || true
  if [ -d "$PREV" ]; then
    mv "$PREV" "/Applications/Zed Dev.app"
  fi
  hdiutil detach "$MNT" -quiet || true
  fail "swap-failed-rolled-back"
fi
hdiutil detach "$MNT" -quiet || true

# --- launch (launchd-owned, survives job teardown) + PID capture ---
open -a "Zed Dev"
sleep 20
ZPID="$(pgrep -f 'Zed Dev.app' | head -1)"
if [ -z "$ZPID" ]; then
  fail "no-zed-pid"
fi
echo "$ZPID" > "$WORK/zed.pid"
EMBED=$(GREP_PIN "/Applications/Zed Dev.app/Contents/MacOS/zed")
echo "installed_hash_hits=$EMBED" | tee -a "$WORK/meta.txt"
if [ "$EMBED" -lt 1 ]; then
  fail "wrong-binary-installed"
fi

# --- collector: 60 s cadence; Phase 0 = 15 min zero-thread idle, C4 = 30 min ---
SAMP="$WORK/cpu.log"
SAMPLES=0
collect_window() {
  END=$(( $(date +%s) + $1 ))
  while [ "$(date +%s)" -lt "$END" ]; do
    LINE=$(ps -o pid=,%cpu= -p "$ZPID" 2>/dev/null | tail -1)
    if [ -n "$LINE" ]; then
      echo "$LINE" >> "$SAMP"
      SAMPLES=$((SAMPLES + 1))
      pgrep -lP "$ZPID" 2>/dev/null | grep -i python >> "$WORK/strays.log" || true
    else
      break
    fi
    sleep 60
  done
}
collect_window 900
PHASE0=$(awk '{s+=$2; n++} END {if (n) printf "%.1f", s/n; else print "NA"}' "$SAMP")
echo "phase0_avg_cpu=$PHASE0 samples=$SAMPLES" | tee -a "$WORK/meta.txt"
collect_window 1800

AVG=$(awk '{s+=$2; n++} END {if (n) printf "%.1f", s/n; else print "NA"}' "$SAMP")
PEAK=$(awk 'BEGIN{m=0} {if ($2+0 > m) m=$2+0} END {printf "%.1f", m}' "$SAMP")
BREACH=$(awk '{c = ($2+0 > 85) ? c+1 : 0; if (c >= 5) b = 1} END {print b+0}' "$SAMP")
STRAYS=0
if [ -f "$WORK/strays.log" ]; then
  STRAYS=$(grep -c . "$WORK/strays.log" || true)
fi

# --- verdict (pre-registered bars): avg < 1 core, no 5-min run > 85% of a
# core (5 consecutive 60 s samples), no editor-child strays, >=35 samples ---
V=FAIL
R=""
if [ "$SAMPLES" -lt 35 ]; then
  R="insufficient-samples=$SAMPLES"
elif [ "$AVG" = "NA" ]; then
  R="no-samples"
elif awk "BEGIN{exit !($AVG < 100)}" && [ "$BREACH" -eq 0 ] && [ "$STRAYS" -eq 0 ]; then
  V=PASS
  R="avg=$AVG peak=$PEAK breach5min=0 strays=0 samples=$SAMPLES"
else
  R="avg=$AVG peak=$PEAK breach5min=$BREACH strays=$STRAYS samples=$SAMPLES"
fi
echo "$V $R" | tee "$WORK/verdict.txt"
if [ "$V" != "PASS" ]; then
  sample "$ZPID" 5 -file "$WORK/zed_sample.txt" 2>/dev/null || true
fi

# --- post-verdict: PASS keeps Zed up (poison law + watchdog own it) and drops
# the backup; FAIL keeps the backup as rollback evidence, quits the new build
# (takedown law), and exits 1 so the job reports red ---
if [ "$V" = "PASS" ]; then
  rm -rf "$PREV" || true
  exit 0
fi
osascript -e 'quit app "Zed Dev"' || true
exit 1
