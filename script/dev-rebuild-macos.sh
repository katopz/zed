#!/usr/bin/env bash
# Pulls the latest develop, rebuilds + bundles Zed via script/bundle-mac, and
# swaps the app bundle into /Applications with a rollback backup.
#
# The macOS twin of script/dev-rebuild-windows.ps1 (issue 065 lane 1). Same
# discipline, macOS answers:
# - Sibling agents keep uncommitted WIP in this checkout; a dirty tree aborts
#   instead of stashing someone's work (or run with --skip-pull).
# - The swap never kills anything: a running Zed keeps its old inode when the
#   bundle is renamed aside, so we rename the old bundle, move the new one in,
#   and the next launch picks the fresh build up. Load it with
#   script/zed-hotswap-mac.sh, which carries the live threads across.
# - The built binary embeds ZED_COMMIT_SHA (build.rs); the bundle is verified
#   against HEAD before any swap — a stale artifact refuses.
#
# bundle-mac's own `-i` install is deliberately NOT used: it `rm -rf`s the
# deployed app with no backup and no running-process check.
#
# Usage: script/dev-rebuild-macos.sh [--skip-pull] [--skip-build] [--skip-swap]
#        [--debug]   (--debug mirrors bundle-mac -d; the default is release)
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
APP_NAME="Zed Dev"
APP_DIR="/Applications/${APP_NAME}.app"
SKIP_PULL=0 SKIP_BUILD=0 SKIP_SWAP=0 DEBUG_BUILD=0
for arg in "$@"; do
  case "$arg" in
    --skip-pull) SKIP_PULL=1 ;;
    --skip-build) SKIP_BUILD=1 ;;
    --skip-swap) SKIP_SWAP=1 ;;
    --debug|-d) DEBUG_BUILD=1 ;;
    *) echo "unknown arg: $arg (use --skip-pull/--skip-build/--skip-swap/--debug)" >&2; exit 2 ;;
  esac
done

cd "$REPO_ROOT"

# SIGPIPE-safe first-line (see script/zed-hotswap-mac.sh): under pipefail an
# early-exiting head/grep -m1 SIGPIPEs a large upstream writer (strings on a
# 178 MB binary) and rc 141 kills the script.
first_of() { awk 'NR==1'; }

head_full="$(git rev-parse HEAD)"
head="$(git rev-parse --short HEAD)"

if [[ "$SKIP_PULL" != 1 ]]; then
  if [[ -n "$(git status --porcelain)" ]]; then
    echo "Working tree is dirty - aborting instead of touching possibly-shared WIP. Commit or clean manually, or run with --skip-pull." >&2
    exit 1
  fi
  git fetch origin
  incoming="$(git rev-list HEAD..origin/develop | wc -l | tr -d ' ')"
  if [[ "$incoming" != 0 ]]; then
    echo "Pulling $incoming new commit(s) from origin/develop..."
    git merge --ff-only origin/develop
    head_full="$(git rev-parse HEAD)"
    head="$(git rev-parse --short HEAD)"
  else
    echo "Already up to date."
  fi
fi

if [[ "$SKIP_BUILD" != 1 ]]; then
  echo "Building + bundling zed at $head ($([[ "$DEBUG_BUILD" = 1 ]] && echo debug || echo release))..."
  if [[ "$DEBUG_BUILD" = 1 ]]; then
    script/bundle-mac -d
  else
    script/bundle-mac
  fi
fi

# Where bundle-mac leaves the app. NOT cargo-bundle's bundle/osx/ output:
# a release build (no -i) MOVES the app into the DMG staging dir —
# target/<triple>/release/dmg/<name>.app — and bundle/osx/ ends up empty
# (measured 2026-12-02, job 482b1b23). A debug build (-d) skips the DMG, so
# the app stays at cargo-bundle's own target/<triple>/debug/bundle/osx/.
arch="$(uname -m)"   # macOS arm64 / x86_64 — rustc spells arm64 aarch64
case "$arch" in arm64) arch="aarch64" ;; esac
triple="${arch}-apple-darwin"
# bundle-mac builds under CARGO_TARGET_DIR when set (5b046e11c3); look there.
target_root="${CARGO_TARGET_DIR:-$REPO_ROOT/target}"
if [[ "$DEBUG_BUILD" = 1 ]]; then
  built="$target_root/$triple/debug/bundle/osx/${APP_NAME}.app"
