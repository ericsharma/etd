#!/bin/sh
# Updates etd on a Mac of the network that only etd-ssh reaches (Board #381):
#   sh scripts/update-mac.sh Dad-m6-16gb v0.0.51
# It waits until the Mac is awake (up to 1 h). The Mac then works by itself,
# detached, since the update stops the etd that carries this connection: it
# keeps the old files, runs install.sh, and puts the old files back when this
# machine does not reach it again in 5 min.
# It changes nothing where E.T.'s login item runs etd: `etd install` would
# remove the service that this updates.
set -eu
host=${1:?usage: update-mac.sh <machine> <version>}
version=${2:?usage: update-mac.sh <machine> <version>}
case $version in v[0-9]*) ;; *) echo "not a version: $version" >&2; exit 1 ;; esac
case $version in *[!0-9A-Za-z.+-]*) echo "not a version: $version" >&2; exit 1 ;; esac

job=$(cat <<'JOB'
set -u
version=$1 dir=$2
bin=$HOME/.local/bin
label=xyz.ericsharma.etd
plist=$HOME/Library/LaunchAgents/$label.plist
domain=gui/$(id -u)
back() {
  echo "putting the old etd back: $1"
  for f in etd etd-ssh; do cp -p "$dir/$f" "$bin/.$f.old" && mv -f "$bin/.$f.old" "$bin/$f"; done
  cp -p "$dir/$label.plist" "$plist"
  launchctl bootout "$domain/$label" 2>/dev/null
  n=0
  until launchctl bootstrap "$domain" "$plist" || [ $n -ge 20 ]; do n=$((n + 1)); sleep 1; done
  echo "result: old etd is back"
  exit 1
}
if curl --proto '=https' --tlsv1.2 --connect-timeout 15 -fsSL -o "$dir/install.sh" \
  "https://raw.githubusercontent.com/ericsharma/etd/$version/install.sh"; then
  ETD_VERSION=$version sh "$dir/install.sh" || back "install.sh failed"
else
  echo "result: cannot download install.sh; nothing is changed"
  exit 1
fi
n=0
until [ -e "$dir/reached" ]; do
  n=$((n + 1))
  [ $n -le 60 ] || back "no machine reached this one in 5 min"
  sleep 5
done
echo "result: updated"
JOB
)

# In the connection: checks and copies only, then starts the job.
start=$(cat <<'START'
set -eu
bin=$HOME/.local/bin
label=xyz.ericsharma.etd
[ "$("$bin/etd" --version)" != "etd ${version#v}" ] || { echo "already $version"; exit 3; }
for app in xyz.ericsharma.et.etd xyz.ericsharma.et.etd.path; do
  if out=$(launchctl print "gui/$(id -u)/$app" 2>/dev/null); then
    printf '%s\n' "$out" | grep -q '^[[:space:]]*job state = spawn failed$' ||
      { echo "E.T. runs etd here ($app); nothing is changed"; exit 4; }
  fi
done
launchctl print "gui/$(id -u)/$label" >/dev/null || { echo "$label is not loaded; nothing is changed"; exit 4; }
dir=$HOME/.etd-update-$version-$(date +%Y%m%d-%H%M%S)
mkdir -m 700 "$dir"
cp -p "$bin/etd" "$bin/etd-ssh" "$HOME/Library/LaunchAgents/$label.plist" "$dir/"
printf '%s\n' "$job" >"$dir/job.sh"
/usr/bin/perl -MPOSIX -e 'fork and exit; setsid; exec @ARGV' /usr/bin/caffeinate -i /bin/sh "$dir/job.sh" "$version" "$dir" >"$dir/log" 2>&1 </dev/null
echo "dir=$dir"
START
)

quote() { printf "'%s'" "$(printf '%s' "$1" | sed "s/'/'\\\\''/g")"; }
script="version=$(quote "$version"); job=$(quote "$job")
$start"

try() { timeout 60 etd-ssh "$host" -- "$1" </dev/null; }

echo "waiting for $host (up to 1 h)"
end=$(($(date +%s) + 3600))
until try true 2>/dev/null; do
  [ "$(date +%s)" -lt $end ] || { echo "$host did not wake up; nothing is changed" >&2; exit 1; }
  sleep 4
done
code=0
out=$(try "/bin/sh -c $(quote "$script")") || code=$?
printf '%s\n' "$out"
[ $code -ne 3 ] || exit 0
[ $code -eq 0 ] || { echo "not started (exit $code)" >&2; exit 1; }
dir=${out##*dir=}

echo "started; waiting for the new etd"
end=$(($(date +%s) + 420))
while [ "$(date +%s)" -lt $end ]; do
  sleep 5
  # The new etd must be the one that carries this connection.
  if try "[ \"\$(\"\$HOME/.local/bin/etd\" --version)\" = 'etd ${version#v}' ] && grep -q '^etd is running' $(quote "$dir/log") && touch $(quote "$dir/reached")" 2>/dev/null; then
    echo "$host runs $version. The old files are in $dir there."
    exit 0
  fi
done
echo "$host did not answer with $version; it puts the old etd back by itself. Its log: $dir/log" >&2
exit 1
