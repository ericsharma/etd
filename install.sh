#!/bin/sh
# Installs the newest etd release and runs `etd install`.
#   curl -fsSL https://raw.githubusercontent.com/ericsharma/etd/main/install.sh | sh
# ETD_VERSION=v0.0.6  pins a release (default: the newest, prereleases too).
# ETD_BIN=~/bin       installs to another directory (default: ~/.local/bin).
# ETD_FILES_ONLY=1    only puts etd and etd-ssh there, without `etd install`
#                     (the release smoke test, scripts/release-smoke; etd update).
# ETD_NEWEST=1        only prints the newest release for this machine (etd update).
set -eu

repo=ericsharma/etd
bin=${ETD_BIN:-$HOME/.local/bin}
tmp=
new=

fail() { echo "etd: $*" >&2; exit 1; }

# Only HTTPS, also after a redirect.
get() { curl --proto '=https' --tlsv1.2 --connect-timeout 15 -fsSL "$@"; }

clean() {
  [ -z "$tmp" ] || rm -rf "$tmp"
  [ -z "$new" ] || rm -rf "$new"
}

sha256() {
  if command -v sha256sum >/dev/null; then
    sha256sum "$1"
  elif command -v shasum >/dev/null; then
    shasum -a 256 "$1"
  else
    fail "neither sha256sum nor shasum is here, so the download cannot be checked. Install one of them."
  fi | cut -d ' ' -f 1
}

# In a function, so that a download of this script that stops halfway runs nothing.
main() {
  source="Build from source: https://github.com/$repo#other-installs"
  case $(uname -s) in
    Linux) os=unknown-linux-gnu ;;
    Darwin) os=apple-darwin ;;
    *) fail "no prebuilt etd for $(uname -s). $source" ;;
  esac
  case $(uname -m) in
    x86_64 | amd64) arch=x86_64 ;;
    aarch64 | arm64) arch=aarch64 ;;
    *) fail "no prebuilt etd for $(uname -m). $source" ;;
  esac
  # musl's ldd says so on stderr, and fails.
  if [ "$os" = unknown-linux-gnu ] && ldd --version 2>&1 | grep -qi musl; then
    fail "no prebuilt etd for a Linux with musl (Alpine). $source"
  fi

  # /releases/latest skips prereleases, so ask for the newest ones of any kind. A
  # release's files come one by one: take the newest that has this machine's.
  version=${ETD_VERSION:-$(get "https://api.github.com/repos/$repo/releases?per_page=10" |
    sed -n "s|.*\"browser_download_url\": *\"[^\"]*/download/\([^/\"]*\)/etd-[^/\"]*-$arch-$os\.tar\.gz\.sha256\".*|\1|p" |
    head -n 1)}
  [ -n "$version" ] || fail "cannot find the newest release (GitHub API rate limit?). Try again later, or run install.sh with ETD_VERSION."
  # It becomes a part of a URL and of a path.
  case $version in
    *[!0-9A-Za-z.+-]*) fail "not a version: $version (expected for example v0.0.6)" ;;
    v[0-9]*) ;;
    *) fail "not a version: $version (expected for example v0.0.6)" ;;
  esac

  if [ "${ETD_NEWEST:-}" = 1 ]; then
    echo "$version"
    return 0
  fi

  trap clean EXIT
  trap 'exit 129' HUP
  trap 'exit 130' INT
  trap 'exit 143' TERM
  name=etd-$version-$arch-$os.tar.gz
  tmp=$(mktemp -d)

  echo "etd: downloading $name"
  url=https://github.com/$repo/releases/download/$version/$name
  { get -o "$tmp/$name" "$url" && get -o "$tmp/$name.sha256" "$url.sha256"; } || fail "cannot download $url"
  read -r want file <"$tmp/$name.sha256" || [ -n "$want" ] || fail "$name.sha256 is empty"
  [ "${file#\*}" = "$name" ] || fail "$name.sha256 is for another file: $file"
  got=$(sha256 "$tmp/$name")
  [ -n "$got" ] || exit 1
  [ "$got" = "$want" ] || fail "checksum mismatch for $name: $got, expected $want"

  # Beside the old files, then renamed over them: a running etd keeps its own
  # file, and nobody starts half a program.
  mkdir -p "$bin"
  new=$(mktemp -d "$bin/.etd-new.XXXXXX")
  tar -xzf "$tmp/$name" --no-same-owner -C "$new" etd etd-ssh
  "$new/etd" --help >/dev/null || fail "etd $version does not run on this machine; nothing is changed. $source"
  mv -f "$new/etd-ssh" "$bin/etd-ssh"
  mv -f "$new/etd" "$bin/etd"
  echo "etd: installed $version to $bin"
  [ "${ETD_FILES_ONLY:-}" != 1 ] || return 0

  "$bin/etd" install

  case ":$PATH:" in
    *":$bin:"*) etd=etd ;;
    *) etd=$bin/etd ;;
  esac
  echo
  echo "Next: run \`$etd invite\` and scan the QR code with E.T. on your iPhone."
  echo "Or join a machine that is already in a network: \`$etd join <link>\`."
}

main
