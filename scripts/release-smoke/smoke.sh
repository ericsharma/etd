#!/bin/sh
# The release smoke test: build.yml runs it on each platform's package, on
# that platform, before the package joins the release (gate.sh). A package
# that fails gets no file on the release, so install.sh, which takes the
# newest release with a file for its machine, keeps the older one there; the
# other platforms do not wait for it. A minute, offline: install.sh gets its
# files from fixtures/curl, and etd and etd-probe meet on 127.0.0.1.
#
#   smoke.sh <etd-TAG-TARGET.tar.gz> <tag> <target> <etd-probe> [<older package>]
#
# The .sha256 lies beside the package. etd-probe is built from the same commit:
# this checkout's HEAD, the tag's, which etd must name too (SMOKE_REVISION: what
# it must name instead, for a build of a checkout with changes).
# With an older package (the last release for this target), its etd runs
# first, and the new one must keep its key and its paired device.
#
# Checks: checksum, package, version, install, start, protocol, session, stop.
# selftest.sh tests this script with broken packages. SMOKE_KEEP=1 keeps its
# files and logs.
set -eu

SMOKE_HERE=$(cd "$(dirname "$0")" && pwd)
# shellcheck disable=SC1091 # checked by itself
. "$SMOKE_HERE/lib.sh"

if [ $# -lt 4 ] || [ $# -gt 5 ]; then
  echo "usage: smoke.sh <etd-TAG-TARGET.tar.gz> <tag> <target> <etd-probe> [<older package>]" >&2
  exit 2
fi
package=$1 tag=$2 target=$3 probe=$4 older=${5:-}
name=etd-$tag-$target.tar.gz
version=${tag#v}
revision=${SMOKE_REVISION:-$(git -C "$SMOKE_HERE" rev-parse HEAD)}

work=$(mktemp -d "${TMPDIR:-/tmp}/etd-smoke.XXXXXX")
daemon=
# stop_daemon: TERM, and its exit code in $code. etd takes its status away
# before it ends; a `wait` alone would hang on an etd that does not end.
stop_daemon() {
  code=0
  [ -n "$daemon" ] || return 0
  kill -TERM "$daemon" 2>/dev/null || true
  n=0
  while [ -e "$work/etd/status.json" ] && [ "$n" -lt 150 ]; do
    n=$((n + 1))
    sleep 0.2
  done
  if [ -e "$work/etd/status.json" ]; then
    kill -KILL "$daemon" 2>/dev/null || true
    code=still-running
  fi
  wait "$daemon" 2>/dev/null && ended=0 || ended=$?
  [ "$code" != 0 ] || code=$ended
  daemon=
}
# shellcheck disable=SC2329 # run by the trap
clean() {
  stop_daemon
  if [ "${SMOKE_KEEP:-}" = 1 ]; then
    echo "kept: $work" >&2
  else
    rm -rf "$work"
  fi
}
trap clean EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

ok() { echo "ok $*"; }

# until_ <what> <command>…: the command succeeds within 30 s.
until_() {
  what=$1
  shift
  n=0
  until "$@"; do
    n=$((n + 1))
    [ "$n" -lt 150 ] || fail "$what"
    sleep 0.2
  done
}

# The files of one machine: its own home, etd files, socket and tmux server.
mkdir -m 700 "$work/home" "$work/etd" "$work/run" "$work/tmux"
mkdir "$work/bin" "$work/www" "$work/pkg"
SMOKE_WWW=$work/www
: >"$SMOKE_WWW/published"
in_box() {
  env -i PATH=/usr/bin:/bin:/usr/sbin:/sbin HOME="$work/home" ETD_HOME="$work/etd" \
    ETD_SOCKET="$work/run/etd.sock" TMUX_TMPDIR="$work/tmux" "$@"
}
# run_etd <etd> <log>: the daemon, in the background; its pid in $daemon. Not
# `in_box … &`: that pid would be a subshell's, and TERM would not reach etd.
run_etd() {
  env -i PATH=/usr/bin:/bin:/usr/sbin:/sbin HOME="$work/home" ETD_HOME="$work/etd" \
    ETD_SOCKET="$work/run/etd.sock" TMUX_TMPDIR="$work/tmux" ETD_LOG_FILE="$2" "$1" run >/dev/null 2>&1 &
  daemon=$!
}

# checksum: the .sha256 names this file, and its sum.
[ "$(basename "$package")" = "$name" ] || fail "checksum: the package is $(basename "$package"), expected $name"
[ -f "$package.sha256" ] || fail "checksum: no $name.sha256"
want='' file=''
read -r want file <"$package.sha256" || [ -n "$want" ] || fail "checksum: $name.sha256 is empty"
[ "${file#\*}" = "$name" ] || fail "checksum: $name.sha256 is for $file"
[ "$(sha256 "$package")" = "$want" ] || fail "checksum: $name does not have the sum in $name.sha256"
ok checksum

# package: etd and etd-ssh, programs for this target.
files=$(tar -tzf "$package" | sort | tr '\n' ' ')
[ "$files" = "etd etd-ssh " ] || fail "package: has $files; expected etd etd-ssh"
tar -xzf "$package" --no-same-owner -C "$work/pkg"
case $target in
  x86_64-unknown-linux-gnu) kind='ELF 64-bit.*x86-64' ;;
  aarch64-unknown-linux-gnu) kind='ELF 64-bit.*(aarch64|ARM)' ;;
  x86_64-apple-darwin) kind='Mach-O 64-bit.*x86_64' ;;
  aarch64-apple-darwin) kind='Mach-O 64-bit.*arm64' ;;
  *) fail "package: no such target: $target" ;;
