#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

task_target="${CARGO_TARGET_DIR:-target}"
fixture_target="$task_target/test-fixture"
mkdir -p "$task_target/test-wasm"
check_sha256() {
    local expected="$1" file="$2" actual
    if command -v sha256sum >/dev/null 2>&1; then
        actual="$(sha256sum < "$file" | awk '{print $1}')"
    else
        actual="$(shasum -a 256 < "$file" | awk '{print $1}')"
    fi
    if [[ "$actual" != "$expected" ]]; then
        echo "SHA-256 mismatch for $file: expected $expected, got $actual" >&2
        return 1
    fi
}

old_bridge="$task_target/test-wasm/bridge-v061.wasm.gz"
v061_sha=e1dd9e33b76630db219d50a514931eefd4bd1eef6772f40ca7e07c32a72d3923
if [[ -n ${BRIDGE_V061_WASM:-} ]]; then
    check_sha256 "$v061_sha" "$BRIDGE_V061_WASM"
    if [[ ! "$BRIDGE_V061_WASM" -ef "$old_bridge" ]]; then
        cp "$BRIDGE_V061_WASM" "$old_bridge"
    fi
elif [[ ! -f "$old_bridge" ]]; then
    if [[ -f debug/one_bridge_canister.wasm.gz ]] && check_sha256 "$v061_sha" debug/one_bridge_canister.wasm.gz >/dev/null 2>&1; then
        cp debug/one_bridge_canister.wasm.gz "$old_bridge"
    else
        curl --fail --location --silent --show-error --retry 2 \
            https://github.com/ldclabs/ic-one-bridge/releases/download/v0.6.1/one_bridge_canister.wasm.gz \
            --output "$old_bridge.download"
        check_sha256 "$v061_sha" "$old_bridge.download"
        mv "$old_bridge.download" "$old_bridge"
    fi
fi
check_sha256 "$v061_sha" "$old_bridge"
cargo build --locked --release --target wasm32-unknown-unknown -p one_bridge_canister --target-dir "$task_target"
cp "$task_target/wasm32-unknown-unknown/release/one_bridge_canister.wasm" "$task_target/test-wasm/bridge.wasm"
# A separate target keeps the fault-injection artifact out of the deploy path.
cargo build --locked --release --target wasm32-unknown-unknown -p one_bridge_canister --features test-hooks --target-dir "$task_target/integration-hooks"
cp "$task_target/integration-hooks/wasm32-unknown-unknown/release/one_bridge_canister.wasm" "$task_target/test-wasm/bridge-hooks.wasm"
cargo build --locked --manifest-path src/one_bridge_canister/tests/fixtures/Cargo.toml --release --target wasm32-unknown-unknown --target-dir "$fixture_target"
cp "$fixture_target/wasm32-unknown-unknown/release/bridge_test_fixture.wasm" "$task_target/test-wasm/ledger.wasm"
cargo build --locked --manifest-path src/one_bridge_canister/tests/fixtures/Cargo.toml --release --target wasm32-unknown-unknown --target-dir "$fixture_target" --features legacy
cp "$fixture_target/wasm32-unknown-unknown/release/bridge_test_fixture.wasm" "$task_target/test-wasm/legacy.wasm"
export BRIDGE_TEST_WASM_DIR="$(cd "$task_target/test-wasm" && pwd)"
cargo test --locked -p one_bridge_canister --test recovery -- --ignored --nocapture
