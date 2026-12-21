#!/usr/bin/env bash
# Install llvm-tools-preview for the active Rust toolchain before running.
set -euo pipefail
if [[ ${TARBOX_INSTRUMENT_RUSTC:-} == 1 && $# -gt 0 ]]; then
    exec "$@" -Cinstrument-coverage
fi
cd "$(dirname "$0")/.."
: "${DATABASE_URL:?Use a disposable PostgreSQL test cluster}"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target/audit-coverage}"
export RUSTC_WORKSPACE_WRAPPER="$PWD/scripts/audit-coverage.sh" TARBOX_INSTRUMENT_RUSTC=1
export PATH="$(rustc --print sysroot)/lib/rustlib/$(rustc -vV | sed -n 's/^host: //p')/bin:$PATH"
export CARGO_PROFILE_TEST_DEBUG=0 CARGO_TERM_COLOR=never
mkdir -p "$CARGO_TARGET_DIR"
base=$(mktemp -d "$CARGO_TARGET_DIR/profiles.XXXXXXXX")
echo "Coverage reports in $base"
for group in unit integration; do
    mkdir "$base/$group"
    export LLVM_PROFILE_FILE="$base/$group/%m-%p.profraw"
    opts=(--lib --bins)
    if [[ $group == integration ]]; then
        opts=(--test rest_audit --test composition_http --test audit_system_integration_test
              --test audit_e2e_test --test mount_io --test composition_cli
              --test composition_e2e --test filesystem_layer_integration_test)
    fi
    cargo test --locked "${opts[@]}" --no-fail-fast -- --test-threads=4 2>&1 | tee "$base/$group.log"
done
for group in unit integration both; do
    profiles=("$base/$group")
    [[ $group != both ]] || profiles=("$base/unit" "$base/integration")
    llvm-profdata merge -sparse "${profiles[@]}" -o "$base/$group.data"
    objects=()
    for profile in "${profiles[@]}"; do
        while read -r exe; do objects+=(-object "$exe"); done < <(sed -n 's/^ *Running .* (\(.*\))$/\1/p' "$profile.log")
    done
    if [[ $group != unit ]]; then objects+=(-object "$CARGO_TARGET_DIR/debug/tarbox"); fi
    llvm-cov report -instr-profile="$base/$group.data" "${objects[@]}" -ignore-filename-regex='/.cargo/|rustc/|/tests/' > "$base/$group.report"
    awk -v group="$group" '
      /src\/(audit[.\/]|storage\/audit.rs|cli\/audit.rs)/ {a+=$8; b+=$9}
      /src\/api[.\/]/ {c+=$8; d+=$9}
      END {
        if (!a || !c) exit 1
        audit=100*(a-b)/a; api=100*(c-d)/c
        printf "%s audit %.2f%% (%d/%d) REST %.2f%% (%d/%d)\n",group,audit,a-b,a,api,c-d,c
        if (audit <= (group=="unit"?55:group=="integration"?25:80) || (group=="integration" && api<=80)) exit 1
      }' "$base/$group.report"
done
