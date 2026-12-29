#!/usr/bin/env bash
# ci.yml still calls this name: it is scripts/check-apple.sh now, which checks
# macOS too. scripts/workflows-399.patch calls that and removes this file.
exec "$(dirname "$0")/check-apple.sh" "$@"
