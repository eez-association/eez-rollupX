#!/usr/bin/env bash
# Settle the live devnet with an extra composer and a mixed 2-of-3 quorum: the
# proof-signer image (member 0) and two native eez-proof-signer processes.
# Every batch must come from the extra composer's poster with a quorum of
# proofs. With one native member down it must still settle with the other two.
# With both down it must send nothing. It must settle again once one is back.
# This raises the manager threshold to 2, so it must run last.
set -euo pipefail
K="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
REPO="$(cd "$K/../.." && pwd)"
ENCLAVE="${KURTOSIS_ENCLAVE:?}"
: "${KURTOSIS_ARGS_FILE:?}" "${EEZ_EXTRA_COMPOSER_IMAGE:?}" "${EEZ_PROOF_SIGNER_IMAGE:?}"
result="${EEZ_CI_RESULT_DIR:-$REPO/artifacts/kurtosis-e2e}/checks/extra-composer"
mkdir -p "$result"
work="$(mktemp -d)"
suffix="$(openssl rand -hex 6)"
containers=("eez-extra-composer-$suffix" "eez-extra-prover-$suffix")
native_pids=("" "" "")
probe_pid=""
# shellcheck disable=SC1091
source "$K/scripts/lib.sh"
# shellcheck source=/dev/null
source "$K/ports.sh" >/dev/null
L1="$EEZ_DEVNET_L1_RPC"

cleanup() {
    local pid container
    for pid in "${native_pids[@]}" "$probe_pid"; do
        [[ -z "$pid" ]] || kill "$pid" 2>/dev/null || true
    done
    for container in "${containers[@]}"; do
        docker logs "$container" >"$result/$container.log" 2>&1 || true
        docker rm -f "$container" >/dev/null 2>&1 || true
    done
    rm -rf "$work" 2>/dev/null || true
}
trap cleanup EXIT

endpoint() { # <service> <port id> -> http URL on the runner
    local value
    value="$(kurtosis port print "$ENCLAVE" "$1" "$2")"
    [[ "$value" == http://* || "$value" == https://* ]] || value="http://$value"
    printf '%s\n' "$value"
}

free_port() {
    python3 -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])'
}

send() { # <key> <cast send arguments...> -> receipt JSON; retried while other posts take the nonce
    send_unless false -- "$@"
}

# A call that timed out can still be mined, and the same manager call then
# reverts. Before each attempt, stop when the chain has the state of the call.
send_unless() { # <check command...> -- <key> <cast send arguments...> -> receipt JSON, or nothing if the check passes
    local check=() key receipt attempt
    while [[ "$1" != -- ]]; do check+=("$1"); shift; done
    key="$2"
    shift 2
    for attempt in 1 2 3 4 5; do
        "${check[@]}" && return 0
        if receipt="$(cast send --private-key "$key" --rpc-url "$L1" --json --timeout 60 "$@" 2>/dev/null)" &&
            [[ "$(jq -r .status <<<"$receipt")" == 0x1 ]]; then
            printf '%s\n' "$receipt"
            return 0
        fi
        echo "cast send ${1:-} failed (attempt $attempt)" >&2
        sleep 3
    done
    "${check[@]}"
}

proof_system_added() { # <index>
    [[ "$(cast call "$EEZ_ROLLUP_MANAGER_ADDRESS" 'verificationKey(address)(bytes32)' "${systems[$1]}" \
        --rpc-url "$L1")" == "${vkeys[$1]}" ]]
}

threshold_is() { # <threshold>
    [[ "$(cast call "$EEZ_ROLLUP_MANAGER_ADDRESS" 'threshold()(uint256)' --rpc-url "$L1")" == "$1" ]]
}

wait_l1_blocks() { # <count>; at most three L1 slots of 12 s per block
    local target deadline=$((SECONDS + 36 * $1))
    target=$(( $(cast block-number --rpc-url "$L1") + $1 ))
    until (( $(cast block-number --rpc-url "$L1") >= target )); do
        (( SECONDS < deadline )) || { echo "L1 did not reach block $target" >&2; return 1; }
        sleep 2
    done
}

l2_block_time_ms() { # -> l2_block_time_ms of the arguments, as main.star reads it
    local value
    value="$(yaml_value l2_block_time_ms)" || value=2000
    [[ "$value" =~ ^[1-9][0-9]*000$ ]] || { echo "l2_block_time_ms must be whole seconds: $value" >&2; return 1; }
    printf '%s\n' "$value"
}

