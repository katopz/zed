#!/bin/sh
# zed-dev relaunch burn-verify (sprint!532, verdict 6a16de97 round 3 AGREE).
# Runs ON amo as an EXCLUSIVE rig job: launch + 15-min idle + collector + verdict.
# The staged thread restore is NOT driven here — wakes are re-armed per-thread
# from their own live inboxes by the owning lane; this script only proves the
# start-path burn class with ZERO active threads (Phase 0) and records the C4
# bars. Work dir is durable: $HOME/zed-relaunch/verify-<ts>/ (never /tmp).
set -eu
WORK="$HOME/zed-relaunch/verify-$(date -u +%Y%m%dT%H%M%SZ)"
STAGED="$HOME/zed-relaunch/Zed-743e7adca1c.app"
mkdir -p "$WORK"
echo "work=$WORK" | tee "$WORK/meta.txt"
echo "staged=$STAGED" | tee -a "$WORK/meta.txt"

# --- C2 close proof: the running binary must embed the pin hash post-swap ---
GREP_PIN() { strings "$1" 2>/dev/null | grep -c 743e7adca1c || true; }

# --- swap: graceful quit, staged .app replace (dmg dropped — the build job
# stages the bundle directly; r1 failed at bundle-mac's dsymutil log path on
# the rig job-worktree layout, fixed by the job-side target symlink) ---
osascript -e 'quit app "Zed Dev"' || true
sleep 5
rm -rf "/Applications/Zed Dev.app"
cp -R "$STAGED" "/Applications/Zed Dev.app"
# launch via launchd-owned open, NOT a child of this job
open -a "Zed Dev"
sleep 20
ZPID="$(pgrep -f 'Zed Dev.app' | head -1)"
[ -n "$ZPID" ] || { echo "FAIL no-zed-pid" | tee -a "$WORK/verdict.txt"; exit 1; }
echo "$ZPID" > "$WORK/zed.pid"
EMBED=$(GREP_PIN "/Applications/Zed Dev.app/Contents/MacOS/zed")
echo "embedded_hash_hits=$EMBED" | tee -a "$WORK/meta.txt"
[ "$EMBED" -ge 1 ] || { echo "FAIL wrong-binary" | tee -a "$WORK/verdict.txt"; exit 1; }

# --- Phase 0: 15 min idle, collector at 60 s cadence ---
# PASS: cpu avg < 100% of one core (ps %cpu) AND no 5-min run > 85%
SAMP="$WORK/cpu.log"
END=$(( $(date +%s) + 900 ))
while [ "$(date +%s)" -lt "$END" ]; do
  ps -o pid,%cpu,etime,comm -p "$ZPID" >> "$SAMP" 2>/dev/null || break
  sleep 60
done
AVG=$(awk -F. '/zed/ {s+=$2; n++} END {if (n) printf "%.1f", s/n; else print "NA"}' "$SAMP")
PEAK=$(awk -F. '/zed/ {if ($2 > m) m=$2} END {print m+0}' "$SAMP")
echo "phase0_avg_cpu=$AVG peak=$PEAK" | tee -a "$WORK/meta.txt"

# --- 30-min C4 window ---
END=$(( $(date +%s) + 1800 ))
while [ "$(date +%s)" -lt "$END" ]; do
  ps -o pid,%cpu,etime,comm -p "$ZPID" >> "$SAMP" 2>/dev/null || break
  # the r17 class: stray ssh-piped python children of the editor
  pgrep -lf "python3 -" | grep -v grep >> "$WORK/strays.log" 2>/dev/null || true
  sleep 60
done
AVG=$(awk -F. '/zed/ {s+=$2; n++} END {if (n) printf "%.1f", s/n; else print "NA"}' "$SAMP")
PEAK=$(awk -F. '/zed/ {if ($2 > m) m=$2} END {print m+0}' "$SAMP")

# --- verdict: avg < 100 (1 core); 5 consecutive samples > 85 = the 5-min breach bar
BREACH=$(awk -F. '/zed/ {if ($2 > 85) c++; else c=0; if (c >= 5) b=1} END {print b+0}' "$SAMP")
if [ "$AVG" = "NA" ]; then
  V=FAIL; R="no-samples"
elif awk "BEGIN{exit !($AVG < 100)}" && [ "$BREACH" = "0" ] && [ ! -s "$WORK/strays.log" ]; then
  V=PASS; R="avg=$AVG peak=$PEAK breach5min=0 strays=0"
else
  V=FAIL; R="avg=$AVG peak=$PEAK breach5min=$BREACH strays=$(wc -l < "$WORK/strays.log" | tr -d ' ')"
fi
echo "$V $R" | tee "$WORK/verdict.txt"
# FAIL evidence: one sample of the live process state
[ "$V" = "PASS" ] || sample "$ZPID" 5 -file "$WORK/zed_sample.txt" 2>/dev/null || true
# PASS leaves Zed up (launchd-owned); the poison law + executor watchdog own it from here
[ "$V" = "PASS" ] || osascript -e 'quit app "Zed Dev"' || true
exit 0
