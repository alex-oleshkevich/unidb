#!/usr/bin/env bash
set -euo pipefail

cleanup() { docker rm -f unidb-test-postgres unidb-test-mysql >/dev/null 2>&1 || true; }
trap cleanup EXIT
cleanup

docker run -d --name unidb-test-postgres --memory 512m -e POSTGRES_PASSWORD=test \
    -p 127.0.0.1::5432 postgres:18 >/dev/null
docker run -d --name unidb-test-mysql --memory 1g -e MYSQL_ROOT_PASSWORD=test -e MYSQL_DATABASE=shop \
    -p 127.0.0.1::3306 mysql:8.4 >/dev/null

# Both images start a private server first, and it does not listen on TCP
timeout 180 bash -c 'until docker exec unidb-test-postgres pg_isready -h 127.0.0.1 >/dev/null 2>&1; do sleep 1; done'
timeout 180 bash -c 'until docker exec unidb-test-mysql mysqladmin ping -h 127.0.0.1 -ptest --silent >/dev/null 2>&1; do sleep 1; done'

UNIDB_TEST_POSTGRES="postgres://postgres:test@$(docker port unidb-test-postgres 5432)/postgres"
UNIDB_TEST_MYSQL="mysql://root:test@$(docker port unidb-test-mysql 3306)/shop"
export UNIDB_TEST_POSTGRES UNIDB_TEST_MYSQL

scripts/cargo.sh test --no-fail-fast "$@" -- --include-ignored
