#!/usr/bin/env bash
# Kurtosis end-to-end pull-request lane.
set -euo pipefail
(( BASH_VERSINFO[0] > 5 || (BASH_VERSINFO[0] == 5 && BASH_VERSINFO[1] >= 1) )) || {
    echo "run-ci.sh requires Bash 5.1 or newer" >&2; exit 1;
}

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO="$(cd "$HERE/../.." && pwd)"
export KURTOSIS_ENCLAVE="${KURTOSIS_ENCLAVE:-eez-ci}"
export KURTOSIS_BUILDER_SERVICE="${KURTOSIS_BUILDER_SERVICE:-el-2-reth-builder-lighthouse}"
export KURTOSIS_PRIVILEGED=0
# The CI assertions exercise the node, protocol, proof, and settlement paths.
# Keep optional UI/demo services out of this lane so it has no undeclared
# dependency on a sibling eez-rollup-ui checkout or a host-local image.
export EEZ_SKIP_UI_BUILD=1

ROOT_COMMIT="$(git -C "$REPO" rev-parse HEAD)"
PROTOCOL_COMMIT="$(git -C "$REPO/eez-core-protocol" rev-parse HEAD)"
expected_protocol="$(git -C "$REPO" ls-files -s eez-core-protocol | awk '{print $2}')"
[[ "$PROTOCOL_COMMIT" == "$expected_protocol" ]] || {
    echo "eez-core-protocol is not at the pinned revision" >&2; exit 1;
}
# Acquire the suite's existing lock before touching diagnostics or starting
# compilation. A competing invocation must not erase the active run's evidence.
mkdir -p "$REPO/eez-core-protocol/tmp"
exec {preparation_lock}>"$REPO/eez-core-protocol/tmp/.eez-network-e2e.lock"
flock -n "$preparation_lock" || { echo "protocol network suite already running" >&2; exit 1; }

RESULT_DIR="${EEZ_CI_RESULT_DIR:-$REPO/artifacts/kurtosis-e2e}"
mkdir -p "$RESULT_DIR"
export EEZ_CI_RESULT_DIR="$RESULT_DIR"
rm -f "$RESULT_DIR/result.json"

# Validate genesis with the verified release tool from the candidate.
echo "==> verify generated EEZL2 genesis artifacts with the release candidate"
bash "$REPO/scripts/update-eezl2-genesis.sh" --check

ARGS_TEMPLATE="${KURTOSIS_ARGS_FILE:-$HERE/ci-args.yaml}"
export EEZ_NODE_IMAGE="${EEZ_NODE_IMAGE:-eez-node:ci-${GITHUB_SHA:-local}}"
export EEZ_PROOF_SIGNER_IMAGE="${EEZ_PROOF_SIGNER_IMAGE:-eez-proof-signer:ci-${GITHUB_SHA:-local}}"
export EEZ_DEPLOY_IMAGE="${EEZ_DEPLOY_IMAGE:-eez-deploy:ci-${GITHUB_SHA:-local}}"
signed_window_count=0
remote_attestation_count=0
preparation_pids=()
export KURTOSIS_ARGS_FILE="$RESULT_DIR/ci-args.yaml"
# Optional partition of the suite, see README "Extra followers". A caller that
# shards the protocol suite must run every protocol-<i>-of-<n> for one n.
# Only a shard scenario sets the shard: an inherited one must not relax the
# completeness check of the whole suite.
unset EEZ_PROTOCOL_SHARD
SCENARIO="${EEZ_CI_SCENARIO:-all}"
[[ "$SCENARIO" =~ ^(all|waves|waves-basic|waves-mixed-pure|waves-state-chaining|protocol|protocol-([1-9][0-9]*)-of-([1-9][0-9]*)|faults|recovery|composer)$ ]] \
    || { echo "unknown EEZ_CI_SCENARIO: $SCENARIO" >&2; exit 1; }
