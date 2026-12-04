#!/usr/bin/env bash
# The amo zed dev hot-swap restart lane (issue 065): census -> snapshot ->
# quit -> relaunch -> re-wake every live thread via its agent-mail inbox ->
# liveness verdict.
#
# Resume is carried by the fork's own machinery, not by this script: mail to a
# saved thread's inbox resumes it (the bridge splits orphan inboxes into
# resumes FIRST, capped by the mail-thread cap (hard ceiling 3, issue 099) concurrent mail-driven
# threads), and the donor project is re-picked automatically (the issue-082
# cold-start host). Consequences this script is honest about:
# - Pings for threads past the cap STAY in their inboxes: each resumes as soon
#   as a slot frees (a mail-driven thread is closed) — or when clicked open in
#   the panel (a clicked thread is panel-owned, never budget-gated).
# - The wave order matters: priority names (--priority, default
#   "boss,orchestrator") are pinged first, then the rest by liveness recency.
#
# The destructive half requires --execute: quitting Zed stops every native
# thread. Run it from a lane whose own loss is acceptable (fresh context), or
# as the owner. A thread mid-generation loses its turn unless --force.
#
# macOS trap this script encodes (measured on amo, 2026-12-02): pgrep/pkill
# CANNOT see the Zed Dev process (LaunchServices-detached session leader —
# pgrep enumerates ~half of ps's processes and zed is never among them, while
# `ps -axo args=` sees it and kill(pid) reaches it). Every lookup is ps-based;
# every signal is directed at a PID.
#
# Usage:
#   script/zed-hotswap-mac.sh                    # census + snapshot + plan (dry)
#   script/zed-hotswap-mac.sh --execute          # do the hot swap
#   script/zed-hotswap-mac.sh --verdict-only     # re-print the latest verdict
#     --force              proceed even with generating threads
#     --wait-quiet MINS    queued use: poll until no thread is generating
#                          (bounded by MINS), THEN census/quit — a detached
#                          run starts while its submitter is mid-turn
#     --probe-wait <secs>  reply wait per wave (default 120)
#     --priority <names>   comma list pinged first (default boss,orchestrator)
#     --app <name>         app to restart (default "Zed Dev")
#     --rig <rig>          agent-mail rig suffix (default $AGENT_MAIL_RIG or amo)
set -euo pipefail

APP_NAME="Zed Dev"
MAIL_HOME="$HOME/.agent-mail"
EXECUTE=0 FORCE=0 VERDICT_ONLY=0 PROBE_WAIT=120 WAIT_QUIET=0
PRIORITY="${AGENT_MAIL_HOTSWAP_PRIORITY:-boss,orchestrator}"
RIG="${AGENT_MAIL_RIG:-amo}"
while [[ $# -gt 0 ]]; do
  case "$1" in
    --execute) EXECUTE=1; shift ;;
    --force) FORCE=1; shift ;;
    --verdict-only) VERDICT_ONLY=1; shift ;;
    --wait-quiet) WAIT_QUIET="$2"; shift 2 ;;
    --probe-wait) PROBE_WAIT="$2"; shift 2 ;;
    --priority) PRIORITY="$2"; shift 2 ;;
    --app) APP_NAME="$2"; shift 2 ;;
    --rig) RIG="$2"; shift 2 ;;
    *) echo "unknown arg: $1" >&2; exit 2 ;;
  esac
done

# Wait for the box to go quiet before ANY census work: a queued/detached run
# starts while its submitter is still mid-turn, so the generating-thread
# refusal would refuse every immediate attempt (issue 065 acceptance).
# Polls the same live registry the census reads; SIGTERM-safe via default
# traps (a killed waiter never proceeds to the quit). Never --force past it.
quiet_poll() {
  python3 - "$MAIL_HOME" <<'PYEOF'
import glob, json, os, sys
home = sys.argv[1]
gen = 0
for f in glob.glob(os.path.join(home, "live", "*.json")):
    try:
        d = json.load(open(f))
    except Exception:
        continue
    name = d.get("name", "")
    if not name or name.startswith("_"):
        continue
    if d.get("status") == "generating":
        gen += 1
print(gen)
PYEOF
}
if [[ "$EXECUTE" == 1 && "$WAIT_QUIET" -gt 0 ]]; then
  deadline=$(( $(date +%s) + WAIT_QUIET * 60 ))
  while [[ "$(quiet_poll)" -gt 0 ]]; do
    if [[ "$(date +%s)" -ge "$deadline" ]]; then
      echo "REFUSING: still generating after --wait-quiet $WAIT_QUIET min." >&2
      exit 1
    fi
    sleep 20
  done
  echo "quiet after waiting ($(( WAIT_QUIET * 60 - deadline + $(date +%s) ))s) — proceeding."
fi

