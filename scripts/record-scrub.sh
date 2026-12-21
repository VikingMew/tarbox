#!/usr/bin/env bash
# Run from an external scheduler. A nonzero result or missing run is an alert.
set -euo pipefail
umask 077
[[ $# == 2 ]] || { echo 'usage: record-scrub.sh ORIGIN REVIEWER_TOKEN_FILE' >&2; exit 2; }
[[ $1 =~ ^(https://[a-zA-Z0-9.-]+|http://127\.0\.0\.1)(:[0-9]+)?$ ]] || exit 2
token=$(<"$2")
LC_ALL=C
[[ $token =~ ^[[:graph:]]{32,}$ ]] || exit 2
request_id=$(cat /proc/sys/kernel/random/uuid)
printf 'Authorization: Bearer %s\n' "$token" |
    curl -q --silent --show-error --fail --max-time "${SCRUB_TIMEOUT_SECONDS:-300}" \
        --header @- --header 'Content-Type: application/json' \
        --data-binary "{\"request_id\":\"$request_id\",\"action\":{\"op\":\"verify\"}}" "$1/records" |
    jq -e -c --arg id "$request_id" '
        if (.head | test("^[a-f0-9]{64}$")) and (.merkle_root | test("^[a-f0-9]{64}$"))
           and (.through | test("^[0-9]+$")) and .externally_verified == false
        then . + {request_id:$id} else error("Invalid verification response") end |
        if .unresolved_attempts == [] then .
        else error("Investigate unresolved attempts: " + (.unresolved_attempts | tostring)) end'
