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
  files=$(git -c core.quotePath=false diff --name-only --no-renames "$base" "$head")
else
  echo "macos everything (no base $base)"
  echo "lifecycle everything (no base $base)"
  exit 0
fi

# The rules are those of the owner's review: .etd/checks.json (Board #405).
# In its paths `*` is any characters, `/` too, as in a `case`.
rules=.etd/checks.json
command -v jq >/dev/null || { echo "affected.sh needs jq, to read $rules" >&2 && exit 1; }
# rule <check> <jq path>: a list of that check, one entry a line.
rule() { jq -r --arg name "$1" ".checks[] | select(.name == \$name) | $2 // [] | .[]" "$rules"; }
mac_paths=$(rule macos-check .paths)
mac_code=$(rule macos-check .code.paths)
mac_words=$(rule macos-check .code.words)
stress_paths=$(rule stress .paths)
if [ -z "$mac_paths" ] || [ -z "$mac_words" ] || [ -z "$stress_paths" ]; then
  echo "affected.sh: $rules has no macos-check or no stress" >&2
  exit 1
fi

# among <file> <patterns, one a line>
among() {
  local pattern
  while IFS= read -r pattern; do
    # shellcheck disable=SC2053 # a pattern
    [[ "$1" == $pattern ]] && return 0
  done <<<"$2"
  return 1
}
# platform <file>: its text at the base or at the head has code for one system.
platform() {
  { git show "$base:$1" 2>/dev/null || true; git show "$head:$1" 2>/dev/null || true; } | grep -qF "$mac_words"
}

while IFS= read -r f; do
  [ -n "$f" ] || continue
  if among "$f" "$mac_paths" || { among "$f" "$mac_code" && platform "$f"; }; then echo "macos $f"; fi
  if among "$f" "$stress_paths"; then echo "lifecycle $f"; fi
done <<<"$files"
