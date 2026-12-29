#!/bin/sh
# build.yml, on each platform's runner, before its package joins the release:
# smoke.sh, with the last release that has a file for this target as the
# older package (as install.sh takes it now). Red: the package is not
# uploaded, so install.sh keeps this platform at the older release, and the
# other platforms go on. The result goes into the job's summary.
#
#   gate.sh <tag> <target> <etd-probe>
#
# Run in the folder of etd-<tag>-<target>.tar.gz and its .sha256. Needs gh,
# GH_TOKEN and GITHUB_REPOSITORY. Without an older release (a new target, or
# GitHub does not answer) the upgrade is left out, with a warning.
set -eu

SMOKE_HERE=$(cd "$(dirname "$0")" && pwd)
# shellcheck disable=SC1091 # checked by itself
. "$SMOKE_HERE/lib.sh"

[ $# = 3 ] || {
  echo "usage: gate.sh <tag> <target> <etd-probe>" >&2
  exit 2
}
tag=$1 target=$2 probe=$3
summary=${GITHUB_STEP_SUMMARY:-/dev/null}

older=
mkdir -p older
for t in $(gh release list --repo "$GITHUB_REPOSITORY" --limit 10 --json tagName --jq '.[].tagName'); do
  [ "$t" != "$tag" ] || continue
  gh release download "$t" --repo "$GITHUB_REPOSITORY" --dir older --clobber --pattern "etd-$t-$target.tar.gz*" 2>/dev/null || continue
  f=older/etd-$t-$target.tar.gz
  if [ ! -f "$f" ] || [ "$(sha256 "$f")" != "$(cut -d ' ' -f 1 "$f.sha256")" ]; then
    fail "gate: $t's package for $target does not have its sum"
  fi
  older=$f
  break
done
[ -n "$older" ] || echo "::warning::no older release with a package for $target: the smoke test leaves out the upgrade"

if "$SMOKE_HERE/smoke.sh" "etd-$tag-$target.tar.gz" "$tag" "$target" "$probe" ${older:+"$older"}; then
  echo "- \`$target\`: smoke test passed${older:+, upgrade from ${older##*/}}; the package joins $tag" >>"$summary"
else
  echo "::error::$target: the smoke test failed; the package stays out of $tag, and install.sh keeps $target at the older release"
  echo "- \`$target\`: **smoke test failed**; not in $tag, install.sh keeps it at the older release" >>"$summary"
  exit 1
fi