APP_DIR="/Applications/${APP_NAME}.app"
APP_ESC="${APP_NAME//./\\.}"
PROBE_INBOX="hotswap-probe"
SENDER="${PROBE_INBOX}@${RIG}"
TS="$(date +%Y%m%d-%H%M%S)"
SNAP="$MAIL_HOME/hotswap-snapshot-$TS.json"
# The fork's mail-driven-thread cap — the `agent.mail_spawn_thread_cap`
# setting (issue 065 lane 2), hard-clamped to 3 in the app (issue 099).
# Read from the settings file so the wave plan matches what the app will
# actually honor; the settings file is JSONC (// comments, trailing commas),
# so the reader strips both before parsing.
MAIL_CAP_READER='
import json, pathlib, re, sys
raw = pathlib.Path(sys.argv[1]).read_text() if len(sys.argv) > 1 else ""
raw = re.sub(r"(?m)^\s*//.*$", "", raw)
raw = re.sub(r",\s*([}\]])", r"\1", raw)
try:
    settings = json.loads(raw)
except Exception:
    print(3)
    raise SystemExit
agent = settings.get("agent", {})
fork = agent.get("fork", {})
cap = agent.get("mail_spawn_thread_cap", fork.get("mail_spawn_thread_cap", 3))
print(min(3, max(1, int(cap))))
'
MAX_MAIL_THREADS="$(python3 -c "$MAIL_CAP_READER" "$HOME/.config/zed/settings.json")"

zed_pids() {
  # ps-based: pgrep cannot see the LaunchServices-detached app (see header).
  ps -axo pid=,args= | awk -v s="/${APP_ESC}.app/Contents/MacOS/zed\$" '$0 ~ s {print $1}'
}
# SIGPIPE-safe first-line: reads its input to EOF. Under `set -o pipefail`,
# an early-exiting `head` / `grep -m1` / awk-`exit` SIGPIPEs a large upstream
# writer (lsof on zed: thousands of lines; strings on a 178 MB binary) and
# the pipeline's rc 141 kills the script.
first_of() { awk 'NR==1'; }
first_pid() { zed_pids | first_of; }

if [[ "$VERDICT_ONLY" = 1 ]]; then
  latest="$(ls -t "$MAIL_HOME"/hotswap-snapshot-*.json 2>/dev/null | first_of || true)"
  [[ -n "$latest" ]] || { echo "no snapshot found" >&2; exit 1; }
  python3 - "$MAIL_HOME" "$latest" "$MAX_MAIL_THREADS" <<'PYEOF'
import glob, json, os, sys
home, snap_path, cap = sys.argv[1], sys.argv[2], sys.argv[3]
snap = json.load(open(snap_path))
sent = [r["name"] for r in snap.get("threads", [])][: int(cap)]
not_woken = [r["name"] for r in snap.get("threads", [])][int(cap):]
ok = set()
base = os.path.join(home, "inbox", "hotswap-probe")
for f in glob.glob(os.path.join(base, "new", "*.json")) + glob.glob(os.path.join(base, "cur", "*.json")):
    try:
        d = json.load(open(f))
    except Exception:
        continue
    if "PROBE-OK" in d.get("body", ""):
        ok.add(d.get("from", "").split("@")[0])
live_now = set()
for f in glob.glob(os.path.join(home, "live", "*.json")):
    try:
        live_now.add(json.load(open(f)).get("name", ""))
    except Exception:
        pass
back = [n for n in sent if n in ok or n in live_now]
parked = [n for n in sent if n not in back]
print(f"resumed ({len(back)}/{len(sent)}):", ", ".join(back) or "-")
if parked:
    print(f"pinged but not back yet ({len(parked)}):", ", ".join(parked))
if not_woken:
    print(f"not woken ({len(not_woken)}) — only the {cap} most recent are re-woken (issue 099);")
    print("  each resumes on its own next mail, or click it open in the panel:")
    print(" ", ", ".join(not_woken))
PYEOF
  exit 0
fi

# ---------- census ----------
if [[ ! -d "$APP_DIR" ]]; then
  echo "No app bundle at $APP_DIR" >&2
  exit 1
fi

pid="$(first_pid)"
app_stamp="$(strings "$APP_DIR/Contents/MacOS/zed" 2>/dev/null | grep -oE '[0-9a-f]{40}[0-9]+\.[0-9]+\.[0-9]+' | first_of | cut -c1-40 || true)"
app_stamp_short="${app_stamp:0:10}"
inode=""
if [[ -n "$pid" ]]; then
  inode="$(lsof -p "$pid" 2>/dev/null | awk '$4=="txt" && /MacOS\/zed$/ && !seen {seen=1; print $8}')"
fi

