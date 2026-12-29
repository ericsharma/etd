#!/bin/sh
# Tests the release gate offline, with packages made here: broken ones fail
# smoke.sh at their check and are not published; install.sh then takes the
# older release for this machine, and a target whose package passed stays
# installable. No tag, no release, nothing installed outside a temporary folder.
#
#   selftest.sh <folder with etd, etd-ssh and etd-probe> [<older package>]
#
# The folder is one build, e.g. target/debug after `cargo build -p etd --bins`.
# The older package (a release for this machine, e.g. from `gh release
# download`) adds the upgrade to the good package's smoke test.
set -eu

SMOKE_HERE=$(cd "$(dirname "$0")" && pwd)
# shellcheck disable=SC1091 # checked by itself
. "$SMOKE_HERE/lib.sh"

if [ $# -lt 1 ] || [ $# -gt 2 ]; then
  echo "usage: selftest.sh <folder with etd, etd-ssh and etd-probe> [<older package>]" >&2
  exit 2
fi
build=$(cd "$1" && pwd)
older=${2:-}

work=$(mktemp -d "${TMPDIR:-/tmp}/etd-selftest.XXXXXX")
# shellcheck disable=SC2064 # $work is fixed now
trap "rm -rf '$work'" EXIT

# This machine's target as install.sh names it, and a machine of another one.
case $(uname -s) in
  Linux) os=unknown-linux-gnu other_machine="Darwin arm64" other=aarch64-apple-darwin ;;
  Darwin) os=apple-darwin other_machine="Linux x86_64" other=x86_64-unknown-linux-gnu ;;
  *) fail "selftest: no etd release for $(uname -s)" ;;
esac
case $(uname -m) in
  x86_64 | amd64) arch=x86_64 ;;
  aarch64 | arm64) arch=aarch64 ;;
  *) fail "selftest: no etd release for $(uname -m)" ;;
esac
target=$arch-$os
version=$("$build/etd" --version)
tag=v${version#etd }
# The build's own, whatever this checkout is at now.
SMOKE_REVISION=$("$build/etd" version --json | sed -n 's/.*"revision": "\(.*\)".*/\1/p')
[ -n "$SMOKE_REVISION" ] || fail "selftest: $build/etd does not name its revision"
export SMOKE_REVISION

pass() { echo "pass: $*"; }

# pack <tag> <folder> [<file>…]: etd-<tag>-<target>.tar.gz of the files in
# the folder (etd and etd-ssh), with its .sha256; prints its path.
pack() {
  out=$(mktemp -d "$work/pack.XXXXXX")/etd-$1-$target.tar.gz
  dir=$2
  shift 2
  [ $# -gt 0 ] || set -- etd etd-ssh
  # Quick, not small: a debug build has 200 MB.
  tar -cf - -C "$dir" "$@" | gzip -1 >"$out"
  echo "$(sha256 "$out")  ${out##*/}" >"$out.sha256"
  echo "$out"
}

# stub <tag>: a package whose etd only says its version, as install.sh runs it.
stub() {
  mkdir -p "$work/stub-$1"
  printf '#!/bin/sh\necho "etd %s"\n' "${1#v}" >"$work/stub-$1/etd"
  printf '#!/bin/sh\necho stub\n' >"$work/stub-$1/etd-ssh"
  chmod +x "$work/stub-$1/etd" "$work/stub-$1/etd-ssh"
  pack "$1" "$work/stub-$1"
}

# gate <tag> <package> <check>: smoke.sh as build.yml runs it, and the package
# is published only when it passes. <check> is the one that must fail, or ok.
gate() {
  if out=$("$SMOKE_HERE/smoke.sh" "$2" "$1" "$target" "$build/etd-probe" ${older:+"$older"} 2>&1); then
    publish "$1" "$target" "$2"
    got=ok
  else
    got=$(echo "$out" | sed -n 's/^FAIL \([a-z]*\):.*/\1/p' | head -n 1)
  fi
  [ "$got" = "$3" ] || fail "selftest: smoke.sh: expected $3, got ${got:-nothing}: $out"
  if [ "$got" = ok ]; then
    grep -qx "$1 $target" "$SMOKE_WWW/published" || fail "selftest: the good package is not published"
  else
    ! grep -qx "$1 $target" "$SMOKE_WWW/published" || fail "selftest: a broken package is published"
  fi
}

# fresh: a release server with nothing on it.
fresh() {
  SMOKE_WWW=$work/www.$1
  mkdir "$SMOKE_WWW"
  : >"$SMOKE_WWW/published"
}

# installs <what> <expected version|-> [VAR=value…]: install.sh into a folder
# with an old etd; - expects that it finds nothing and leaves the old etd.
installs() {
  what=$1 want=$2
  shift 2
  bin=$work/bin.$what
  mkdir "$bin"
  echo old >"$bin/etd"
  if [ "$want" = - ]; then
    out=$(install_sh "$bin" "$@" 2>&1) && fail "selftest: $what: install.sh installed: $out"
    case $out in *"cannot find the newest release"*) ;; *) fail "selftest: $what: install.sh says: $out" ;; esac
    [ "$(cat "$bin/etd")" = old ] || fail "selftest: $what: the old etd is changed"
  else
    out=$(install_sh "$bin" "$@" 2>&1) || fail "selftest: $what: install.sh fails: $out"
    [ "$("$bin/etd" --version)" = "etd ${want#v}" ] || fail "selftest: $what: installed $("$bin/etd" --version), expected $want: $out"
  fi
}

mkdir "$work/real"
cp "$build/etd" "$build/etd-ssh" "$work/real/"

# Broken packages: each fails its check and is not published.
fresh broken
good=$(pack "$tag" "$work/real")
bad=$(pack "$tag" "$work/real")
echo "$(printf '%064d' 0)  ${bad##*/}" >"$bad.sha256"
gate "$tag" "$bad" checksum
pass "a package with another sum is not published"
gate "$tag" "$(pack "$tag" "$work/real" etd)" package
pass "a package without etd-ssh is not published"
gate "$tag" "$(stub "$tag")" package
pass "a package with a script for etd is not published"
gate v0.0.0 "$(pack v0.0.0 "$work/real")" version
pass "a package whose etd has another version than the tag is not published"
own=$SMOKE_REVISION
SMOKE_REVISION=$(printf '%040d' 0)
gate "$tag" "$good" version
SMOKE_REVISION=$own
pass "a package whose etd was built from another commit than the tag's is not published"

# The good one passes the whole smoke test.
gate "$tag" "$good" ok
pass "the good package is published${older:+ (upgrade from $older)}"

# This machine's package failed: install.sh takes the older release for it,
# and the other machine the new one, whose package passed on its own runner.
fresh fallback
publish v0.0.0 "$target" "$(stub v0.0.0)"
publish "$tag" "$other" "$(stub "$tag")"
gate "$tag" "$bad" checksum
list "$tag" v0.0.0
installs fallback v0.0.0
pass "a broken package for $target leaves $target at the older release"
installs other "$tag" SMOKE_UNAME="$other_machine"
pass "the release stays installable for $other"

# This machine's package never came (no runner, a build that failed).
fresh missing
publish v0.0.0 "$target" "$(stub v0.0.0)"
publish "$tag" "$other" "$(stub "$tag")"
list "$tag" v0.0.0
installs missing v0.0.0
pass "a missing package for $target leaves $target at the older release"
list "$tag"
installs none -
pass "with no release for $target install.sh changes nothing"

echo "the release gate's selftest passed"
