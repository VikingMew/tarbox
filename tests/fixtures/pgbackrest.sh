#!/usr/bin/env bash
# Only run from the Rust fixture's private temporary directory.
set -euo pipefail
umask 077
base=$(cd "$(dirname "$0")/../../deploy/postgres" && pwd)
export PGHOST=$PWD PGPORT=5432 PGUSER=postgres PGDATABASE=postgres
export PGBACKREST_CONFIG="$PWD/pgbackrest.conf"
unset PGBACKREST_REPO1_CIPHER_PASS
backup() { pgbackrest --stanza=tarbox "$@"; }
case "$1" in
start)
    initdb -D primary --username=postgres --auth-local=trust --auth-host=reject --no-locale -E UTF8 >/dev/null
    mkdir repo lock spool
    sed -e "s|/var/lib/pgbackrest|$PWD/repo|" -e "s|/var/lib/postgresql/data|$PWD/primary|" \
        -e "s|/var/run/postgresql|$PWD|" "$base/pgbackrest.conf" >pgbackrest.conf
    printf '\n[global]\nlock-path=%s/lock\nspool-path=%s/spool\nrepo1-cipher-pass=%s\n' "$PWD" "$PWD" "$(openssl rand -hex 32)" >>pgbackrest.conf
    cat >>primary/postgresql.conf <<CONFIG
listen_addresses=''
unix_socket_directories='$PWD'
shared_preload_libraries='pgaudit'
archive_mode=on
archive_command='pgbackrest --stanza=tarbox archive-push %p'
CONFIG
    pg_ctl -w -D primary -l primary.log start
    backup stanza-create
    backup check
    ;;
configure)
    psql -X -f "$base/audit.sql" >/dev/null
    cp "$base/audit.conf" primary/
    echo "include = 'audit.conf'" >>primary/postgresql.conf
    pg_ctl -w -D primary -l primary.log restart
    psql -X -v ON_ERROR_STOP=1 -c "BEGIN; CREATE ROLE audit_probe_role NOLOGIN; UPDATE record_policy SET enabled=false WHERE false; CREATE TABLE audit_probe(x text DEFAULT 'redaction_test_payload'); ROLLBACK;"
    grep -q 'AUDIT: OBJECT,.*UPDATE,TABLE,public.record_policy' primary.log
    grep -q 'AUDIT: SESSION,.*DDL,CREATE TABLE' primary.log
    grep -q "AUDIT: SESSION,.*ROLE,CREATE ROLE" primary.log
    if grep -q redaction_test_payload primary.log; then exit 1; fi
    backup --type=full backup
    ;;
restore)
    backup --type=incr backup
    backup info --output=json | jq -e '.[0].backup | map(.type)==["full","incr"]'
    psql -X -v ON_ERROR_STOP=1 -c "SELECT pg_create_restore_point('tarbox_verified')"
    psql -X -v ON_ERROR_STOP=1 -c 'CREATE TABLE after_checkpoint(x int)'
    backup check
    if PGBACKREST_REPO1_CIPHER_PASS=wrong backup --pg1-path="$PWD/invalid" restore; then exit 1; fi
    backup --pg1-path="$PWD/restored" --type=name --target=tarbox_verified --target-action=promote restore
    pg_ctl -D restored -w -l restored.log -o "-p 5433 -c archive_mode=off" start
    for i in {1..60}; do
        if [[ $(psql -XAtp 5433 -c "SELECT NOT pg_is_in_recovery() AND to_regclass('after_checkpoint') IS NULL") == t ]]; then exit 0; fi
        sleep 1
    done
    exit 1
    ;;
stop)
    for cluster in restored primary; do
        if [[ -f "$cluster/postmaster.pid" ]]; then pg_ctl -D "$cluster" -m fast -w stop; fi
    done
    ;;
*) exit 2 ;;
esac