esac
for f in etd etd-ssh; do
  if [ ! -f "$work/pkg/$f" ] || [ -L "$work/pkg/$f" ] || [ ! -x "$work/pkg/$f" ]; then fail "package: $f is not a program"; fi
  file -b "$work/pkg/$f" | grep -Eq "$kind" || fail "package: $f is $(file -b "$work/pkg/$f"); expected $kind"
done
ok package

# version: the tag's, in both forms, and the commit it was built from
# (crates/etd/src/revision.rs).
got=$("$work/pkg/etd" --version 2>&1) || fail "version: etd --version fails: $got"
[ "$got" = "etd $version" ] || fail "version: etd --version prints \"$got\"; expected \"etd $version\""
got=$("$work/pkg/etd" version --json 2>&1) || fail "version: etd version --json fails: $got"
echo "$got" | grep -q "\"version\": \"$version\"" || fail "version: etd version --json says $got"
echo "$got" | grep -q "\"revision\": \"$revision\"" || fail "version: etd version --json says $got; expected the revision $revision"
# Without arguments etd-ssh prints its usage and fails.
got=$("$work/pkg/etd-ssh" 2>&1 || true)
case $got in *"usage: etd-ssh"*) ;; *) fail "version: etd-ssh prints \"$got\"; expected its usage" ;; esac
ok version

# The machine before: the older release, running, or only an older file.
if [ -n "$older" ]; then
  tar -xzf "$older" --no-same-owner -C "$work/bin" etd etd-ssh || fail "install: cannot unpack $older"
  was=$("$work/bin/etd" --version)
  run_etd "$work/bin/etd" "$work/old.log"
else
  printf '#!/bin/sh\necho old\n' >"$work/bin/etd"
  chmod +x "$work/bin/etd"
fi
# shellcheck disable=SC2012 # a number from ls -i
inode() { ls -i "$1" | awk '{print $1}'; }
old_inode=$(inode "$work/bin/etd")

# install: install.sh takes this package by its name and this machine's,
# checks it, and puts it over the old files, while the old etd runs.
publish "$tag" "$target" "$package"
list "$tag"
out=$(install_sh "$work/bin" 2>&1) || fail "install: install.sh fails: $out"
case $out in *"installed $tag to $work/bin"*) ;; *) fail "install: install.sh says: $out" ;; esac
[ "$(inode "$work/bin/etd")" != "$old_inode" ] || fail "install: etd was written in place, not renamed over the old one"
[ "$("$work/bin/etd" --version)" = "etd $version" ] || fail "install: the installed etd is $("$work/bin/etd" --version)"
cmp -s "$work/bin/etd-ssh" "$work/pkg/etd-ssh" || fail "install: etd-ssh is not the package's"
for f in "$work/bin"/.etd-new* "$work/www"/tmp.*; do
  [ ! -e "$f" ] || fail "install: install.sh left $f"