if [[ -n "${BASH_REMATCH[2]:-}" ]]; then
    (( BASH_REMATCH[2] <= BASH_REMATCH[3] )) || { echo "invalid protocol shard: $SCENARIO" >&2; exit 1; }
    [[ -z "${EEZ_PROTOCOL_SCENARIOS:-}" ]] \
        || { echo "EEZ_PROTOCOL_SCENARIOS cannot be combined with a protocol shard" >&2; exit 1; }
    export EEZ_PROTOCOL_SHARD="${BASH_REMATCH[2]}/${BASH_REMATCH[3]}"
fi
case "$SCENARIO" in
    all|waves) unset EEZ_WAVE_CHECKS ;;
    waves-basic) export EEZ_WAVE_CHECKS="inbound outbound mixed" ;;
    waves-mixed-pure) export EEZ_WAVE_CHECKS="inbound mixed-pure" ;;
    waves-state-chaining) export EEZ_WAVE_CHECKS="inbound state-chaining" ;;
    recovery) export EEZ_WAVE_CHECKS="inbound outbound" ;;
esac
runs() {
    [[ "$SCENARIO" == all || "$SCENARIO" == "$1" || "$SCENARIO" == "$1"-* ||
       ( "$1" == waves && "$SCENARIO" == recovery ) ]]
}
FORGE_THREADS="${EEZ_FORGE_BUILD_THREADS:-1}"
# Optional JSON list of extra followers, see README "Extra followers". The env
# of an entry cannot replace a standard input of main.star's extra_env.
EEZ_EXTRA_FOLLOWERS="$(jq -ce 'def strings: all(.[]; type == "string");
    def standard: IN("EEZ_L1_RPC_URL", "EEZ_L1_BEACON_URL", "EEZ_L1_CHAIN_ID", "EEZ_L1_CHAIN_CONFIG",
        "EEZ_L2_CHAIN_ID", "EEZ_L2_GENESIS", "EEZ_L2_BLOCK_TIME_MS", "EEZ_L2_REFERENCE_RPC_URL",
        "EEZ_DEPLOYMENTS_FILE", "EEZ_RPC_PORT", "EEZ_L2_AUTH_PORT", "EEZ_L2_P2P_PORT");
    if type == "array" and all(.[]; (.name | type == "string" and test("^[a-z][a-z0-9-]*$"))
        and (.image | type == "string" and test("^[A-Za-z0-9][A-Za-z0-9._/:@-]*$"))
        and (.env == null or (.env | type == "object" and strings and all(keys[]; standard | not)))
        and (.cmd == null or (.cmd | type == "array" and strings)))
    then . else error("invalid EEZ_EXTRA_FOLLOWERS") end' <<<"${EEZ_EXTRA_FOLLOWERS:-[]}")"
export EEZ_EXTRA_FOLLOWERS
[[ "$SCENARIO" != recovery || "$EEZ_EXTRA_FOLLOWERS" != "[]" ]] \
    || { echo "the recovery scenario requires EEZ_EXTRA_FOLLOWERS" >&2; exit 1; }
[[ "$SCENARIO" != composer || -n "${EEZ_EXTRA_COMPOSER_IMAGE:-}" ]] \
    || { echo "the composer scenario requires EEZ_EXTRA_COMPOSER_IMAGE" >&2; exit 1; }
[[ -z "${EEZ_EXTRA_COMPOSER_IMAGE:-}" || "$EEZ_EXTRA_COMPOSER_IMAGE" =~ ^[A-Za-z0-9][A-Za-z0-9._/:@-]*$ ]] \
    || { echo "EEZ_EXTRA_COMPOSER_IMAGE must be one image reference" >&2; exit 1; }

timed_phase() (
    name="$1"; shift
    started=$SECONDS
    echo "==> phase $name started ($(date -u +%FT%TZ))"
    trap 'status=$?; elapsed=$((SECONDS - started));
        printf "{\"phase\":\"%s\",\"seconds\":%s,\"exit_code\":%s}\n" "$name" "$elapsed" "$status" >> "$RESULT_DIR/timings.jsonl";
        echo "==> phase $name finished: exit=$status elapsed=${elapsed}s"' EXIT
    "$@"
)