# The liveness roster: every mail-reachable thread, priority names first,
# then by liveness recency (oldest first — the stalest wake first within waves).
export HOTSWAP_PRIORITY="$PRIORITY"
roster="$(HOTSWAP_PRIORITY="$PRIORITY" python3 - "$MAIL_HOME" <<'PYEOF'
import glob, json, os, sys
home = sys.argv[1]
rows = []
for f in sorted(glob.glob(os.path.join(home, "live", "*.json"))):
    try:
        d = json.load(open(f))
    except Exception:
        continue
    name = d.get("name", "")
    if not name or name.startswith("_"):
        continue
    rows.append({"name": name, "status": d.get("status", "?"),
                 "updated_at": d.get("updated_at", "")})
prio = [s.strip() for s in os.environ.get("HOTSWAP_PRIORITY", "").split(",") if s.strip()]
rows.sort(key=lambda r: r["updated_at"], reverse=True)
rows.sort(key=lambda r: r["name"] in prio, reverse=True)
print(json.dumps(rows, indent=1))
PYEOF
)"

gen_count="$(echo "$roster" | python3 -c 'import json,sys;print(sum(1 for r in json.load(sys.stdin) if r["status"]=="generating"))')"
n_threads="$(echo "$roster" | python3 -c 'import json,sys;print(len(json.load(sys.stdin)))')"

echo "== census =="
echo "app: $APP_DIR (build ${app_stamp_short:-unknown})"
if [[ -n "$pid" ]]; then
  echo "running: pid $pid, mapped inode ${inode:-unknown}"
else
  echo "running: NO (swap-only state; --execute will just launch)"
fi
echo "live threads: $n_threads (generating: $gen_count)"
wake_count=$(( n_threads < MAX_MAIL_THREADS ? n_threads : MAX_MAIL_THREADS ))
echo "wake plan: the $wake_count most recent thread(s) (cap $MAX_MAIL_THREADS), priority: $PRIORITY; the rest stay saved"

# ---------- snapshot (written BEFORE anything is killed; the recovery artifact) ----------
# The snapshot also carries the inbox→session mapping from the mailroom's
# session store (issue 098 T-a): the durable mapping lives on disk in
# `~/.agent-mail/sessions/*.json` (Claude-hook sightings) and the thread
# database (Zed `zed-<id>` names), both of which survive the restart — the
# snapshot's `sessions` block is the forensic join of the roster to session
# records, so a post-restart audit can tell which inbox belonged to which
# session without grepping history.
python3 - "$SNAP" "$APP_DIR" "$app_stamp" "$pid" "$inode" "$roster" "$MAIL_HOME" <<'PYEOF'
import datetime, glob, json, os, sys
path, app_dir, stamp, pid, inode, roster, home = sys.argv[1:8]
threads = json.loads(roster)
# Inbox name → its session record (the same find-by-inbox rule the runner
# uses: a record whose names list — or id — carries the inbox, newest first).
records = {}
for f in glob.glob(os.path.join(home, "sessions", "*.json")):
    try:
        d = json.load(open(f))
    except Exception:
        continue
    names = [d.get("session_id", "")] + list(d.get("names", []) or [])
    row = {"session_id": d.get("session_id", ""), "cwd": d.get("cwd", ""),
           "entrypoint": d.get("entrypoint"), "updated_at": d.get("updated_at", "")}
    for name in names:
        if name:
            prior = records.get(name)
            if prior is None or row["updated_at"] >= prior["updated_at"]:
                records[name] = row
snap = {
    "app": app_dir,
    "app_stamp": stamp,
    "pid": pid or None,
    "inode": inode or None,
    "taken_at": datetime.datetime.utcnow().isoformat() + "Z",
    "threads": threads,
    "sessions": {r["name"]: records[r["name"]] for r in threads if r["name"] in records},
}
with open(path, "w") as f:
    json.dump(snap, f, indent=1)
print("snapshot:", path)
PYEOF

if [[ "$EXECUTE" != 1 ]]; then
  echo "dry run — re-run with --execute to quit, relaunch, and re-wake."
  exit 0
fi

if [[ "$gen_count" != 0 && "$FORCE" != 1 ]]; then
  echo "REFUSING: $gen_count thread(s) mid-generation (a quit loses their turns)." >&2
  echo "Re-run with --force to proceed anyway, or wait for them to go idle." >&2
  exit 1
fi

# ---------- quit (ps-lookup + PID-directed signals; see header trap) ----------
if [[ -n "$pid" ]]; then
  echo "quitting $APP_NAME (pid $pid)..."
  osascript -e "tell application \"$APP_NAME\" to quit" >/dev/null 2>&1 || true
  for _ in $(seq 1 30); do
    [[ -z "$(first_pid)" ]] && break
    sleep 1
  done
  for sig in TERM KILL; do
    [[ -z "$(first_pid)" ]] && break
    echo "still alive; SIG${sig}"
    for p in $(zed_pids); do kill "-$sig" "$p" 2>/dev/null || true; done
    sleep 3
  done
  [[ -z "$(first_pid)" ]] || { echo "could not stop $APP_NAME" >&2; exit 1; }
  echo "stopped."
