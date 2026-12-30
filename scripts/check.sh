#!/usr/bin/env bash
# The named checks of this repository, for the owner's review on the Board:
#
#   scripts/check.sh <name>            the whole suite, recorded as "<name>"
#   scripts/check.sh <name> <args…>    a part of it, recorded as "<name> (focused)"
#   scripts/check.sh --list            the names, their scope and what they need
#
# It runs itself under `etd check --name`, so the exit code and the end of the
# output are kept on the tree of the checkout as it is now, also when it fails
# (a commit of exactly that has the check). The Board compares runs by name:
# a focused run has another one, and never stands for its suite.
#
# Exits with the check's own code, or:
#   2  not a check: nothing ran, nothing is recorded
#   3  something it needs is missing, each thing named: it did not run
#   4  it passed, but the checkout changed while it ran: run it again
# 3 and 4 are recorded under the check's name. Without etd on PATH (CI) it
# runs the same and records nothing.
#
# docs/DEVELOPMENT.md#named-checks has the scope of each. Do not rename one,
# nor change what it covers without saying so there.
set -euo pipefail
cd "$(dirname "$0")/.."

list() {
  cat <<'LIST'
rust-format        the format of every crate; needs Rust with rustfmt
rust-clippy        clippy on every crate and its tests, warnings are errors; needs Rust with clippy
rust-tests         every test of the workspace, none skipped; needs Rust, cargo-nextest, node, tmux, mm
protocol-contract  part of rust-tests: the wire types and the fixtures shared with the apps; needs Rust
live-integration   part of rust-tests: live and managed sessions, the daemon, manymux; needs Rust, cargo-nextest, node, tmux, mm
macos-check        clippy on macOS, the Swift package EtLink linked for iOS, and its tests; needs a Mac with Xcode, Rust, rustup
ios-check          the workspace compiles for macOS, et-link for iOS, neither linked; needs Rust, rustup
LIST
}

usage() {
  { echo "usage: scripts/check.sh <name> [args for a focused run…]"; list; } >&2
  exit 2
}

inner=
case "${1:-}" in
  --list) list && exit 0 ;;
  --run) inner=1 && shift ;; # under etd check
esac
suite=${1:-}
case "$suite" in
  rust-format | rust-clippy | rust-tests | protocol-contract | live-integration) ;;
  macos-check | ios-check)
    [ $# -eq 1 ] || { echo "$suite takes no arguments" >&2 && exit 2; } ;;
  *) usage ;;
esac
shift
name=$suite
[ $# -eq 0 ] || name="$suite (focused)"

if [ -z "$inner" ]; then
  if command -v etd >/dev/null; then
    exec etd check --name "$name" -- scripts/check.sh --run "$suite" "$@"
  fi
  echo "$name: no etd on PATH, the result is not recorded" >&2
fi

missing=0
lacks() {
  echo "missing: $*" >&2
  missing=1
}
rust=$(rustc --version 2>/dev/null | cut -d' ' -f2 || true)
# needs_rust [fmt|clippy|nextest]: the version of CI; another one has other lints.
needs_rust() {
  local want
  want=$(sed -n 's/^ *RUSTUP_TOOLCHAIN: "\([^"]*\)".*/\1/p' .github/workflows/ci.yml)
  [ "$rust" = "$want" ] ||
    lacks "Rust $want (PATH has ${rust:-none}): run it in \`nix develop\`, or with rustup and RUSTUP_TOOLCHAIN=$want"
  cargo --version >/dev/null 2>&1 || lacks "cargo"
  [ $# -eq 0 ] || cargo "$1" --version >/dev/null 2>&1 || lacks "cargo $1"
}
needs_rustup() {
  command -v rustup >/dev/null || lacks "rustup, for the Apple targets (\`nix develop\` has none)"
}
case "$suite" in
  rust-format) needs_rust fmt ;;
  rust-clippy) needs_rust clippy ;;
  protocol-contract) needs_rust ;;
  rust-tests | live-integration)
    needs_rust nextest
    # A focused run may need none of them; a test that does fails without.
    [ $# -gt 0 ] || scripts/check-test-tools.sh || missing=1 ;;
  ios-check)
    # On a Mac, check-apple.sh has clippy for macOS where Linux has cargo check.
    if [ "$(uname -s)" = Darwin ]; then needs_rust clippy; else needs_rust; fi
    needs_rustup ;;
  macos-check)
    needs_rust clippy
    needs_rustup
    if [ "$(uname -s)" != Darwin ]; then
      lacks "a Mac (this is $(uname -s)): scripts/check.sh ios-check compiles for it anywhere"
    elif ! xcodebuild -version >/dev/null 2>&1; then
      lacks "Xcode (xcodebuild -version)"
    fi ;;
esac
if [ "$missing" = 1 ]; then
  echo "$name: DID NOT RUN, for what is missing above" >&2
  exit 3
fi

# The tree of the checkout as it is, as etd check takes it: a commit of
# exactly this has it. The checkout's own index stays as it is.
tree() {
  local dir index rc=0
  index=$(git rev-parse --git-path index 2>/dev/null) || return 0
  dir=$(mktemp -d)
  # With its time, by which git knows which files to read again.
  [ ! -f "$index" ] || cp -p "$index" "$dir/index"
  GIT_INDEX_FILE="$dir/index" git add -A && GIT_INDEX_FILE="$dir/index" git write-tree || rc=$?
  rm -f "$dir/index"
  rmdir "$dir"
  return "$rc"
}

contract=(-p et-proto -p et-transcript -p et-link --lib --test contract --test transcripts)
live=(-p et-link -p etd --test live --test manymux --test daemon)
xcode=()
# One agent at a time uses Xcode on a machine (etd Board #143).
if [ "$suite" = macos-check ] && command -v etd >/dev/null; then
  xcode=(etd lock run --label macos-check xcode --)
fi

export ETD_REQUIRE_TOOLS=1 # a test without its program fails
before=$(tree)
rc=0
case "$name" in
  rust-format) cargo fmt --all --check ;;
  "rust-format (focused)") cargo fmt --check "$@" ;;
  rust-clippy) cargo clippy --workspace --all-targets --locked -- -D warnings ;;
  "rust-clippy (focused)") cargo clippy --all-targets --locked "$@" -- -D warnings ;;
  rust-tests*) scripts/test.sh --no-fail-fast "$@" ;;
  protocol-contract*) env -u TMUX cargo test --locked --no-fail-fast "${contract[@]}" "$@" ;;
  live-integration*) scripts/test.sh --no-fail-fast "${live[@]}" "$@" ;;
  macos-check) ${xcode[@]+"${xcode[@]}"} scripts/check-apple.sh --etlink ;;
  ios-check) scripts/check-apple.sh ;;
esac || rc=$?
after=$(tree) || after=unknown

on="tree ${before:0:7}, $(uname -sm), Rust $rust"
if [ "$before" != "$after" ]; then
  echo "$name: the checkout changed while it ran (tree ${before:0:7}, then ${after:0:7}), so this is a result for neither. Run it again. Changed:" >&2
  git diff-tree -r --name-only "$before" "$after" | sed -n '1,5s/^/  /p' >&2 || true
  [ "$rc" != 0 ] || rc=4
fi
if [ $# -gt 0 ]; then
  echo "$name: only \"$*\", it does not stand for $suite"
fi
if [ "$rc" = 0 ]; then
  echo "$name: passed ($on)"
else
  echo "$name: FAILED, exit $rc ($on)"
fi
exit "$rc"
