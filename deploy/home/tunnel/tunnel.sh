#!/bin/sh
# Opens each port of TUNNELS on the VPS and leads it to a service here.
set -eu
[ -f /key/id ] || ssh-keygen -q -t ed25519 -N '' -C spender-bender-tunnel -f /key/id
echo "Key for /etc/ssh/tunnel_keys on the VPS:"
cat /key/id.pub

set --
for tunnel in $TUNNELS; do
    set -- "$@" -R "127.0.0.1:$tunnel"
done
while true; do
    # Exits if a port can't be opened, e.g. while the VPS still holds a dead connection.
    ssh -NT -i /key/id -p "$VPS_PORT" \
        -o BatchMode=yes -o ExitOnForwardFailure=yes -o ConnectTimeout=10 \
        -o ServerAliveInterval=15 -o ServerAliveCountMax=3 \
        -o StrictHostKeyChecking=accept-new -o UserKnownHostsFile=/key/known_hosts \
        "$@" "tunnel@$VPS_ADDRESS" || true
    echo "Not connected, trying again in 5 seconds"
    sleep 5
done