wait_listening() { # <port>
    local attempt
    for attempt in $(seq 120); do
        if (exec 3<>"/dev/tcp/127.0.0.1/$1") 2>/dev/null; then return 0; fi
        sleep 1
    done
    echo "no prover listens on port $1 after $attempt s" >&2
    return 1
}

# Forwards the builder RPC for the extra composer and counts eth_send* calls.
start_builder_probe() { # <upstream URL> <port> <count file>
    python3 - "$@" <<'PY' &
import http.server, json, sys, urllib.request

upstream, port, counter = sys.argv[1], int(sys.argv[2]), sys.argv[3]
sends = 0
open(counter, "w").write("0")


class Forward(http.server.BaseHTTPRequestHandler):
    def do_POST(self):
        global sends
        body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
        try:
            calls = json.loads(body)
            calls = calls if isinstance(calls, list) else [calls]
            if any(str(call.get("method", "")).startswith("eth_send") for call in calls):
                sends += 1
                open(counter, "w").write(str(sends))
        except (ValueError, AttributeError):
            pass
        request = urllib.request.Request(upstream, body, {"Content-Type": "application/json"})
        try:
            with urllib.request.urlopen(request, timeout=12) as response:
                status, reply = response.status, response.read()
        except urllib.error.HTTPError as error:
            status, reply = error.code, error.read()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(reply)))
        self.end_headers()
        self.wfile.write(reply)

    def log_message(self, *args):
        pass


http.server.ThreadingHTTPServer(("127.0.0.1", port), Forward).serve_forever()
PY
    probe_pid=$!
}

member_env() { # <index> -> deployments.env with this member's identity appended
    local i="$1"
    cat "$work/out/deployments.env"
    printf 'EEZ_PROOF_SIGNER_KEY=%s\nEEZ_ATTESTER_ADDRESS=%s\nEEZ_PROOF_SYSTEM=%s\n' \
        "${keys[i]}" "${attesters[i]}" "${systems[i]}"
    printf 'EEZ_ECDSA_PROOF_SYSTEM_ADDRESS=%s\nEEZ_VKEY=%s\nEEZ_L2_BLOCK_TIME_SECS=%s\n' \
        "${systems[i]}" "${vkeys[i]}" "$((block_time_ms / 1000))"
}

start_native() { # <index>
    local i="$1"
    member_env "$i" >"$work/member-$i.env"
    (
        set -a
        # shellcheck source=/dev/null
        source "$work/member-$i.env"
        set +a
        exec eez-proof-signer --listen-addr="127.0.0.1:${ports[i]}" \
            --chain-config="$work/out/l2-genesis.json" --l1-chain-config="$work/genesis/genesis.json"
    ) >>"$result/native-prover-$i.log" 2>&1 &
    native_pids[i]=$!
}

stop_native() { # <index>
    local i="$1"
    kill "${native_pids[i]}"
    wait "${native_pids[i]}" || true
    native_pids[i]=""
}

# The proof-signer contract, on the host network and a loopback listener.
start_image_prover() {
    mkdir -p "$work/member-0"
    cp "$work/out/l2-genesis.json" "$work/member-0/"
    member_env 0 >"$work/member-0/deployments.env"
    chmod -R a+rX "$work/member-0"
    docker run -d --init --name "${containers[1]}" --network host \
        --mount "type=bind,src=$work/member-0,dst=/out,readonly" \
        --mount "type=bind,src=$work/genesis,dst=/genesis,readonly" \
        --entrypoint /bin/sh "$EEZ_PROOF_SIGNER_IMAGE" -c \
        "set -a; . /out/deployments.env; set +a; exec eez-proof-signer --listen-addr=127.0.0.1:${ports[0]} \
--chain-config=/out/l2-genesis.json --l1-chain-config=/genesis/genesis.json" >/dev/null
}

