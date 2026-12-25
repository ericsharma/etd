#!/usr/bin/env bash
# The manymux commit is written in three places and its version in three more,
# and the Rust version in both workflows. A bump that misses one gives etd, the
# app and the installed `mm` different protocols. CI runs this; it needs jq.
set -euo pipefail
cd "$(dirname "$0")/.."

bad=0
# same <what> <where> <value> <where> <value>
same() {
  if [ -n "$3" ] && [ "$3" = "$5" ]; then
    echo "OK: $1 $3 ($2, $4)"
  else
    echo "$1: $2 has \"$3\", $4 has \"$5\"" >&2
    bad=1
  fi
}

cargo_rev() { sed -n 's/^manymux = .*rev = "\([0-9a-f]*\)".*/\1/p' "$1"; }
rust() { sed -n 's/^ *RUSTUP_TOOLCHAIN: "\([^"]*\)".*/\1/p' ".github/workflows/$1"; }

rev=$(cargo_rev crates/etd/Cargo.toml)
same "manymux commit" crates/etd/Cargo.toml "$rev" crates/et-link/Cargo.toml "$(cargo_rev crates/et-link/Cargo.toml)"
same "manymux commit" crates/etd/Cargo.toml "$rev" flake.lock "$(jq -r .nodes.manymux.locked.rev flake.lock)"

tag=$(sed -n 's|.*"github:rayfish/manymux/\([^"]*\)".*|\1|p' flake.nix)
same "manymux version" "flake.nix (input)" "$tag" flake.lock "$(jq -r .nodes.manymux.original.ref flake.lock)"
same "manymux version" "flake.nix (input)" "$tag" "flake.nix (outputHashes)" \
  "$(sed -n 's/.*outputHashes\."manymux-\([^"]*\)".*/v\1/p' flake.nix)"

same "Rust" ci.yml "$(rust ci.yml)" release.yml "$(rust release.yml)"
exit "$bad"
