#!/usr/bin/env bash
set -euo pipefail

certs=$(mktemp -d)
cleanup() { docker rm -f unidb-test-postgres unidb-test-mysql >/dev/null 2>&1 || true; }
trap 'cleanup; rm -rf "$certs"' EXIT
cleanup
scripts/test-certs.sh "$certs"

docker create --name unidb-test-postgres --memory 512m -e POSTGRES_PASSWORD=test \
    -p 127.0.0.1::5432 --entrypoint bash postgres:18 -c '
        install -o postgres -g postgres -m 600 /certs/* /tmp
        exec docker-entrypoint.sh postgres -c ssl=on -c ssl_ca_file=/tmp/ca.pem \
            -c ssl_cert_file=/tmp/server.pem -c ssl_key_file=/tmp/server.key -c hba_file=/tmp/pg_hba.conf' >/dev/null
docker create --name unidb-test-mysql --memory 1g -e MYSQL_ROOT_PASSWORD=test -e MYSQL_DATABASE=shop \
    -p 127.0.0.1::3306 --entrypoint bash mysql:8.4 -c '
        install -o mysql -g mysql -m 600 /certs/* /tmp
        exec docker-entrypoint.sh mysqld --ssl-ca=/tmp/ca.pem \
            --ssl-cert=/tmp/server.pem --ssl-key=/tmp/server.key' >/dev/null
# Copied and not mounted: Docker may run where this folder does not exist
for name in unidb-test-postgres unidb-test-mysql; do
    docker cp -q "$certs/server" "$name:/certs"
    docker start "$name" >/dev/null
done

# Both images start a private server first, and it does not listen on TCP
timeout 180 bash -c 'until docker exec unidb-test-postgres pg_isready -h 127.0.0.1 >/dev/null 2>&1; do sleep 1; done'
timeout 180 bash -c 'until docker exec unidb-test-mysql mysqladmin ping -h 127.0.0.1 -ptest --silent >/dev/null 2>&1; do sleep 1; done'

UNIDB_TEST_POSTGRES="postgres://postgres:test@$(docker port unidb-test-postgres 5432)/postgres"
UNIDB_TEST_MYSQL="mysql://root:test@$(docker port unidb-test-mysql 3306)/shop"
UNIDB_TEST_CERTS=$certs
store=$certs/store.pem
export UNIDB_TEST_POSTGRES UNIDB_TEST_MYSQL UNIDB_TEST_CERTS

scripts/cargo.sh test --no-run "$@"
# Stands in for the system store, and only once nothing is downloaded any more
SSL_CERT_FILE=$store scripts/cargo.sh test --no-fail-fast "$@" -- --include-ignored
