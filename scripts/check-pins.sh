#!/usr/bin/env bash
# The manymux commit is written in five places and its version in three more,
# and the Rust version in three workflows and build-ios.sh. A bump that misses one gives etd, the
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

same "manymux commit" crates/etd/Cargo.toml "$rev" flake.nix \
  "$(sed -n 's|.*"github:rayfish/manymux/\([^"]*\)".*|\1|p' flake.nix)"
same "manymux commit" crates/etd/Cargo.toml "$rev" service.rs \
  "$(sed -n 's/^const MM_COMMIT: &str = "\([^"]*\)";/\1/p' crates/etd/src/service.rs)"

version=$(sed -n '/^name = "manymux"$/,/^version/s/^version = "\(.*\)"/\1/p' Cargo.lock)
same "manymux version" Cargo.lock "$version" "flake.nix (outputHashes)" \
  "$(sed -n 's/.*outputHashes\."manymux-\([^"]*\)".*/\1/p' flake.nix)"
same "manymux version" Cargo.lock "$version" service.rs \
  "$(sed -n 's/^const MM_VERSION: &str = "\([^"]*\)";/\1/p' crates/etd/src/service.rs)"

same "Rust" ci.yml "$(rust ci.yml)" build.yml "$(rust build.yml)"
same "Rust" ci.yml "$(rust ci.yml)" macos.yml "$(rust macos.yml)"
same "Rust" ci.yml "$(rust ci.yml)" build-ios.sh "$(sed -n 's/^TC=.*:-\([0-9.]*\)-.*/\1/p' scripts/build-ios.sh)"
exit "$bad"