start_composer() {
    local provers="" i
    for i in 0 1 2; do
        provers+="${provers:+,}http://127.0.0.1:${ports[i]}=${attesters[i]}=${systems[i]}"
    done
    mkdir -p "$work/composer-data"
    chmod 0777 "$work/composer-data"
    EEZ_L1_POSTER_KEY="$poster_key" docker run -d --init --name "${containers[0]}" --network host \
        --mount "type=bind,src=$work/out,dst=/out,readonly" \
        --mount "type=bind,src=$work/genesis,dst=/genesis,readonly" \
        --mount "type=bind,src=$work/composer-data,dst=/data" \
        --env "EEZ_L1_RPC_URL=$L1" --env "EEZ_L1_BEACON_URL=$(endpoint cl-1-lighthouse-reth http)" \
        --env "EEZ_L1_CHAIN_ID=$(cast chain-id --rpc-url "$L1")" --env EEZ_L1_CHAIN_CONFIG=/genesis/genesis.json \
        --env "EEZ_L2_CHAIN_ID=$(cast chain-id --rpc-url "$EEZ_DEVNET_L2_RPC")" --env EEZ_L2_GENESIS=/out/l2-genesis.json \
        --env "EEZ_L2_BLOCK_TIME_MS=$block_time_ms" --env EEZ_DEPLOYMENTS_FILE=/out/deployments.env \
        --env "EEZ_L2_REFERENCE_RPC_URL=$EEZ_DEVNET_L2_RPC" --env "EEZ_L2_WITNESS_RPC_URL=$EEZ_DEVNET_L2_FRONT" \
        --env "EEZ_L1_BUILDER_RPC_URL=http://127.0.0.1:$probe_port" --env "EEZ_PROVERS=$provers" \
        --env EEZ_L1_POSTER_KEY --env EEZ_DATA_DIR=/data \
        --env "EEZ_RPC_PORT=$(free_port)" "$EEZ_EXTRA_COMPOSER_IMAGE" >/dev/null
}

