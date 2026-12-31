#!/bin/sh
set -e
if [ -n "$WITHOUT_PYTHON" ]; then
    rm /usr/bin/python3*
else
    python3 /test-prompt.py &
fi
install -m 600 /keys/host /etc/ssh/ssh_host_ed25519_key
for home in /home/*; do
    install -o "$(basename "$home")" -m 600 /keys/authorized_keys "$home/.ssh/"
done
exec /usr/sbin/sshd -D -e -h /etc/ssh/ssh_host_ed25519_key
