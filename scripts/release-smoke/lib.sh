# Shared by smoke.sh and selftest.sh: a release as install.sh sees it, with
# fixtures/curl serving the files of $SMOKE_WWW.
# shellcheck shell=sh

fail() {
  echo "FAIL $*" >&2
  exit 1
}

sha256() {
  if command -v sha256sum >/dev/null; then
    sha256sum "$1"
  else
    shasum -a 256 "$1"
  fi | cut -d ' ' -f 1
}

# publish <tag> <target> <package>: what build.yml's publish job does. The
# package first, then its .sha256: install.sh selects a release by that file,
# so a release is not installable for a target before both are there.
publish() {
  cp "$3" "$SMOKE_WWW/etd-$1-$2.tar.gz"
  echo "$(sha256 "$3")  etd-$1-$2.tar.gz" >"$SMOKE_WWW/etd-$1-$2.tar.gz.sha256"
  echo "$1 $2" >>"$SMOKE_WWW/published"
}

# list <tag>…: GitHub's list of releases, the newest first, with the files
# that were published for each.
# (Names with _: sh has no local variables, and the callers have a $tag.)
list() {
  for _tag in "$@"; do
    echo "  \"tag_name\": \"$_tag\","
    while read -r _t _target; do
      [ "$_t" = "$_tag" ] || continue
      _url=https://github.com/ericsharma/etd/releases/download/$_tag/etd-$_tag-$_target.tar.gz
      echo "  \"browser_download_url\": \"$_url\""
      echo "  \"browser_download_url\": \"$_url.sha256\""
    done <"$SMOKE_WWW/published"
  done >"$SMOKE_WWW/releases?per_page=10"
}

# install_sh <bin> [VAR=value…]: install.sh in a box: files from $SMOKE_WWW, no
# `etd install`, only the tools of the system.
install_sh() {
  _bin=$1
  shift
  env -i PATH="$SMOKE_HERE/fixtures:/usr/bin:/bin:/usr/sbin:/sbin" HOME="$SMOKE_WWW" TMPDIR="$SMOKE_WWW" \
    SMOKE_WWW="$SMOKE_WWW" ETD_BIN="$_bin" ETD_FILES_ONLY=1 "$@" sh "$SMOKE_HERE/../../install.sh"
}
