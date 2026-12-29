#!/usr/bin/env bash
# Do etd, et-link and their tests compile for macOS, and et-link for iOS? Code
# under cfg(target_os), or a visibility that only one system needs, builds on
# Linux and breaks the Mac unseen: a4e7492 (capture::args) did. An update of a
# dependency can break iOS alone: libc 0.2.190 took names away from iOS that
# iroh 1.4's netdev used.
#
# scripts/check.sh runs it as `ios-check`, and with --etlink as `macos-check`.
#
# On Linux (CI's job `pins, shellcheck, iOS`, at each push), with rustup:
# `cargo check` reads only the Rust code, so where there is no Apple SDK,
# `true` stands in for the C compiler of the build scripts. It does not link.
# On a Mac: clippy for macOS, as the nightly run has it, and with --etlink
# also scripts/build-ios.sh: the real library, the Swift package EtLink linked
# for iOS, and its tests. For a change that needs it
# (scripts/affected.sh): by macos.yml, or on a Mac by hand.
set -euo pipefail
cd "$(dirname "$0")/.."

etlink=0
case "${1:-}" in
  --etlink) etlink=1 ;;
  "") ;;
  *) echo "usage: scripts/check-apple.sh [--etlink]" >&2 && exit 2 ;;
esac

if [ "$(uname -s)" = Darwin ]; then
  mac="macOS ($(uname -m))"
  cargo clippy --workspace --all-targets --locked -- -D warnings
  if command -v rustup >/dev/null; then
    rustup target add aarch64-apple-ios >/dev/null
  fi
else
  mac=aarch64-apple-darwin
  rustup target add "$mac" aarch64-apple-ios >/dev/null
  export CC_aarch64_apple_darwin=true AR_aarch64_apple_darwin=true
  export CC_aarch64_apple_ios=true AR_aarch64_apple_ios=true SDKROOT=/usr
  cargo check --workspace --all-targets --locked --target "$mac"
fi
echo "OK: the workspace and its tests compile for $mac"

if [ "$etlink" = 1 ]; then
  scripts/build-ios.sh
else
  cargo check -p et-link --target aarch64-apple-ios --locked
  echo "OK: et-link compiles for aarch64-apple-ios"
fi
