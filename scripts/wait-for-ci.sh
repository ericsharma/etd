#!/usr/bin/env bash
# For release.yml: is ci.yml green for commit $1 on main? Waits while it runs.
# Prints green=true, or green=false when main has no such run or it did not
# pass. Not an error: a push after it stops a run, and one whose macOS runner
# never came counts as failed. release.yml then runs ci.yml itself.
# Needs gh (GH_TOKEN) and GITHUB_REPOSITORY.
set -euo pipefail
runs="repos/$GITHUB_REPOSITORY/actions/workflows/ci.yml/runs?head_sha=$1&event=push&branch=main&per_page=1"

missing=0
last=
while :; do
  # GitHub did not answer: ask again. The job's time limit ends this.
  state=$(gh api "$runs" --jq '.workflow_runs[0] | "\(.status) \(.conclusion) \(.html_url)"') || state="no answer"
  [ "$state" = "$last" ] || echo "ci.yml: $state" >&2
  last=$state
  case $state in
    "completed success "*) echo green=true && exit ;;
    "completed "*) echo green=false && exit ;;
    # The run of a commit pushed together with the tag can start a little later.
    "null null "*)
      missing=$((missing + 1))
      if [ "$missing" -ge "${MISSING_MAX:-8}" ]; then echo green=false && exit; fi
      ;;
  esac
  sleep 15
done