SIGNED_WINDOW_EVENT='eez.proof_signer.window_signed'
REMOTE_ATTESTATION_EVENT='eez.prover_client.attested'

capture_service_log() {
    local service="$1"
    # Kurtosis defaults to only 200 lines, losing the scenario that failed
    # earlier in a long suite. Keep full artifacts but bounded console tails.
    timeout 30s kurtosis service logs --all "$KURTOSIS_ENCLAVE" "$service" \
        >"$RESULT_DIR/$service.log" 2>&1
}

count_literal() {
    local needle="$1" file="$2"
    sed 's/\x1b\[[0-9;]*m//g' "$file" \
        | awk -v needle="$needle" 'index($0, needle) { count++ } END { print count + 0 }'
}

refresh_proof_counts() {
    if [[ -f "$RESULT_DIR/eez-proof-signer.log" ]]; then
        signed_window_count="$(count_literal "$SIGNED_WINDOW_EVENT" "$RESULT_DIR/eez-proof-signer.log")"
    fi
    if [[ -f "$RESULT_DIR/eez-node.log" ]]; then
        remote_attestation_count="$(count_literal "$REMOTE_ATTESTATION_EVENT" "$RESULT_DIR/eez-node.log")"
    fi
}

write_result() {
    local result="$1" exit_code="$2"
    jq -n \
        --arg result "$result" \
        --arg candidate_image "$EEZ_NODE_IMAGE" \
        --arg root_commit "$ROOT_COMMIT" \
        --arg protocol_commit "$PROTOCOL_COMMIT" \
        --arg node_image "$EEZ_NODE_IMAGE" \
        --arg signer_image "$EEZ_PROOF_SIGNER_IMAGE" \
        --arg deploy_image "$EEZ_DEPLOY_IMAGE" \
        --arg scenario "$SCENARIO" \
        --argjson exit_code "$exit_code" \
        --argjson signed_windows "$signed_window_count" \
        --argjson remote_attestations "$remote_attestation_count" \
        '{
            result: $result,
            exit_code: $exit_code,
            candidate_image: $candidate_image,
            commits: {
                root: $root_commit,
                protocol: $protocol_commit
            },
            images: {
                node: $node_image,
                proof_signer: $signer_image,
                deploy: $deploy_image
            },
            proof_flow: {
                signed_windows: $signed_windows,
                remote_attestations: $remote_attestations
            }
        } + (if $scenario == "all" then {} else {scenario: $scenario} end)
          + if $result == "pass" and $scenario == "all" then {
            modes: ["inbound", "outbound", "mixed", "mixed-pure"],
            cross_chain_convergence: "pass",
            state_chaining: "pass",
            l1_l2_root_divergence: 0,
            safe_head_convergence: "pass"
        } else {} end' >"$RESULT_DIR/result.json"
}

verify_real_proof_path() {
    local signer_log="$RESULT_DIR/eez-proof-signer.log"

    refresh_proof_counts
    (( signed_window_count > 0 )) || {
        echo "no successfully signed window found in the proof-signer log" >&2
        return 1
    }
    (( remote_attestation_count > 0 )) || {
        echo "no accepted remote attestation found in the node log" >&2
        return 1
    }

    local failure
    for failure in \
        'Prove request rejected while reading window' \
        'request pipeline rejected' \
        'request pipeline invariant failed' \
        'request pipeline worker failed' \
        'public-input hash signing failed'
    do
        if grep -Fq "$failure" "$signer_log"; then
            echo "proof-signer log contains failure: $failure" >&2
            return 1
        fi
    done
}

