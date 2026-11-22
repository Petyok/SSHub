#!/bin/sh
# Create the SSH host key on first start. It lives on the data volume, so the Hub keeps the same
# identity across container restarts and re-creation. This script NEVER creates an authorized_keys:
# keys come only from the renderer (sshub team-hub init, then every team-serve start).
set -eu

root=/home/hub/.local/share/sshub
keydir="$root/team-hub/ssh-host-keys"
install -d -o hub -g hub -m 0700 "$root/team-hub" "$keydir"
if [ ! -f "$keydir/ssh_host_ed25519_key" ]; then
    ssh-keygen -q -t ed25519 -N '' -f "$keydir/ssh_host_ed25519_key"
    chown hub:hub "$keydir/ssh_host_ed25519_key" "$keydir/ssh_host_ed25519_key.pub"
fi

# -D: stay in the foreground so the container lives as long as sshd does.
exec /usr/sbin/sshd -D -e -f /etc/ssh/sshd_config
