#!/usr/bin/env bash
# Which of the targeted checks does a change need? `scripts/affected.sh <base>
# [<head>]` prints one line for each reason, and nothing when it needs neither:
#   macos <file>      scripts/check.sh macos-check on a Mac: platform code
#                     (a .rs file with cfg(target_os) or cfg(unix), before or
#                     after), processes, the Swift bridge, dependencies.
#   lifecycle <file>  scripts/stress.sh: what starts, ends, or retries a
#                     daemon, a live session or a managed Pi.
# macos.yml runs it on each push to main; run it before a push of such a change:
#   scripts/affected.sh origin/main HEAD
# A base that git does not know (a new branch) counts as all changed.
set -euo pipefail
cd "$(dirname "$0")/.."

base=${1:?usage: scripts/affected.sh <base> [<head>]}
head=${2:-HEAD}

if git rev-parse --quiet --verify "$base^{commit}" >/dev/null; then
  files=$(git diff --name-only "$base" "$head")
else
  echo "macos everything (no base $base)"
  echo "lifecycle everything (no base $base)"
  exit 0
fi

# platform <file>: its text at the base or at the head has code for one system.
platform() {
  local pattern='target_os|cfg\((not\()?(unix|windows)'
  { git show "$base:$1" 2>/dev/null || true; git show "$head:$1" 2>/dev/null || true; } | grep -qE "$pattern"
}

for f in $files; do
  case "$f" in
    crates/et-link/* | apple/* | scripts/build-ios.sh | scripts/check.sh | scripts/check-apple.sh | Cargo.lock | Cargo.toml | crates/*/Cargo.toml | crates/*/build.rs | \
      crates/etd/src/live/* | crates/etd/src/logbook/capture.rs | crates/etd/src/logbook/processes.rs | crates/etd/src/service.rs | \
      .github/workflows/*)
      echo "macos $f" ;;
    *.rs) if platform "$f"; then echo "macos $f"; fi ;;
  esac
  case "$f" in
    crates/etd/src/live/* | crates/etd/src/server/mod.rs | crates/etd/src/main.rs | crates/etd/src/lock.rs | \
      crates/etd/src/logbook/processes.rs | crates/et-link/tests/live.rs | crates/et-link/tests/live/* | \
      crates/et-link/tests/support/rpc_pi.js | crates/etd/tests/daemon.rs | crates/etd/tests/stop.rs | crates/etd/tests/lock.rs | \
      scripts/stress.sh)
      echo "lifecycle $f" ;;
  esac
done
