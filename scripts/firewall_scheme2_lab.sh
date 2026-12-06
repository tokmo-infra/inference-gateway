#!/usr/bin/env bash
# Default: local Linux. Optional SSH transport to an authorized lab executor.
set -euo pipefail
if [[ $# != 1 && $# != 2 ]]; then echo 'usage: firewall_scheme2_lab.sh alpha|beta [ssh-lab-alias]' >&2; exit 2; fi
case "$1" in alpha|beta) ;; *) echo 'unknown synthetic example' >&2; exit 2;; esac
example=$1
if [[ $# == 2 && ! $2 =~ ^[a-zA-Z0-9][a-zA-Z0-9._@-]*$ ]]; then echo 'invalid SSH destination' >&2; exit 2; fi
cd "$(dirname "$0")/.."
# Leave the caller's namespaces before any nft/ip operation. The runner reads
# no host rules, routes or unit state. Network access by the test is veth-only.
read -r -d '' runner <<'LAB' || :
set -eu
outer=$(readlink /proc/self/ns/net)
if [ "$(id -u)" = 0 ]; then set -- env; else set -- sudo -n env; fi
exec "$@" FW_OUTER="$outer" timeout -k 3 160 unshare --net --mount --propagation private --pid --fork --kill-child --mount-proc sh -ceu '
  test "$$" -eq 1
  test "$(readlink /proc/self/ns/net)" != "$FW_OUTER"
  test "$(ip -o link show | cut -d: -f2 | tr -d " ")" = lo
  test -z "$(nft list tables)"
  mount -t tmpfs -o size=8M,nosuid,nodev,noexec tmpfs /tmp
  cd /tmp
  tar -xf -
  exec nice -n 15 python3 -BI tests/firewall_scheme2_netns.py "$1"
' example
LAB
payload() {
  COPYFILE_DISABLE=1 tar --format=ustar -cf - scripts/firewall_scheme2_candidate.py \
    tests/firewall_scheme2_netns.py "tests/fixtures/firewall_scheme2_$example.nft"
}
if [[ $# == 2 ]]; then
  payload | ssh -o BatchMode=yes "$2" "$runner $example"
else
  payload | sh -c "$runner $example"
fi
