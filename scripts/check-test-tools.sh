#!/usr/bin/env bash
# The programs that the tests need besides cargo: node for the fake Pi, at the
# highest version a test asks for (`tools::node(…)`), tmux, and mm at the
# commit that etd pins. Where they are required (CI), a test without its
# program fails (crates/etd/tests/support/tools.rs), late and one by one; this
# says it at once, before the tests. Exits 1 when one is missing.
set -euo pipefail
cd "$(dirname "$0")/.."

bad=0
missing() {
  echo "missing: $*" >&2
  bad=1
}
# at_least <have> <need>: versions as 22.18 or 22.23.5.
at_least() {
  [ "$(printf '%s\n%s\n' "$2" "$1" | sort -t. -k1,1n -k2,2n -k3,3n | head -1)" = "$2" ]
}

need=$(grep -rhoE 'tools::node\([0-9]+, *[0-9]+\)' crates --include='*.rs' |
  sed -E 's/.*\(([0-9]+), *([0-9]+)\)/\1.\2/' | sort -t. -k1,1n -k2,2n | tail -1)
have=$(node --version 2>/dev/null | sed 's/^v//' || true)
if [ -n "$have" ] && at_least "$have" "$need"; then
  echo "OK: node $have (the tests need $need)"
else
  missing "node $need or later (PATH has ${have:-none})"
fi

if tmux=$(tmux -V 2>/dev/null); then
  echo "OK: $tmux"
else
  missing "tmux"
fi

rev=$(sed -n 's/^manymux = .*rev = "\([0-9a-f]*\)".*/\1/p' crates/etd/Cargo.toml)
mm=$(mm --version 2>/dev/null || true)
# "mm 0.2.2 (ee00f078)"; a build by cargo install says "(ee00f078-dirty)".
if [[ "$mm" == *"(${rev:0:8}"* ]]; then
  echo "OK: $mm (pinned ${rev:0:8})"
else
  missing "mm at ${rev:0:8} (PATH has ${mm:-none}): cargo install --locked --git https://github.com/rayfish/manymux --rev $rev --bin mm manymux"
fi
exit "$bad"