fi

# ---------- relaunch ----------
echo "launching $APP_NAME..."
open -a "$APP_NAME"
for _ in $(seq 1 30); do
  [[ -n "$(first_pid)" ]] && break
  sleep 1
done
new_pid="$(first_pid)"
if [[ -z "$new_pid" ]]; then
  echo "LAUNCH FAILED - no process after 30s. Rollback bundles:" >&2
  ls -dt "${APP_DIR}".prev-* 2>/dev/null | head -2 >&2 || true
  exit 1
fi
echo "relaunched: pid $new_pid; settling for the bridge poller..."
sleep 8

# ---------- re-wake (waves of the fork's mail-thread cap; priority first) ----------
mkdir -p "$MAIL_HOME/inbox/$PROBE_INBOX/new" "$MAIL_HOME/inbox/$PROBE_INBOX/cur"
names=()
while IFS= read -r n; do
  [[ -n "$n" ]] && names+=("$n")
done < <(echo "$roster" | python3 -c 'import json,sys;print("\n".join(r["name"] for r in json.load(sys.stdin)[:int(sys.argv[1])]))' "$MAX_MAIL_THREADS")
if [[ "${#names[@]}" -eq 0 ]]; then
  echo "no live threads in the snapshot; nothing to re-wake."
  exit 0
fi

reply_count() {
  grep -rl "PROBE-OK" "$MAIL_HOME/inbox/$PROBE_INBOX/new" "$MAIL_HOME/inbox/$PROBE_INBOX/cur" 2>/dev/null \
    | wc -l | tr -d ' '
}

wave=0; sent=0
for name in "${names[@]}"; do
  agent-mail send --from "$SENDER" --to "$name@$RIG" \
    "hot-swap resume probe (script/zed-hotswap-mac.sh): zed restarted to load a fresh build. Reply with PROBE-OK when you are running again. No other action needed." \
    >/dev/null 2>&1 || true
  sent=$((sent + 1)); wave=$((wave + 1))
  if (( wave == MAX_MAIL_THREADS )); then
    wave=0
    echo "  wave sent ($sent/${#names[@]} pinged); waiting up to ${PROBE_WAIT}s for replies..."
    deadline=$(( $(date +%s) + PROBE_WAIT ))
    while (( $(date +%s) < deadline )); do
      (( $(reply_count) >= sent )) && break
      sleep 5
    done
    echo "  replies so far: $(reply_count)/$sent"
  fi
done
if (( wave != 0 )); then
  echo "  final wave sent; waiting up to ${PROBE_WAIT}s for replies..."
  deadline=$(( $(date +%s) + PROBE_WAIT ))
  while (( $(date +%s) < deadline )); do
    (( $(reply_count) >= sent )) && break
    sleep 5
  done
fi

# ---------- verdict ----------
echo "== verdict =="
python3 - "$MAIL_HOME" "$SNAP" "$MAX_MAIL_THREADS" <<'PYEOF'
import glob, json, os, sys
home, snap_path, cap = sys.argv[1], sys.argv[2], sys.argv[3]
snap = json.load(open(snap_path))
sent = [r["name"] for r in snap.get("threads", [])][: int(cap)]
not_woken = [r["name"] for r in snap.get("threads", [])][int(cap):]
ok = set()
base = os.path.join(home, "inbox", "hotswap-probe")
for f in glob.glob(os.path.join(base, "new", "*.json")) + glob.glob(os.path.join(base, "cur", "*.json")):
    try:
        d = json.load(open(f))
    except Exception:
        continue
    if "PROBE-OK" in d.get("body", ""):
        ok.add(d.get("from", "").split("@")[0])
live_now = set()
for f in glob.glob(os.path.join(home, "live", "*.json")):
    try:
        live_now.add(json.load(open(f)).get("name", ""))
    except Exception:
        pass
back = [n for n in sent if n in ok or n in live_now]
parked = [n for n in sent if n not in back]
print(f"resumed ({len(back)}/{len(sent)}):", ", ".join(back) or "-")
if parked:
    print(f"pinged but not back yet ({len(parked)}):", ", ".join(parked))
if not_woken:
    print(f"not woken ({len(not_woken)}) — only the {cap} most recent are re-woken (issue 099);")
    print("  each resumes on its own next mail, or click it open in the panel:")
    print(" ", ", ".join(not_woken))
with open(snap_path + ".verdict", "w") as f:
    json.dump({"resumed": back, "parked": parked, "not_woken": not_woken}, f, indent=1)
print("verdict file:", snap_path + ".verdict")
PYEOF
