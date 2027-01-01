FROM alpine:3.22
RUN apk add --no-cache openssh-server py3-asyncssh fish tcsh sqlite
# "liar" runs the python3 of its own folder, and "few" may have one session
RUN set -e; for user in deploy:/bin/sh fish:/usr/bin/fish tcsh:/bin/tcsh liar:/usr/bin/fish few:/bin/sh; do \
        name=${user%%:*}; adduser -D -s "${user#*:}" "$name"; echo "$name:test" | chpasswd; \
        install -d -o "$name" "/home/$name/.config" "/home/$name/.config/fish" "/home/$name/bin"; \
        install -d -m 700 -o "$name" "/home/$name/.ssh"; \
    done; \
    addgroup shop; addgroup deploy shop; addgroup fish shop; \
    echo 'echo "Welcome to fish"' >/home/fish/.config/fish/config.fish; \
    echo 'set -x PATH ~/bin $PATH' >/home/liar/.config/fish/config.fish; \
    echo 'echo "Welcome to tcsh"' >/home/tcsh/.tcshrc; \
    printf '%s\n' "AllowTcpForwarding yes" "KbdInteractiveAuthentication no" "PerSourcePenalties no" \
        "MaxStartups 100" "MaxSessions 100" "Match User few" "MaxSessions 1" >/etc/ssh/sshd_config
COPY test-prompt.py test-sshd.sh /
CMD ["/test-sshd.sh"]
