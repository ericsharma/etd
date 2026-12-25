#!/usr/bin/env bash
# Does et-link compile for iOS? An update of the dependencies can break that
# unseen: libc 0.2.190 took names away from iOS that netdev used (Cargo.toml).
# Runs on Linux too: `cargo check` reads only the Rust code, so where there is
# no iOS SDK, `true` stands in for the C compiler of the build scripts.
# scripts/build-ios.sh makes the real library, on a Mac.
set -euo pipefail
cd "$(dirname "$0")/.."

if ! command -v xcrun >/dev/null; then
  export CC_aarch64_apple_ios=true AR_aarch64_apple_ios=true SDKROOT=/usr
fi
cargo check -p et-link --target aarch64-apple-ios --locked
