#!/usr/bin/env bash
# Do the tests that need node or mm fail where they are required? Inside
# `nix develop`, those tests run with a PATH that has neither:
# - required (ETD_REQUIRE_TOOLS=1, and CI=true): each such test fails;
# - not required: they pass, and ETD_SKIPPED lists every one.
# Exits 0 when all three hold.
set -uo pipefail
cd "$(dirname "$0")/.." || exit

exes() { cargo test --locked --no-run --message-format=json "$@" 2>/dev/null | jq -r 'select(.executable != null and .target.kind == ["test"]) | .executable'; }
bins="$(exes -p et-link --test live --test manymux) $(exes -p etd --test tools --test manymux)"
filters=(managed:: the_extension_drives_pi manymux_through_et_link manymux_through_etd the_programs_of_the_tests)
bare=/usr/bin:/bin # no node, no mm

ok=1
for mode in ETD_REQUIRE_TOOLS=1 CI=true; do
  failed=0
  for b in $bins; do
    out=$(env -u TMUX -u CI -u ETD_REQUIRE_TOOLS PATH="$bare" "$mode" "$b" "${filters[@]}" 2>&1)
    failed=$((failed + $(grep -c 'this run requires it' <<<"$out")))
    grep -E '^test result' <<<"$out" | sed "s|^|  $(basename "$b"): |"
  done
  echo "$mode: $failed tests failed for a missing program"
  [ "$failed" -gt 0 ] || ok=0
done

skipped=$(mktemp)
rc=0
for b in $bins; do
  env -u TMUX -u CI -u ETD_REQUIRE_TOOLS PATH="$bare" ETD_SKIPPED="$skipped" "$b" "${filters[@]}" >/dev/null 2>&1 || rc=1
done
echo "not required: exit $rc, $(wc -l <"$skipped" | tr -d ' ') skips listed:"
sort "$skipped" | sed 's/^/  /'
[ "$rc" = 0 ] && [ -s "$skipped" ] || ok=0
rm -f "$skipped"
if [ "$ok" = 1 ]; then
  echo "OK: required, a missing program fails; else it is listed"
else
  echo "FAILED" && exit 1
fi
