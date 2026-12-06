#!/bin/sh
# Install root-owned, run as shim. Keepalived consumes only the exit status.
code=$(/usr/bin/curl -q --noproxy '*' --max-time 1.5 --fail --silent --output /dev/null \
    --write-out '%{http_code}' --unix-socket /run/shim-ps-vrrp/eligible.sock http://localhost/eligible) || exit 1
[ "$code" = 204 ]
