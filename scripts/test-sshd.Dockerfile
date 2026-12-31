FROM alpine:3.22
RUN apk add --no-cache openssh-server py3-asyncssh \
    && adduser -D deploy && echo deploy:test | chpasswd \
    && mkdir -m 700 /home/deploy/.ssh && chown deploy /home/deploy/.ssh
COPY test-prompt.py /
CMD ["sh", "-c", "(python3 /test-prompt.py &) && install -m 600 /keys/host /etc/ssh/ssh_host_ed25519_key && install -o deploy -m 600 /keys/authorized_keys /home/deploy/.ssh/ && exec /usr/sbin/sshd -D -e -h /etc/ssh/ssh_host_ed25519_key -o AllowTcpForwarding=yes -o KbdInteractiveAuthentication=no -o PerSourcePenalties=no -o MaxStartups=100"]
