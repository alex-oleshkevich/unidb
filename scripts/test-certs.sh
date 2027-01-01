#!/usr/bin/env bash
# Makes throwaway certificates in the folder $1; what the servers need goes to $1/server
set -euo pipefail
cd "$1"
mkdir server

authority() {
    openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 2 \
        -subj "/CN=unidb test $1" -keyout "$1.key" -out "$1.pem" 2>/dev/null
}
issue() { # NAME AUTHORITY COMMON_NAME EXTENSIONS
    openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes \
        -subj "/CN=$3" -keyout "$1.key" -out "$1.csr" 2>/dev/null
    openssl x509 -req -in "$1.csr" -CA "$2.pem" -CAkey "$2.key" -CAcreateserial -days 2 \
        -extfile <(printf '%s\n' "basicConstraints=CA:FALSE" "$4") -out "$1.pem" 2>/dev/null
}

authority ca
authority other
issue server ca localhost "subjectAltName=DNS:localhost,DNS:postgres,DNS:mysql,DNS:mariadb,IP:127.0.0.1"
issue signed ca signed "extendedKeyUsage=clientAuth"
issue stranger other signed "extendedKeyUsage=clientAuth"

{
    printf '%s\n' "-----BEGIN CERTIFICATE-----" "AAAA" "-----END CERTIFICATE-----"
    cat ca.pem
} >store.pem
printf '%s\n' "local all all trust" "hostssl all signed all cert" "host all all all scram-sha-256" >pg_hba.conf
cp ca.pem pg_hba.conf server.pem server.key server/
chmod 755 . server
chmod 644 server/*

# "locked" has the passphrase "locked", and "other" is a host key the servers do not have
mkdir ssh sshd
for name in open host other; do
    ssh-keygen -q -t ed25519 -N '' -C "$name" -f "ssh/$name"
done
ssh-keygen -q -t ed25519 -N locked -C locked -f ssh/locked
cat ssh/open.pub ssh/locked.pub >sshd/authorized_keys
mv ssh/host sshd/host
chmod 644 sshd/host
chmod 755 sshd
