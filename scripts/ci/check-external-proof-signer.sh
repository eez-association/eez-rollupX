#!/usr/bin/env bash
# Fail unless every external proof signer log has a signed prove.v2 window.
set -euo pipefail
logs="${1:?native test log directory}"

signed_window() {
    grep -F '"event_name":"eez.proof_signer.window_signed"' "$1" | grep -qF '"wire":"prove.v2"'
}

mapfile -t external < <(grep -lF "external proof signer: image" "$logs"/*.log || true)
(( ${#external[@]} > 0 )) || { echo "no external proof signer started in $logs" >&2; exit 1; }
for log in "${external[@]}"; do
    signed_window "$log" || { echo "external proof signer signed no prove.v2 window: $log" >&2; exit 1; }
    echo "$log: external proof signer signed a prove.v2 window"
done