cleanup() {
    local status=$?
    trap - EXIT
    # Job control gives each owned preparation job its own process group.
    # Stop descendants too (not only Forge's shell) before releasing the lock
    # or tearing down the enclave. Compiler cache outputs are disposable.
    for pid in "${preparation_pids[@]}"; do
        kill -KILL -- "-$pid" 2>/dev/null || true
        wait "$pid" 2>/dev/null || true
    done
    # Successful proof-path assertions already consumed the two required logs.
    # Fetch the full diagnostic set only on failure, before removing the enclave.
    if (( status == 0 )) && [[ ! -f "$RESULT_DIR/result.json" ]]; then
        status=1
        echo "CI completed without producing a result" >&2
    fi
    if (( status != 0 )); then
        kurtosis enclave inspect "$KURTOSIS_ENCLAVE" >"$RESULT_DIR/enclave.txt" 2>&1 || true
        # A valid relay bid need not reach the proposer. Retain both beacon
        # clients, the validator and MEV-Boost to distinguish proposer fallback
        # or missing header requests from Composer/builder submission failures.
        for service in eez-node eez-proof-signer "$KURTOSIS_BUILDER_SERVICE" \
            el-1-reth-lighthouse cl-1-lighthouse-reth cl-2-lighthouse-reth-builder \
            vc-1-reth-lighthouse mev-boost-1-lighthouse-reth \
            mev-relay-api mev-relay-housekeeper $(jq -r '.[].name | ., . + "-late"' <<<"$EEZ_EXTRA_FOLLOWERS"); do
            capture_service_log "$service" || true
        done
        refresh_proof_counts
        write_result fail "$status" || true
        # Artifact uploads can fail independently (for example account quota).
        # Keep the PBS path in the job log too, so missing settlement can still
        # be traced from submission through relay and proposer fallback.
        for service in eez-node eez-proof-signer "$KURTOSIS_BUILDER_SERVICE" \
            cl-1-lighthouse-reth cl-2-lighthouse-reth-builder \
            vc-1-reth-lighthouse mev-boost-1-lighthouse-reth \
            mev-relay-api mev-relay-housekeeper; do
            echo "==> $service log tail (failure diagnostics)" >&2
            tail -n 200 "$RESULT_DIR/$service.log" >&2 || true
        done
        tail -n 80 "$RESULT_DIR/protocol-build.log" >&2 || true
        tail -n 80 "$RESULT_DIR/integration-build.log" >&2 || true
    fi
    bash "$HERE/stop.sh" || true
    exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
: > "$RESULT_DIR/timings.jsonl"
sed \
    -e "s|^[[:space:]]*eez_node_image:.*|  eez_node_image: $EEZ_NODE_IMAGE|" \
    -e "s|^[[:space:]]*proof_signer_image:.*|  proof_signer_image: $EEZ_PROOF_SIGNER_IMAGE|" \
    -e "s|^[[:space:]]*deploy_image:.*|  deploy_image: $EEZ_DEPLOY_IMAGE|" \
    -e "s|^[[:space:]]*enable_explorers:.*|  enable_explorers: false|" \
    -e "s|^[[:space:]]*enable_ui:.*|  enable_ui: false|" \
    -e "s|^[[:space:]]*enable_demo_apps:.*|  enable_demo_apps: false|" \
    "$ARGS_TEMPLATE" \
    | awk '{ print } /^eez:/ && ENVIRON["EEZ_EXTRA_FOLLOWERS"] != "[]" { print "  extra_followers: " ENVIRON["EEZ_EXTRA_FOLLOWERS"] }' >"$KURTOSIS_ARGS_FILE"

prepare_network() {
timed_phase network-start bash "$HERE/start.sh" "$KURTOSIS_ARGS_FILE"
readiness_started=$SECONDS

# Wait until the canonical L1 and candidate L2 RPCs answer.
# shellcheck disable=SC1091
source "$HERE/ports.sh" >/dev/null
l1="$EEZ_DEVNET_L1_RPC"
l2="$EEZ_DEVNET_L2_RPC"

deadline=$((SECONDS + ${EEZ_CI_READY_TIMEOUT_SECS:-900}))
while (( SECONDS < deadline )); do
    if [[ -n "$l1" && -n "$l2" ]] \
        && cast block-number --rpc-url "$l1" >/dev/null 2>&1 \
        && cast block-number --rpc-url "$l2" >/dev/null 2>&1; then
        break
    fi
    sleep 5
done
(( SECONDS < deadline )) || {
    echo "CI network did not become RPC-ready (l1=$l1, l2=$l2)" >&2
    exit 1
}

L2="$l2" bash "$HERE/scripts/verify-eezl2-deployment.sh"

# The relay housekeeper can take its first validator snapshot before the
# beacon clients submit their registrations. In that race it keeps serving an
# empty proposer-duty set and the builder silently drops otherwise-valid
# bundles. Wait for the relay API to persist registrations, then refresh the
# stateless housekeeper so it rebuilds proposer duties from that database state.
# Read all startup logs: the finalized-genesis wait can outlast the default
# 200-line tail, even though registration has already succeeded.
relay_deadline=$((SECONDS + ${EEZ_CI_RELAY_TIMEOUT_SECS:-180}))
while (( SECONDS < relay_deadline )); do
    relay_logs="$(timeout 10s kurtosis service logs --all "$KURTOSIS_ENCLAVE" mev-relay-api 2>/dev/null || true)"
    if grep -qE 'validator registrations call processed.*numRegistrations(New)?=[1-9][0-9]*' <<<"$relay_logs"; then
        break
    fi
    sleep 5
done
(( SECONDS < relay_deadline )) || {
    echo "relay API did not receive validator registrations before timeout" >&2
    exit 1
}

echo "==> refreshing relay housekeeper after validator registration"
kurtosis service stop "$KURTOSIS_ENCLAVE" mev-relay-housekeeper
kurtosis service start "$KURTOSIS_ENCLAVE" mev-relay-housekeeper

builder_deadline=$((SECONDS + ${EEZ_CI_BUILDER_TIMEOUT_SECS:-90}))
while (( SECONDS < builder_deadline )); do
    builder_logs="$(timeout 10s kurtosis service logs --all "$KURTOSIS_ENCLAVE" "$KURTOSIS_BUILDER_SERVICE" 2>/dev/null || true)"
    builder_logs="$(sed 's/\x1b\[[0-9;]*m//g' <<<"$builder_logs")"
    if grep -qE 'Updated validator registrations.*len=[1-9][0-9]*' <<<"$builder_logs"; then
        break
    fi
    sleep 5
done
(( SECONDS < builder_deadline )) || {
    echo "builder did not load validator registrations before timeout" >&2
    exit 1
}

# Canonical replay proves readiness; an observer receipt alone does not.
while (( SECONDS < deadline )); do
    node_logs="$(timeout 10s kurtosis service logs --all "$KURTOSIS_ENCLAVE" eez-node 2>/dev/null || true)"
    if grep -Fq '"event_name":"eez.deriver.safe.advanced"' <<<"$node_logs"; then
        break
    fi
    sleep 5
done
(( SECONDS < deadline )) || {
    echo "no canonical settlement observed before the readiness timeout" >&2
    exit 1
}
echo "==> network ready: canonical settlement observed"
printf '{"phase":"settlement-readiness","seconds":%s,"exit_code":0}\n' \
    "$((SECONDS - readiness_started))" >> "$RESULT_DIR/timings.jsonl"

if runs waves; then
    echo "==> running native cross-chain wave suite"
    timed_phase waves-and-state-chaining bash "$HERE/scripts/verify-cross-chain-waves.sh"
fi
}

# Keep each phase in an owned process group so cancellation stops descendants.
run_preparation() {
    set -m
    timed_phase "$@" &
    preparation_pids=("$!")
    set +m
    local status=0
    wait "${preparation_pids[0]}" || status=$?
    (( status == 0 )) || return "$status"
    preparation_pids=()
}

# A hosted VM must run the PBS fixture within real slot deadlines. Complete
# cold Solidity compilation before chain activity; retain the pinned compiler,
# optimizer and metadata settings, and fail before startup if it cannot finish.
# Only the protocol scenarios use the eez-core-protocol build.
if runs protocol; then
    echo "==> building protocol fixtures before network startup; log: $RESULT_DIR/protocol-build.log"
    run_preparation protocol-build timeout --foreground --kill-after=5s 1200s \
        forge build --root "$REPO/eez-core-protocol" --threads "$FORGE_THREADS" \
        >"$RESULT_DIR/protocol-build.log" 2>&1
    tail -n 1 "$RESULT_DIR/protocol-build.log"
fi
# Wave deployments use a separate Foundry root/cache from the core scenarios.
run_preparation integration-build timeout --foreground --kill-after=5s 1200s \
    forge build --root "$REPO/contracts" --threads "$FORGE_THREADS" \
    >"$RESULT_DIR/integration-build.log" 2>&1
tail -n 1 "$RESULT_DIR/integration-build.log"
run_preparation network-checks prepare_network
flock -u "$preparation_lock"
exec {preparation_lock}>&-

if runs protocol; then
    echo "==> running eez-core-protocol network scenario suite"
    timed_phase protocol-suite bash "$HERE/scripts/run-protocol-e2e.sh"
    # A shard covers its part of the suite; the shards together cover all of it.
    jq -e --arg shard "${EEZ_PROTOCOL_SHARD:-}" '(.suite.complete == true or $shard != "") and
        .suite.excluded_from_all == [] and .skipped == []' "$RESULT_DIR/protocol-e2e/summary.json" >/dev/null || {
        echo "CI requires the complete pinned protocol suite with no exclusions or skips" >&2
        exit 1
    }