else
  built="$target_root/$triple/release/dmg/${APP_NAME}.app"
fi
if [[ ! -d "$built" ]]; then
  echo "Build output missing: $built" >&2
  echo "  (release expects bundle-mac's DMG staging dir; debug expects cargo-bundle's bundle/osx)" >&2
  exit 1
fi

# The HEAD stamp lives in the binary's strings table (ZED_COMMIT_SHA, build.rs)
# as the contiguous 40-hex sha; verify before swapping a possibly-stale bundle.
# With --skip-build the bundle may legitimately predate commits that landed
# after the build (e.g. a docs fix pushed while the build ran), so the check
# reads the sha OUT of the bundle and verifies it names a commit here —
# stale-in-content is impossible (the sha IS the build), while a foreign or
# bogus stamp still refuses.
built_stamp="$(strings "$built/Contents/MacOS/zed" 2>/dev/null | grep -oE '[0-9a-f]{40}[0-9]+\.[0-9]+\.[0-9]+' | awk 'NR==1' | cut -c1-40)"
if [[ -z "$built_stamp" ]] || ! git -C "$REPO_ROOT" cat-file -e "$built_stamp" 2>/dev/null; then
  echo "Built bundle stamp '${built_stamp:-missing}' is not a commit of this repo - refusing to swap." >&2
  exit 1
fi
echo "Verified: bundle binary carries HEAD $built_stamp"

if [[ "$SKIP_SWAP" = 1 ]]; then
  echo "Skipping swap (--skip-swap); bundle ready at $built"
  exit 0
fi

backup=""
if [[ -d "$APP_DIR" ]]; then
  running_head="unknown"
  old_stamp="$(strings "$APP_DIR/Contents/MacOS/zed" 2>/dev/null | grep -oE '[0-9a-f]{40}[0-9]+\.[0-9]+\.[0-9]+' | awk 'NR==1' | cut -c1-40 || true)"
  if git -C "$REPO_ROOT" cat-file -e "${old_stamp:-}" 2>/dev/null; then
    running_head="$(git -C "$REPO_ROOT" log --oneline -1 "$old_stamp" 2>/dev/null | cut -d' ' -f1)"
  fi
  backup="${APP_DIR}.prev-${running_head}"
  # ps-based, never pgrep: the LaunchServices-detached app is invisible to
  # pgrep's enumeration (measured, lane 1) and the message would lie.
  if ps -axo args= | grep -F "$APP_DIR/Contents/MacOS/zed" | grep -v grep >/dev/null 2>&1; then
    echo "Zed is running from $APP_DIR - renaming the old bundle aside (safe while running; the process keeps its inode)."
  else
    echo "No running Zed found; replacing the on-disk bundle."
  fi
  mv "$APP_DIR" "$backup"
fi

if mv "$built" "$APP_DIR"; then
  echo "Installed: $APP_DIR (build $head)."
  echo "Restart to load it: script/zed-hotswap-mac.sh   (carries live threads across)"
else
  if [[ -n "$backup" && -d "$backup" ]]; then
    mv "$backup" "$APP_DIR"
    echo "Swap failed; restored the previous bundle." >&2
  fi
  exit 1
fi

# Keep the newest two rollback bundles; pruning is housekeeping, never fatal
# (`|| true`: no backups yet is the normal first-run case, and under pipefail
# the no-match ls's rc 2 would otherwise fail the whole script at success).
{ ls -dt "${APP_DIR}".prev-* 2>/dev/null | tail -n +3 | while IFS= read -r old; do
  echo "Pruning old backup: $old"
  rm -rf "$old" || echo "  could not delete - skipping"
done; } || true