# A reverted post emits no BatchPosted event, so read every transaction of the
# poster from the L1 blocks, not from the registry logs.
scan_poster() { # append the poster's transactions in the L1 blocks after $scanned to batches, in L1 order
    local tip height hashes
    tip="$(cast block-number --rpc-url "$L1")" || return 1
    for ((height = scanned + 1; height <= tip; height++)); do
        hashes="$(cast block "$height" --full --json --rpc-url "$L1" | jq -er --arg poster "${poster,,}" '
            (.transactions // error("no transactions")) | map(select((.from | ascii_downcase) == $poster) | .hash)
            | join("\n")')" || return 1
        [[ -z "$hashes" ]] || mapfile -t -O "${#batches[@]}" batches <<<"$hashes"
        scanned=$height
    done
}

# A failed RPC read must not drop a batch. scan_poster keeps the blocks it
# read, so a retry reads only the rest.
read_batches() { # -> batches: every transaction of the poster since the composer started
    local attempt
    for attempt in 1 2 3 4 5; do
        scan_poster && return 0
        echo "reading the poster's transactions failed (attempt $attempt)" >&2
        sleep 3
    done
    return 1
}

proof_systems() { # <hash> -> indexes of the members whose proof system the calldata names
    local input i
    input="$(cast tx "$1" input --rpc-url "$L1" | tr '[:upper:]' '[:lower:]')"
    for i in 0 1 2; do
        [[ "$input" == *"$(tr '[:upper:]' '[:lower:]' <<<"${systems[i]#0x}")"* ]] && printf '%s ' "$i"
    done
    echo
}

wait_settled() { # <phase> <batch count> <timeout s> <required member indexes...>
    local phase="$1" count="$2" deadline=$((SECONDS + $3)) hash members required
    shift 3
    while :; do
        read_batches || return 1
        (( ${#batches[@]} >= count )) && break
        (( SECONDS < deadline )) || { echo "$phase: ${#batches[@]} of $count batches settled" >&2; return 1; }
        sleep 5
    done
    for hash in "${batches[@]:settled}"; do
        [[ "$(cast receipt "$hash" --json --rpc-url "$L1" | jq -r .status)" == 0x1 ]] || { echo "$phase: $hash reverted" >&2; return 1; }
        [[ "$(cast tx "$hash" to --rpc-url "$L1" | tr '[:upper:]' '[:lower:]')" == "${EEZ_REGISTRY_ADDRESS,,}" ]] \
            || { echo "$phase: $hash is not sent to the registry" >&2; return 1; }
        [[ "$(cast tx "$hash" input --rpc-url "$L1" | tr '[:upper:]' '[:lower:]')" == "$post_selector"* ]] \
            || { echo "$phase: $hash is not a postAndVerifyBatch call" >&2; return 1; }
        members="$(proof_systems "$hash")"
        (( $(wc -w <<<"$members") >= 2 )) || { echo "$phase: $hash has proofs from [$members]" >&2; return 1; }
        for required in "$@"; do
            [[ " $members" == *" $required "* ]] || { echo "$phase: $hash lacks member $required: [$members]" >&2; return 1; }
        done
        echo "$phase: batch $hash settled with proofs from members [$members]"
    done
    settled=${#batches[@]}
}

kurtosis files download "$ENCLAVE" eez-deployments "$work/out" >/dev/null
kurtosis files download "$ENCLAVE" el_cl_genesis_data "$work/genesis" >/dev/null
set -a
# shellcheck source=/dev/null
source "$work/out/deployments.env"
set +a
owner="$(yaml_value poster_key)"
[[ "$owner" =~ ^0x[[:xdigit:]]{64}$ ]] || { echo "the devnet arguments name no deployer key" >&2; exit 1; }
block_time_ms="$(l2_block_time_ms)"

profile="$(eez-genesis-block-hash "$work/out/l2-genesis.json" --network-profile "$work/genesis/genesis.json")"
domain="$(cast keccak EEZ_ROLLUPX_VERIFICATION_KEY_V1)"
bytecode="$(jq -er .bytecode.object "$REPO/contracts/out/ECDSAProofSystem.sol/ECDSAProofSystem.json")"
keys=() attesters=() systems=() vkeys=() ports=() batches=()
for i in 0 1 2; do
    keys[i]="0x$(openssl rand -hex 32)"
    attesters[i]="$(cast wallet address --private-key "${keys[i]}")"
    constructor="$(cast abi-encode 'f(address)' "${attesters[i]}")"
    systems[i]="$(send "$owner" --create "$bytecode${constructor#0x}" | jq -er .contractAddress)"
    vkeys[i]="$(cast keccak "$(cast abi-encode 'f(bytes32,bytes32,address,address,address)' \
        "$domain" "$profile" "$EEZ_REGISTRY_ADDRESS" "${systems[i]}" "${attesters[i]}")")"
done
for i in 0 1 2; do
    send_unless proof_system_added "$i" -- \
        "$owner" "$EEZ_ROLLUP_MANAGER_ADDRESS" 'addProofSystem(address,bytes32)' "${systems[i]}" "${vkeys[i]}" >/dev/null
done
poster_key="0x$(openssl rand -hex 32)"
poster="$(cast wallet address --private-key "$poster_key")"
send "$owner" "$poster" --value 10ether >/dev/null
send_unless threshold_is 2 -- "$owner" "$EEZ_ROLLUP_MANAGER_ADDRESS" 'setThreshold(uint256)' 2 >/dev/null
echo "==> threshold 2 of proof systems ${systems[*]}; extra composer poster $poster"

# Choose the ports just before the members start. A member keeps its port
# after a restart: the composer has it in EEZ_PROVERS.
# free_port closes its socket, so the same port can come back: pick again.
for i in 0 1 2; do
    ports[i]="$(free_port)"
    while [[ " ${ports[*]:0:i} " == *" ${ports[i]} "* ]]; do ports[i]="$(free_port)"; done
done
start_image_prover
start_native 1
start_native 2
for i in 0 1 2; do wait_listening "${ports[i]}"; done
probe_port="$(free_port)"
start_builder_probe "$(endpoint "${KURTOSIS_BUILDER_SERVICE:-el-2-reth-builder-lighthouse}" rbuilder-rpc)" \
    "$probe_port" "$work/builder-sends"
# EEZPostBatcher keeps the registry's postAndVerifyBatch selector.
post_selector="0x$(jq -er '.methodIdentifiers | to_entries[] | select(.key | startswith("postAndVerifyBatch(")) | .value' \
    "$REPO/contracts/out/EEZPostBatcher.sol/EEZPostBatcher.json")"
scanned="$(cast block-number --rpc-url "$L1")"
scanned=$((scanned - 1))
settled=0
start_composer

wait_settled all-members 2 480
# A batch signed before an outage may still land in the next two blocks.
stop_native 2
wait_l1_blocks 2
wait_settled transition "$settled" 0
wait_settled one-member-down $((settled + 1)) 240 0 1

stop_native 1
wait_l1_blocks 2
nonce="$(cast nonce "$poster" --rpc-url "$L1")"
sends="$(cat "$work/builder-sends")"
wait_l1_blocks 5
[[ "$(cast nonce "$poster" --rpc-url "$L1")" == "$nonce" ]] || { echo "posted a batch without a quorum" >&2; exit 1; }
[[ "$(cat "$work/builder-sends")" == "$sends" ]] || { echo "sent a bundle without a quorum" >&2; exit 1; }
echo "without-quorum: no transaction and no builder submission in 5 L1 blocks"

wait_settled transition "$settled" 0
start_native 1
wait_listening "${ports[1]}"
wait_settled recovered $((settled + 1)) 240 0 1
echo "extra composer settled $settled batches with a mixed 2-of-3 quorum and sent nothing below it"
