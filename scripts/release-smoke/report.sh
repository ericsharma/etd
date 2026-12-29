#!/bin/sh
# release.yml, after the packages and the long tests: which platforms the
# release is installable for, and the result of the tests that ran beside
# it. The release stays either way; red tests make this job red, apart from
# the packages, for a fix in the next version (`etd task add`).
#
#   TAG=v0.0.52 LINUX=success MACOS=failure report.sh <target>…
#
# Needs gh, GH_TOKEN and GITHUB_REPOSITORY. LINUX and MACOS are the results
# of release.yml's jobs linux and macos.
set -eu

summary=${GITHUB_STEP_SUMMARY:-/dev/stdout}
files=$(gh release view "$TAG" --repo "$GITHUB_REPOSITORY" --json assets --jq '.assets[].name')
{
  echo "### $TAG"
  echo
  echo "| Platform | install.sh |"
  echo "| --- | --- |"
  for target in "$@"; do
    if echo "$files" | grep -qx "etd-$TAG-$target.tar.gz.sha256"; then
      echo "| \`$target\` | takes $TAG |"
    else
      echo "| \`$target\` | keeps the older release (no package passed) |"
    fi
  done
  echo
  echo "Tests of the tag, after the packages: Linux $LINUX, macOS $MACOS."
} >>"$summary"
for result in "$LINUX" "$MACOS"; do
  case $result in
    success | skipped) ;;
    *)
      echo "::error::the tests of $TAG: Linux $LINUX, macOS $MACOS. The release stays; put the fix on the Board for the next version."
      exit 1
      ;;
  esac
done
