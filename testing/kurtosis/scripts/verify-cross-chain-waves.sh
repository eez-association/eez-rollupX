#!/usr/bin/env bash
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
RESULT_DIR="${EEZ_CI_RESULT_DIR:?set EEZ_CI_RESULT_DIR}"
mkdir -p "$RESULT_DIR/checks"

run_check() (
    local name="$1"
    shift
    started=$SECONDS
    echo "==> check $name started ($(date -u +%FT%TZ))"
    trap 'status=$?; elapsed=$((SECONDS - started));
        printf "{\"phase\":\"%s\",\"seconds\":%s,\"exit_code\":%s}\n" "$name" "$elapsed" "$status" >> "$RESULT_DIR/timings.jsonl";
        echo "==> check $name finished: exit=$status elapsed=${elapsed}s"' EXIT
    "$@" 2>&1 | tee "$RESULT_DIR/checks/$name.log"
)

# EEZ_WAVE_CHECKS selects a part of the suite. The default runs every check.
selected() { [[ " ${EEZ_WAVE_CHECKS:-inbound outbound mixed mixed-pure state-chaining} " == *" $1 "* ]]; }

for mode in inbound outbound mixed; do
    selected "$mode" || continue
    run_check "cross-chain-wave-$mode" \
        env EEZ_WAVE_MODE="$mode" EEZ_WAVE_COUNT=1 EEZ_INCLUDE_REVERTS=1 \
        bash "$HERE/cross-chain-wave.sh"
done

if selected mixed-pure; then
    run_check "cross-chain-wave-mixed-pure" \
        env EEZ_WAVE_MODE=mixed-pure \
            EEZ_WAVE_COUNT="${EEZ_MIXED_PURE_WAVE_COUNT:-3}" \
        bash "$HERE/cross-chain-wave.sh"
fi

if selected state-chaining; then
    run_check "state-chaining" bash "$HERE/verify-state-chaining.sh"
fi