done
ok "install${older:+ over $was}"

running() { in_box "$work/bin/etd" status --json 2>/dev/null | grep -q '"running": true'; }
# etd-probe --local needs etd's LAN address, for its port.
has_lan() { grep -Eq '"Ip": *"(10|127|192\.168|172\.(1[6-9]|2[0-9]|3[01]))\.' "$work/etd/status.json" 2>/dev/null; }
probe() { in_box "$probe" --local "$@" 2>>"$work/probe.log"; }
# etd takes TERM only once it is online (a relay, or 15 s without one).
online() { grep -q 'etd::server: online' "$1" 2>/dev/null; }

if [ -n "$older" ]; then
  until_ "start: the older $was does not start" running
  until_ "start: the older $was has no LAN address" has_lan
  id=$(in_box "$work/bin/etd" id)
  # The new etd-probe pairs with the old etd: a new app, a machine not yet updated.
  probe pair "$(in_box "$work/bin/etd" invite --url 2>>"$work/probe.log")" smoke | grep -q '^Paired' || fail "protocol: no pairing with $was: $(cat "$work/probe.log")"
  probe hello "$id" | grep -q "etd_version: \"${was#etd }\"" || fail "protocol: $was does not say hello: $(cat "$work/probe.log")"
  until_ "stop: the older $was is not online" online "$work/old.log"
  stop_daemon
  [ "$code" = 0 ] || fail "stop: the older $was ended with $code: $(tail -5 "$work/old.log")"
fi

# start: the installed etd, in its own files, as a service starts it.
run_etd "$work/bin/etd" "$work/etd.log"
until_ "start: etd does not start: $(tail -5 "$work/etd.log" 2>/dev/null)" running
in_box "$work/bin/etd" status --json | grep -q "\"version\": \"$version\"" || fail "start: etd status --json says $(in_box "$work/bin/etd" status --json)"
until_ "start: etd has no LAN address: $(cat "$work/etd/status.json")" has_lan
if [ -n "$older" ]; then
  [ "$(in_box "$work/bin/etd" id)" = "$id" ] || fail "start: etd has another key than $was had"
  ok "start, with the key of $was"
else
  id=$(in_box "$work/bin/etd" id)
  ok start
fi

# protocol: an et/1 client of this commit pairs (or stays paired) and says hello.
if [ -z "$older" ]; then
  probe pair "$(in_box "$work/bin/etd" invite --url 2>>"$work/probe.log")" smoke | grep -q '^Paired' || fail "protocol: no pairing: $(cat "$work/probe.log")"
fi
hello=$(probe hello "$id") || fail "protocol: no hello${older:+ after the update from $was}: $(cat "$work/probe.log")"
echo "$hello" | grep -q "etd_version: \"$version\"" || fail "protocol: hello says $hello"
ok "protocol${older:+, paired before the update}"

# session: a request round trip, and a command run for the device.
probe ping "$id" | grep -q '^Pong' || fail "session: no pong: $(cat "$work/probe.log")"
got=$(probe exec "$id" "echo smoke $tag")
[ "$got" = "smoke $tag" ] || fail "session: exec printed \"$got\": $(cat "$work/probe.log")"
grep -q 'exit code Some(0)' "$work/probe.log" || fail "session: exec did not end with 0: $(cat "$work/probe.log")"
ok session

# stop: on TERM etd takes its status and socket away and ends with 0.
until_ "stop: etd is not online: $(tail -5 "$work/etd.log")" online "$work/etd.log"
stop_daemon
[ "$code" = 0 ] || fail "stop: etd ended with $code: $(tail -5 "$work/etd.log")"
[ ! -e "$work/run/etd.sock" ] || fail "stop: etd left its socket"
ok stop

echo "$name: the smoke test passed"
