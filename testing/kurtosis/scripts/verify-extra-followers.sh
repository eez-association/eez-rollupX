#!/usr/bin/env bash
# Compare every extra follower with eez-node on the settled L2 prefix.
set -euo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
: "${KURTOSIS_ENCLAVE:?}"
mapfile -t followers < <(jq -r '.[].name' <<<"${EEZ_EXTRA_FOLLOWERS:-[]}")
(( ${#followers[@]} > 0 )) || exit 0

# shellcheck disable=SC1091
source "$HERE/../ports.sh" >/dev/null
deployments="$(mktemp -d)"
trap 'rm -rf "$deployments"' EXIT
kurtosis files download "$KURTOSIS_ENCLAVE" eez-deployments "$deployments" >/dev/null
# shellcheck disable=SC1091
source "$deployments/deployments.env"
l1="$EEZ_DEVNET_L1_RPC"
reference="$EEZ_DEVNET_L2_RPC"
account=0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266

settled="$(cast call "$EEZ_REGISTRY_ADDRESS" 'rollups(uint64)(address,bytes32,uint256)' \
    "$EEZ_ROLLUP_ID" --rpc-url "$l1" | sed -n '2p' | tr -d '[:space:]')"
height="$(cast to-dec "$(cast block "$settled" --json --rpc-url "$reference" | jq -r .number)")"
(( height > 0 )) || { echo "no settled L2 block to compare" >&2; exit 1; }
echo "==> settled L2 block $height ($settled)"

header() {
    cast block "$1" --json --rpc-url "$2" | jq -c '[.number, .hash, .stateRoot, .receiptsRoot, .transactionsRoot]'
}

compare() {
    local name="$1" url block expected actual deadline
    url="$(kurtosis port print "$KURTOSIS_ENCLAVE" "$name" rpc)"
    [[ "$url" == http://* || "$url" == https://* ]] || url="http://$url"
    [[ "$(header 0 "$url")" == "$(header 0 "$reference")" ]] || { echo "$name: genesis differs" >&2; return 1; }
    deadline=$((SECONDS + ${EEZ_EXTRA_FOLLOWER_TIMEOUT_SECS:-600}))
    until cast block "$settled" --field number --rpc-url "$url" >/dev/null 2>&1; do
        (( SECONDS < deadline )) || { echo "$name: settled block $settled not found" >&2; return 1; }
        sleep 5
    done
    for ((block = 0; block <= height; block++)); do
        expected="$(header "$block" "$reference")"
        actual="$(header "$block" "$url")"
        [[ "$actual" == "$expected" ]] || {
            echo "$name: block $block differs: $actual != $expected" >&2; return 1;
        }
    done
    for query in balance nonce; do
        [[ "$(cast "$query" "$account" --block "$settled" --rpc-url "$url")" == \
           "$(cast "$query" "$account" --block "$settled" --rpc-url "$reference")" ]] || {
            echo "$name: account $query differs at the settled block" >&2; return 1;
        }
    done
    echo "$name: blocks 0..$height match eez-node (hash, state root, receipts root, transactions root)"
}

failed=0
for name in "${followers[@]}"; do
    compare "$name" || failed=1
done
exit "$failed"
