#!/usr/bin/env bash
# Compare every extra follower with eez-node on the settled L2 prefix.
# With "recovery", also restart each follower and start a fresh copy of it
# (<name>-late) without EEZ_L2_REFERENCE_RPC_URL. The copy must derive the whole
# settled prefix from L1.
set -euo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
: "${KURTOSIS_ENCLAVE:?}"
mapfile -t followers < <(jq -r '.[].name' <<<"${EEZ_EXTRA_FOLLOWERS:-[]}")
(( ${#followers[@]} > 0 )) || exit 0

# shellcheck source=/dev/null
source "$HERE/../ports.sh" >/dev/null
scratch="$(mktemp -d)"
trap 'rm -rf "$scratch"' EXIT
kurtosis files download "$KURTOSIS_ENCLAVE" eez-deployments "$scratch/deployments" >/dev/null
# shellcheck disable=SC1091
source "$scratch/deployments/deployments.env"
l1="$EEZ_DEVNET_L1_RPC"
reference="$EEZ_DEVNET_L2_RPC"
account=0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266

read_settled() {
    settled="$(cast call "$EEZ_REGISTRY_ADDRESS" 'rollups(uint64)(address,bytes32,uint256)' \
        "$EEZ_ROLLUP_ID" --rpc-url "$l1" | sed -n '2p' | tr -d '[:space:]')"
    height="$(cast to-dec "$(cast block "$settled" --json --rpc-url "$reference" | jq -r .number)")"
}

# Wait until the registry settles an L2 block above <height>. No traffic is
# needed: EEZ_SETTLEMENT_MAX_UNSETTLED_L2_BLOCKS in ci-args.yaml (150 blocks of
# 2 s) makes an idle network settle in about 5 minutes.
wait_for_settled_above() {
    local deadline=$((SECONDS + ${EEZ_EXTRA_FOLLOWER_TIMEOUT_SECS:-600}))
    read_settled
    until (( height > $1 )); do
        (( SECONDS < deadline )) || { echo "no settled L2 block above $1" >&2; exit 1; }
        sleep 5
        read_settled
    done
    echo "==> settled L2 block $height ($settled)"
}

header() {
    cast block "$1" --json --rpc-url "$2" | jq -ce '[.number, .hash, .stateRoot, .receiptsRoot, .transactionsRoot]'
}

# compare runs under `||`, so set -e is off: check every read explicitly.
same() { # <what> <follower value> <eez-node value>
    [[ -n "$2" && "$2" == "$3" ]] || { echo "$1: follower '$2' differs from eez-node '$3'" >&2; return 1; }
}

compare() {
    local name="$1" url block expected actual deadline query safe safe_number rpc
    url="$(kurtosis port print "$KURTOSIS_ENCLAVE" "$name" rpc)" || return 1
    [[ "$url" == http://* || "$url" == https://* ]] || url="http://$url"
    deadline=$((SECONDS + ${EEZ_EXTRA_FOLLOWER_TIMEOUT_SECS:-600}))
    until cast block "$settled" --field number --rpc-url "$url" >/dev/null 2>&1; do
        (( SECONDS < deadline )) || { echo "$name: settled block $settled not found" >&2; return 1; }
        sleep 5
    done
    # A follower that copies blocks without derivation has no safe head there.
    until safe="$(cast block safe --json --rpc-url "$url" 2>/dev/null | jq -ce '[.number, .hash]')" &&
        safe_number="$(cast to-dec "$(jq -r '.[0]' <<<"$safe")")" && (( safe_number >= height )); do
        (( SECONDS < deadline )) || { echo "$name: safe head is below the settled block $height" >&2; return 1; }
        sleep 5
    done
    actual="$(header 0 "$url")" && expected="$(header 0 "$reference")" || return 1
    same "$name genesis" "$actual" "$expected" || return 1
    for ((block = 0; block <= height; block++)); do
        actual="$(header "$block" "$url")" && expected="$(header "$block" "$reference")" || return 1
        same "$name block $block" "$actual" "$expected" || return 1
    done
    # The safe tag must name the canonical block at its height, not only the height.
    for rpc in "$url" "$reference"; do
        expected="$(cast block "$safe_number" --json --rpc-url "$rpc" | jq -ce '[.number, .hash]')" || return 1
        same "$name safe block $safe_number on $rpc" "$safe" "$expected" || return 1
    done
    for query in balance nonce; do
        actual="$(cast "$query" "$account" --block "$settled" --rpc-url "$url")" &&
            expected="$(cast "$query" "$account" --block "$settled" --rpc-url "$reference")" || return 1
        same "$name account $query at the settled block" "$actual" "$expected" || return 1
    done
    echo "$name: blocks 0..$height match eez-node (hash, state root, receipts root, transactions root)"
}

compare_all() { # <height> <follower...>: compare on a settled block above <height>
    local name failed=0
    wait_for_settled_above "$1"
    shift
    for name in "$@"; do
        compare "$name" || failed=1
    done
    return "$failed"
}

compare_all 0 "${followers[@]}"
[[ "${1:-}" == recovery ]] || exit 0

# After the restart, compare on a settled block above every block that a
# follower stored before it. A follower that serves its stored blocks but does
# not derive again fails.
stored="$height"
for name in "${followers[@]}"; do
    url="$(kurtosis port print "$KURTOSIS_ENCLAVE" "$name" rpc)"
    [[ "$url" == http://* || "$url" == https://* ]] || url="http://$url"
    latest="$(cast block-number --rpc-url "$url")"
    (( latest <= stored )) || stored="$latest"
    echo "==> restarting $name"
    kurtosis service stop "$KURTOSIS_ENCLAVE" "$name" >/dev/null
    kurtosis service start "$KURTOSIS_ENCLAVE" "$name" >/dev/null
done
compare_all "$stored" "${followers[@]}"

kurtosis files download "$KURTOSIS_ENCLAVE" eez-extra-followers "$scratch/specs" >/dev/null
mkdir "$scratch/late"
echo "name: github.com/eez-association/eez-rollupX/late-followers" > "$scratch/late/kurtosis.yml"
cat > "$scratch/late/main.star" <<'STAR'
def run(plan, args):
    for extra in args["followers"]:
        config = {
            "image": extra["image"],
            "ports": {"rpc": PortSpec(number=int(extra["env"]["EEZ_RPC_PORT"]), transport_protocol="TCP",
                                      application_protocol="http", wait="5m")},
            "files": {"/out": "eez-deployments", "/genesis": "el_cl_genesis_data"},
            "env_vars": extra["env"],
        }
        if extra["cmd"]:
            config["cmd"] = extra["cmd"]
        plan.add_service(name=extra["name"], config=ServiceConfig(**config))
STAR
jq '{followers: [.[] | .name += "-late" | .env |= del(.EEZ_L2_REFERENCE_RPC_URL)]}' \
    "$scratch/specs/extra-followers.json" > "$scratch/late/args.json"
echo "==> starting fresh followers: $(jq -r '[.followers[].name] | join(" ")' "$scratch/late/args.json")"
kurtosis run --enclave "$KURTOSIS_ENCLAVE" "$scratch/late" --args-file "$scratch/late/args.json"
compare_all 0 "${followers[@]/%/-late}"
