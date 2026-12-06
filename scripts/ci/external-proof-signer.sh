#!/usr/bin/env bash
# EEZ_TEST_PROOF_SIGNER_BIN for native tests with a caller's proof signer image.
# The first signer of each test process runs EEZ_TEST_EXTERNAL_PROOF_SIGNER_IMAGE
# with the Kurtosis signer contract (testing/kurtosis/README.md). The other
# signers run the native executable with unchanged arguments.
set -euo pipefail
export PATH="${PATH:-/usr/local/bin:/usr/bin:/bin}"
native="${EEZ_TEST_EXTERNAL_PROOF_SIGNER_NATIVE_BIN:?}"
image="${EEZ_TEST_EXTERNAL_PROOF_SIGNER_IMAGE:?}"
if ! mkdir "/tmp/eez-external-proof-signer-$PPID" 2>/dev/null; then
    exec "$native" "$@"
fi

declare -A value=()
while (( $# > 0 )); do
    [[ $# -ge 2 && "$1" == --* ]] || { echo "unsupported signer arguments: $*" >&2; exit 1; }
    value["${1#--}"]="$2"
    shift 2
done
listen="${value[listen-addr]:?}"
[[ "$listen" =~ ^127\.0\.0\.1:[0-9]{1,5}$ ]] || { echo "expected a loopback listener: $listen" >&2; exit 1; }
work="$(mktemp -d)"
chmod 0755 "$work"
cp "${value[chain-config]:?}" "$work/l2-genesis.json"
cp "${value[l1-chain-config]#*:}" "$work/l1-genesis.json"
chmod 0644 "$work"/*.json
block_time="$(jq -er '.config.rollupX.blockIntervalSeconds // 2' "$work/l2-genesis.json")"
name="eez-external-proof-signer-$PPID-${listen##*:}"
args=(--name "$name" --label eez.test.external-proof-signer=1 --network host --init
      --mount "type=bind,src=$work/l2-genesis.json,dst=/out/l2-genesis.json,readonly"
      --mount "type=bind,src=$work/l1-genesis.json,dst=/genesis/genesis.json,readonly"
      --env EEZ_PROOF_SIGNER_KEY --env "EEZ_CI_H2C_BIND=$listen"
      --env "EEZ_ATTESTER_ADDRESS=${value[attester-address]:?}"
      --env "EEZ_PROOF_SYSTEM=${value[proof-system]:?}"
      --env "EEZ_ECDSA_PROOF_SYSTEM_ADDRESS=${value[proof-system]}"
      --env "EEZ_VKEY=${value[vkey]:?}" --env "EEZ_ROLLUP_ID=${value[rollup-id]:?}"
      --env "EEZ_L2_SYSTEM_ADDRESS=${value[l2-system-address]:?}"
      --env "EEZ_ROLLUP_MANAGER_ADDRESS=${value[manager-address]:?}"
      --env "EEZ_REGISTRY_ADDRESS=${value[registry-address]:?}"
      --env "EEZ_INITIAL_BLOCK_HASH=${EEZ_TEST_EXTERNAL_PROOF_SIGNER_INITIAL_BLOCK_HASH:?}"
      --env "EEZ_L2_BLOCK_TIME_SECS=$block_time" --env RUST_LOG --env NO_COLOR)
if [[ -n "${EEZ_PROOF_SIGNER_MAX_REQUEST_BLOCKS:-}" ]]; then
    args+=(--env EEZ_PROOF_SIGNER_MAX_REQUEST_BLOCKS)
fi
if [[ -n "${EEZ_PROOF_SIGNER_TLS_DIR:-}" ]]; then
    cp -R "$EEZ_PROOF_SIGNER_TLS_DIR" "$work/tls"
    chmod -R a+rX "$work/tls"
    args+=(--mount "type=bind,src=$work/tls,dst=/tls/server,readonly" --env EEZ_PROOF_SIGNER_TLS_DIR=/tls/server)
fi
export DOCKER_CONFIG="$work/docker"
mkdir "$DOCKER_CONFIG"
echo "external proof signer: image $image, container $name, listener $listen"
( while kill -0 $$ 2>/dev/null; do sleep 1; done; docker rm -f "$name" >/dev/null 2>&1 || true ) &
exec docker run --rm "${args[@]}" --entrypoint /bin/sh "$image" -c 'exec eez-proof-signer "$@"' eez-proof-signer \
    --listen-addr=0.0.0.0:50061 --chain-config=/out/l2-genesis.json --l1-chain-config=/genesis/genesis.json
