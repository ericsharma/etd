#!/usr/bin/env bash
# Runs the trial of a Pi worker (docs/PI-WORKER.md) where it can reach nothing
# real: no network but its own loopback, an empty home folder, no sockets of
# the machine, and a disk that is read-only outside a new /tmp. In `nix develop`:
#
#   scripts/pi-worker-offline.sh                              the stand-in worker
#   PI_PACKAGES=<node_modules> scripts/pi-worker-offline.sh   the real Pi and Pi Durable too
#
# Linux, with bubblewrap: BWRAP names it, else `bwrap` on PATH.
set -euo pipefail
cd "$(dirname "$0")/.."
bwrap=${BWRAP:-$(command -v bwrap)} || {
  echo "no bubblewrap: BWRAP=\$(nix build --no-link --print-out-paths nixpkgs#bubblewrap)/bin/bwrap" >&2
  exit 1
}
repo=$PWD
state() { git rev-parse HEAD && git status --porcelain; }
before=$(state)
binary=$(cargo test -p et-proto --test pi_worker --no-run --message-format=json 2>/dev/null |
  sed -n 's/.*"executable":"\([^"]*pi_worker-[^"]*\)".*/\1/p')

box=("$bwrap" --ro-bind / / --dev /dev --proc /proc --tmpfs /tmp --tmpfs "$HOME" --tmpfs /run
  --ro-bind "$repo" "$repo" --unshare-all --die-with-parent
  --setenv TMPDIR /tmp --unsetenv TMUX --unsetenv XDG_RUNTIME_DIR --unsetenv SSH_AUTH_SOCK --chdir "$repo")
# NixOS has its programs there.
[ ! -L /run/current-system ] || box+=(--symlink "$(readlink /run/current-system)" /run/current-system)
[ -z "${PI_PACKAGES:-}" ] || box+=(--ro-bind "$PI_PACKAGES" "$PI_PACKAGES" --setenv PI_PACKAGES "$PI_PACKAGES")

# The box holds: it has no Board to ask, no address outside and no disk.
# shellcheck disable=SC2016 # it is for the bash in the box
"${box[@]}" bash -c '
  [ ! -e "$HOME/.local/state/etd" ] && [ ! -e "$HOME/.pi" ] && [ ! -e "$HOME/.claude" ] || exit 1
  (exec 3<>/dev/tcp/1.1.1.1/443) 2>/dev/null && exit 1
  touch "$PWD/written" 2>/dev/null && exit 1
  exit 0' || {
  echo "the box does not hold: nothing was run" >&2
  exit 1
}
"${box[@]}" "$binary"
if [ -n "${PI_PACKAGES:-}" ]; then
  # Not the box in a box: that one runs by itself.
  "${box[@]}" "$binary" --ignored --nocapture --test-threads 1 --skip real_box
fi
[ "$before" = "$(state)" ] || {
  echo "the checkout changed meanwhile" >&2
  exit 1
}
echo "nothing outside the box changed: it could not"