fi

capture_service_log eez-proof-signer
capture_service_log eez-node
verify_real_proof_path
if runs faults; then
    timed_phase fault-recovery bash "$HERE/scripts/verify-fault-recovery.sh"
fi
if [[ "$EEZ_EXTRA_FOLLOWERS" != "[]" ]]; then
    timed_phase extra-followers bash "$HERE/scripts/verify-extra-followers.sh" \
        "$(runs recovery && echo recovery || true)"
fi
# Last: it raises the manager threshold to 2 of 3.
if runs composer && [[ -n "${EEZ_EXTRA_COMPOSER_IMAGE:-}" ]]; then
    timed_phase extra-composer bash "$HERE/scripts/verify-extra-composer.sh"
fi
write_result pass 0

if [[ -n "${GITHUB_STEP_SUMMARY:-}" ]]; then
    {
        echo "### Kurtosis E2E result"
        echo
        echo "- Root commit: \`$ROOT_COMMIT\`"
        echo "- Protocol commit: \`$PROTOCOL_COMMIT\`"
        echo "- Node image: \`$EEZ_NODE_IMAGE\`"
        echo "- Proof-signer image: \`$EEZ_PROOF_SIGNER_IMAGE\`"
        echo "- Deploy image: \`$EEZ_DEPLOY_IMAGE\`"
        if [[ "$SCENARIO" != all ]]; then echo "- Scenario: $SCENARIO"; fi
        if runs waves; then
            jq -r 'select(.exit_code == 0 and (.phase == "state-chaining" or
                (.phase | startswith("cross-chain-wave-")))) | "- \(.phase): pass"' "$RESULT_DIR/timings.jsonl"
        fi
        if [[ -n "${EEZ_PROTOCOL_SHARD:-}" ]]; then
            echo "- Protocol shard $EEZ_PROTOCOL_SHARD: pass"
        elif runs protocol; then
            echo "- Complete pinned protocol network suite: pass"
        fi
        if runs faults; then echo "- Signer, relay and builder outages and clean node restart: pass"; fi
        jq -r '.[] | "- Extra follower \(.name) (\(.image)): matches eez-node"' <<<"$EEZ_EXTRA_FOLLOWERS"
        if runs recovery && [[ "$EEZ_EXTRA_FOLLOWERS" != "[]" ]]; then
            echo "- Extra followers after restart and fresh extra followers: match eez-node"
        fi
        if runs composer && [[ -n "${EEZ_EXTRA_COMPOSER_IMAGE:-}" ]]; then
            echo "- Extra composer \`$EEZ_EXTRA_COMPOSER_IMAGE\` with a mixed 2-of-3 quorum: pass"
        fi
        echo "- Signed windows observed: $signed_window_count"
        echo "- Remote attestations observed: $remote_attestation_count"
    } >>"$GITHUB_STEP_SUMMARY"
fi

echo "kurtosis e2e CI PASS"
