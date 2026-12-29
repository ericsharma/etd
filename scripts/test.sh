#!/usr/bin/env bash
# All tests, as CI runs them, and at the end the ones that did not run. A test
# without its program (mm, node) passes and tests nothing; this lists each one,
# with what it lacked (crates/etd/tests/support/tools.rs). With
# ETD_REQUIRE_TOOLS=1 a missing program fails, as in CI. Arguments go to
# cargo test: `scripts/test.sh -p et-link --test live`. It records nothing:
# for the owner's review, `scripts/check.sh rust-tests` runs this.
set -euo pipefail
cd "$(dirname "$0")/.."

if ! scripts/check-test-tools.sh; then
  if [ "${ETD_REQUIRE_TOOLS:-}" = 1 ]; then
    echo "Tests that need these will fail." >&2
  else
    echo "Tests that need these will be skipped, and listed at the end." >&2
  fi
fi
# With --workspace, cargo takes no notice of -p.
all=(--workspace)
for arg in "$@"; do
  case "$arg" in
    --) break ;;
    -p* | --package*) all=() ;;
  esac
done
skipped=$(mktemp)
trap 'rm -f "$skipped"' EXIT
rc=0
ETD_SKIPPED="$skipped" env -u TMUX cargo test --locked ${all[@]+"${all[@]}"} "$@" || rc=$?
if [ -s "$skipped" ]; then
  echo >&2
  echo "SKIPPED: $(wc -l <"$skipped" | tr -d ' ') tests passed without running:" >&2
  sort "$skipped" | sed 's/^/  /' >&2
else
  echo "No test was skipped."
fi
exit "$rc"
