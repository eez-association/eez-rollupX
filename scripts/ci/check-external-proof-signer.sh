#!/usr/bin/env bash
# Fail unless an external proof signer started and the logs of all external
# proof signers together have a signed window event. Some tests expect no
# signature (l1_identity::startup_matrix), so one log without the event does
# not fail. An event counts only in the layout of testing/kurtosis/README.md
# ("Replace the proof signer"), the rule of ProofSignerHandle::streaming_attestations:
# {"fields":{"event_name":"eez.proof_signer.window_signed","rpc_version":2,...}}.
set -euo pipefail
logs="${1:?native test log directory}"
started=0
signed=0
for log in "$logs"/*.log; do
    grep -qF "external proof signer: image" "$log" 2>/dev/null || continue
    started=$((started + 1))
    count="$(jq -nR '[inputs | fromjson? | objects | .fields | objects
        | select(.event_name == "eez.proof_signer.window_signed"
            and (.rpc_version == 2 or .rpc_version == "2"))] | length' "$log")"
    echo "$log: external proof signer signed $count windows"
    signed=$((signed + count))
done
(( started )) || { echo "no external proof signer started in $logs" >&2; exit 1; }
(( signed )) || { echo "no external proof signer signed a window in $logs" >&2; exit 1; }
