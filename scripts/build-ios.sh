#!/usr/bin/env bash
# Builds et-link for Apple platforms. Run on a Mac with Xcode and rustup.
# Output (not in git):
#   apple/EtLink/EtLinkFFI.xcframework      iOS device, iOS simulator, macOS
#   apple/EtLink/Sources/EtLink/et_link.swift  the generated Swift API
# Then it runs the Swift package's tests on this Mac.
set -euo pipefail
cd "$(dirname "$0")/.."
ROOT="$PWD"
PKG="$ROOT/apple/EtLink"
GEN="$ROOT/target/uniffi-swift"
# The Rust version of CI (scripts/check-pins.sh). On some Macs the default
# toolchain is x86_64 (Rosetta); build natively.
TC="${RUST_TOOLCHAIN:-1.99.0-aarch64-apple-darwin}"
MAC=aarch64-apple-darwin
TARGETS=(aarch64-apple-ios aarch64-apple-ios-sim "$MAC")
# Match the app (iOS 18) and the package (macOS 15), or the C parts (ring)
# are built for the SDK version and the linker warns.
export MACOSX_DEPLOYMENT_TARGET=15.0 IPHONEOS_DEPLOYMENT_TARGET=18.0

add=()
for t in "${TARGETS[@]}"; do add+=(--target "$t"); done
# --force-non-host: rustup itself may be the x86_64 one.
rustup toolchain install "$TC" --profile minimal --force-non-host "${add[@]}" >/dev/null

# --locked: a libc after the 0.2.189 in Cargo.lock does not build for iOS.
for t in "${TARGETS[@]}"; do
  cargo "+$TC" rustc --locked -p et-link --release --lib --crate-type staticlib --target "$t"
done

rm -rf "$GEN" && mkdir -p "$GEN/headers"
# With --release and --target it uses what the loop above built for the Mac;
# any other profile would build iroh once more.
cargo "+$TC" run --locked -p et-link --release --target "$MAC" --bin uniffi-bindgen -- generate \
  --library "target/$MAC/release/libet_link.a" --language swift --out-dir "$GEN"
# The xcframework wants one header directory with a module.modulemap.
cp "$GEN/et_linkFFI.h" "$GEN/headers/"
cp "$GEN/et_linkFFI.modulemap" "$GEN/headers/module.modulemap"

args=()
for t in "${TARGETS[@]}"; do
  args+=(-library "target/$t/release/libet_link.a" -headers "$GEN/headers")
done
xcodebuild -create-xcframework "${args[@]}" -output "$GEN/EtLinkFFI.xcframework"
# Everything is built: only now the old library and its API go, both at once.
mkdir -p "$PKG/Sources/EtLink"
rm -rf "$PKG/EtLinkFFI.xcframework"
mv "$GEN/EtLinkFFI.xcframework" "$PKG/EtLinkFFI.xcframework"
cp "$GEN/et_link.swift" "$PKG/Sources/EtLink/et_link.swift"

# A static library does not say which system libraries it needs, so link it
# once for iOS, as the app does: the package's tests, with the libraries that
# Package.swift names. Then run them, on macOS.
(cd "$PKG" && xcodebuild build-for-testing -quiet -scheme EtLink -destination 'generic/platform=iOS Simulator' \
  ARCHS=arm64 -derivedDataPath "$ROOT/target/xcode")
(cd "$PKG" && swift test)
echo "OK: $PKG/EtLinkFFI.xcframework + Sources/EtLink/et_link.swift"
