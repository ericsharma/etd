#!/usr/bin/env bash
# The lifecycle tests, again and again, on a busy machine: what starts, ends
# or retries a daemon, a live session or a managed Pi. A race passes on an
# idle machine and fails under load (c798f34: a retry in the 100 ms before a
# crashed session was dropped). For a change that scripts/affected.sh calls
# `lifecycle`, before the push.
#
#   scripts/stress.sh [-n RUNS] [-l LOAD] [-- cargo test arguments]
#
# RUNS rounds (default 10) with LOAD busy loops beside them (default: one per
# CPU). Each round runs et-link's live tests (managed Pi included) and etd's
# daemon, stop and lock tests, or what the cargo test arguments say. The tools
# are required: a skipped test fails. The output of each failed round stays in
# target/stress/. Exits 1 when a round failed.
set -euo pipefail
cd "$(dirname "$0")/.."

runs=10
load=$(getconf _NPROCESSORS_ONLN)
while getopts n:l: opt; do
  case "$opt" in
    n) runs=$OPTARG ;;
    l) load=$OPTARG ;;
    *) echo "usage: scripts/stress.sh [-n RUNS] [-l LOAD] [-- cargo test arguments]" >&2 && exit 2 ;;
  esac
done
shift $((OPTIND - 1))

if [ $# -gt 0 ]; then
  sets=("$*")
else
  sets=("-p et-link --test live" "-p etd --test daemon --test stop --test lock")
fi
export ETD_REQUIRE_TOOLS=1
for set in "${sets[@]}"; do
  # shellcheck disable=SC2086 # a set is several arguments
  cargo test --locked $set --no-run
done

busy=()
stop() { [ ${#busy[@]} -eq 0 ] || kill "${busy[@]}" 2>/dev/null || true; }
trap stop EXIT
for _ in $(seq "$load"); do
  sh -c 'while :; do :; done' &
  busy+=($!)
done

out=target/stress
mkdir -p "$out"
failed=0
for run in $(seq "$runs"); do
  log="$out/$run.log"
  ok=1
  for set in "${sets[@]}"; do
    # shellcheck disable=SC2086
    env -u TMUX cargo test --locked $set >>"$log" 2>&1 || ok=0
  done
  if [ "$ok" = 1 ]; then
    rm -f "$log"
    echo "round $run/$runs: ok"
  else
    failed=$((failed + 1))
    echo "round $run/$runs: FAILED ($log):"
    grep -E '^test .* FAILED$|panicked at' "$log" | head -5 | sed 's/^/  /'
  fi
done
echo "$((runs - failed)) of $runs rounds passed, with $load busy loops beside them"
[ "$failed" = 0 ]
