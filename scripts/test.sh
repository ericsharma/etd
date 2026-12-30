#!/usr/bin/env bash
# All tests, as CI runs them, and at the end the ones that did not run:
# cargo-nextest runs the tests of all binaries side by side, each in a process
# of its own (.config/nextest.toml), then cargo the doc tests, which nextest
# does not have. A test without its program (mm, node) passes and tests
# nothing; this lists each one, with what it lacked
# (crates/etd/tests/support/tools.rs). With ETD_REQUIRE_TOOLS=1 a missing
# program fails, as in CI. Arguments go to cargo nextest run:
# `scripts/test.sh -p et-link --test live`; such a part has no doc tests. It
# records nothing: for the owner's review, `scripts/check.sh rust-tests` runs
# this.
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
docs=1
for arg in "$@"; do
  case "$arg" in
    --no-fail-fast) continue ;;
    -p* | --package*) all=() ;;
  esac
  docs=
  [ "$arg" != -- ] || break
done
skipped=$(mktemp)
trap 'rm -f "$skipped"' EXIT
export ETD_SKIPPED="$skipped"
rc=0
env -u TMUX cargo nextest run --locked ${all[@]+"${all[@]}"} "$@" || rc=$?
# No test matches: 4, which says something else in check.sh.
[ "$rc" != 4 ] || rc=1
if [ -n "$docs" ]; then
  # Their output only when one fails: etd check keeps the last 20 lines, and
  # those are to name the tests that failed above.
  doc=0
  said=$(env -u TMUX cargo test --doc --locked --workspace "$@" 2>&1) || doc=$?
  if [ "$doc" = 0 ]; then
    echo "The doc tests passed."
  else
    printf '%s\n' "$said" >&2
    [ "$rc" != 0 ] || rc=$doc
  fi
fi
if [ -s "$skipped" ]; then
  echo >&2
  echo "SKIPPED: $(wc -l <"$skipped" | tr -d ' ') tests passed without running:" >&2
  sort "$skipped" | sed 's/^/  /' >&2
else
  echo "No test was skipped."
fi
exit "$rc"
