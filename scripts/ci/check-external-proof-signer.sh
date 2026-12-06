#!/usr/bin/env bash
# Fail unless every external proof signer log has a signed window event, as the
# contract in testing/kurtosis/README.md ("Replace the proof signer") requires.
set -euo pipefail
logs="${1:?native test log directory}"
found=0
for log in "$logs"/*.log; do
    grep -qF "external proof signer: image" "$log" 2>/dev/null || continue
    found=1
    grep -qF eez.proof_signer.window_signed "$log" \
        || { echo "external proof signer signed no window: $log" >&2; exit 1; }
    echo "$log: external proof signer signed a window"
done
(( found )) || { echo "no external proof signer started in $logs" >&2; exit 1; }
