#!/usr/bin/env bash
set -euo pipefail

# In the repository, where the container of scripts/cargo.sh finds them too
mkdir -p target
certs=$(mktemp -d "$PWD/target/certs-XXXXXX")
sshd=(unidb-test-bastion unidb-test-inner unidb-test-plain)
cleanup() {
    docker rm -f unidb-test-postgres unidb-test-mysql unidb-test-mariadb "${sshd[@]}" >/dev/null 2>&1 || true
    docker network rm unidb-test >/dev/null 2>&1 || true
}
trap 'cleanup; rm -rf "$certs"' EXIT
cleanup
scripts/test-certs.sh "$certs"
docker build -q -t unidb-test-sshd -f scripts/test-sshd.Dockerfile scripts >/dev/null
docker network create unidb-test >/dev/null
# At once: one after another they take most of the start
for image in postgres:18 mysql:8.4 mariadb:11.8; do
    docker pull -q "$image" >/dev/null &
done
wait

docker create --name unidb-test-postgres --memory 512m --cpus 2 --cpu-shares 256 \
    --network unidb-test --network-alias postgres --network-alias database -e POSTGRES_PASSWORD=test \
    -p 127.0.0.1::5432 --entrypoint bash postgres:18 -c '
        install -o postgres -g postgres -m 600 /certs/* /tmp
        exec docker-entrypoint.sh postgres -c ssl=on -c ssl_ca_file=/tmp/ca.pem \
            -c ssl_cert_file=/tmp/server.pem -c ssl_key_file=/tmp/server.key -c hba_file=/tmp/pg_hba.conf' >/dev/null
docker create --name unidb-test-mysql --memory 1g --cpus 2 --cpu-shares 256 \
    --network unidb-test --network-alias mysql --network-alias mysql-database -e MYSQL_ROOT_PASSWORD=test -e MYSQL_DATABASE=shop \
    -p 127.0.0.1::3306 --entrypoint bash mysql:8.4 -c '
        install -o mysql -g mysql -m 600 /certs/* /tmp
        exec docker-entrypoint.sh mysqld --ssl-ca=/tmp/ca.pem \
            --ssl-cert=/tmp/server.pem --ssl-key=/tmp/server.key' >/dev/null
docker create --name unidb-test-mariadb --memory 1g --cpus 2 --cpu-shares 256 \
    --network unidb-test --network-alias mariadb --network-alias mariadb-database -e MARIADB_ROOT_PASSWORD=test \
    -e MARIADB_DATABASE=shop -p 127.0.0.1::3306 --entrypoint bash mariadb:11.8 -c '
        install -o mysql -g mysql -m 600 /certs/* /tmp
        exec docker-entrypoint.sh mariadbd --ssl-ca=/tmp/ca.pem \
            --ssl-cert=/tmp/server.pem --ssl-key=/tmp/server.key' >/dev/null
# Copied and not mounted: Docker may run where this folder does not exist
for name in unidb-test-postgres unidb-test-mysql unidb-test-mariadb; do
    docker cp -q "$certs/server" "$name:/certs"
    docker start "$name" >/dev/null
done

# "inner" and "plain", which has no python3, are reached only through "bastion"
docker create --name unidb-test-bastion --memory 128m --network unidb-test --network-alias bastion \
    -p 127.0.0.1::22 unidb-test-sshd >/dev/null
docker create --name unidb-test-inner --memory 128m --network unidb-test --network-alias inner \
    unidb-test-sshd >/dev/null
docker create --name unidb-test-plain --memory 128m --network unidb-test --network-alias plain \
    -e WITHOUT_PYTHON=1 unidb-test-sshd >/dev/null
for name in "${sshd[@]}"; do
    docker cp -q "$certs/sshd" "$name:/keys"
    docker start "$name" >/dev/null
done

# Each image starts a private server first, and it does not listen on TCP
timeout 180 bash -c 'until docker exec unidb-test-postgres pg_isready -h 127.0.0.1 >/dev/null 2>&1; do sleep 1; done'
timeout 180 bash -c 'until docker exec unidb-test-mysql mysqladmin ping -h 127.0.0.1 -ptest --silent >/dev/null 2>&1; do sleep 1; done'
timeout 180 bash -c 'until docker exec unidb-test-mariadb mariadb-admin ping -h 127.0.0.1 -ptest --silent >/dev/null 2>&1; do sleep 1; done'

UNIDB_TEST_POSTGRES="postgres://postgres:test@$(docker port unidb-test-postgres 5432)/postgres"
UNIDB_TEST_MYSQL="mysql://root:test@$(docker port unidb-test-mysql 3306)/shop"
# The name of that server for the tests that reach it from inside the network
UNIDB_TEST_MYSQL_NAME=mysql
UNIDB_TEST_SSH=$(docker port unidb-test-bastion 22)
UNIDB_TEST_CERTS=$certs
store=$certs/store.pem
export UNIDB_TEST_POSTGRES UNIDB_TEST_MYSQL UNIDB_TEST_MYSQL_NAME UNIDB_TEST_SSH UNIDB_TEST_CERTS

scripts/cargo.sh test --no-run "$@"
# Stands in for the system store, and only once nothing is downloaded any more
status=0
SSL_CERT_FILE=$store scripts/cargo.sh test --no-fail-fast "$@" -- --include-ignored || status=$?

# The tests of MySQL once more, against MariaDB
mariadb=()
for file in $(grep -l UNIDB_TEST_MYSQL tests/*.rs); do
    mariadb+=(--test "$(basename "$file" .rs)")
done
UNIDB_TEST_MYSQL="mysql://root:test@$(docker port unidb-test-mariadb 3306)/shop"
UNIDB_TEST_MYSQL_NAME=mariadb
echo "MariaDB:"
# The silent tunnel waits out a timeout and reaches no MySQL
SSL_CERT_FILE=$store scripts/cargo.sh test --no-fail-fast "${mariadb[@]}" "$@" -- --ignored --skip postgres --skip a_silent_tunnel || status=$?
exit "$status"
