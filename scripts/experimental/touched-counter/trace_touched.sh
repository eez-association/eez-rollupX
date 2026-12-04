#!/usr/bin/env bash
# Traces the last N blocks (or a pinned range) of an Ethereum chain and counts,
# across all transactions, how often each account and storage slot was changed.
# Run with --help for details.
set -euo pipefail

usage() {
  local me="${0##*/}"
  cat <<EOF
Traces the last N blocks (or a pinned range) of an Ethereum chain and counts,
across all transactions, how often each account and storage slot was changed.

"Changed" = net change over the whole tx, from prestateTracer in diffMode:
  - slot:    final value != value before the tx. Reads (SLOAD) are ignored, and
             so are writes that end where they started (e.g. a mutex set and
             reset within the tx).
  - account: balance, nonce, code or storage differs after the tx (sender,
             coinbase fee, value recipients, contracts with changed slots...).
Counters count transactions (one per tx changing the address/slot).

Needs a node with the debug namespace (debug_traceBlockByNumber) and the state
of those blocks; a full node is enough for recent blocks.

Usage:
  ./$me --rpc-url <URL> [options]
  ETH_RPC_URL=<URL> ./$me [options]

Options:
  --rpc-url <URL>   Ethereum JSON-RPC URL with debug namespace (or ETH_RPC_URL)
  --blocks <N>      Number of blocks to trace (default: 10)
  --to-block <N>    End block number (default: latest)
  --out <dir>       Output directory (default: ./out-<toBlock>)
  --top <N>         Number of top entries to print (default: 20)
  --jobs <N>        Parallel RPC requests (default: 8)
  -h, --help        Show this help

Output (in --out):
  blocks/<n>.diff.json  raw prestateTracer diffMode result per block (cached across runs)
  addresses.tsv     count <TAB> address               (count desc)
  slots.tsv         count <TAB> address <TAB> slot    (count desc)
EOF
}

RPC_URL="${ETH_RPC_URL:-}"
NUM_BLOCKS=10
TO_BLOCK=""
OUT_DIR=""
TOP=20
JOBS=8

require_arg() {
  [[ $# -ge 2 ]] || { echo "missing value for $1" >&2; exit 1; }
}

is_pos_int() {
  [[ "$1" =~ ^[1-9][0-9]*$ ]]
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --rpc-url)  require_arg "$@"; RPC_URL="$2"; shift 2 ;;
    --blocks)   require_arg "$@"; NUM_BLOCKS="$2"; shift 2 ;;
    --to-block) require_arg "$@"; TO_BLOCK="$2"; shift 2 ;;
    --out)      require_arg "$@"; OUT_DIR="$2"; shift 2 ;;
    --top)      require_arg "$@"; TOP="$2"; shift 2 ;;
    --jobs)     require_arg "$@"; JOBS="$2"; shift 2 ;;
    -h|--help)  usage; exit 0 ;;
    *) echo "unknown argument: $1" >&2; exit 1 ;;
  esac
done

[[ -n "$RPC_URL" ]] || { echo "set --rpc-url or ETH_RPC_URL" >&2; exit 1; }
is_pos_int "$NUM_BLOCKS" || { echo "--blocks must be a positive integer" >&2; exit 1; }
is_pos_int "$TOP"        || { echo "--top must be a positive integer" >&2; exit 1; }
is_pos_int "$JOBS"       || { echo "--jobs must be a positive integer" >&2; exit 1; }
if [[ -n "$TO_BLOCK" && ! "$TO_BLOCK" =~ ^[0-9]+$ ]]; then
  echo "--to-block must be a non-negative integer" >&2; exit 1
fi

for bin in cast jq awk sort xargs seq column; do
  command -v "$bin" >/dev/null || { echo "missing dependency: $bin" >&2; exit 1; }
done

LATEST="${TO_BLOCK:-$(cast block-number --rpc-url "$RPC_URL")}"
FIRST=$(( LATEST - NUM_BLOCKS + 1 ))
(( FIRST < 0 )) && FIRST=0
ACTUAL_BLOCKS=$(( LATEST - FIRST + 1 ))

OUT_DIR="${OUT_DIR:-./out-$LATEST}"
mkdir -p "$OUT_DIR/blocks"

cleanup() { rm -f "$OUT_DIR"/blocks/*.tmp "$OUT_DIR"/blocks/*.err "$OUT_DIR"/*.tmp; }
trap cleanup EXIT
# A bare INT/TERM trap would resume the script after cleanup; exit instead.
trap 'exit 130' INT
trap 'exit 143' TERM

echo "Tracing blocks $FIRST..$LATEST ($ACTUAL_BLOCKS blocks, $JOBS jobs) -> $OUT_DIR"

# diffMode returns per tx {pre, post} with only the accounts/slots whose value
# differs after the tx (unchanged entries are dropped by the tracer). Code is
# dropped to keep responses small.
TRACER_CFG='{"tracer":"prestateTracer","tracerConfig":{"disableCode":true,"disableStorage":false,"diffMode":true}}'

# Fetches one block trace into the cache (retrying, and only caching a JSON
# array), then prints its tx / trace-error counts.
fetch_block() {
  local b="$1"
  local file="$OUT_DIR/blocks/$b.diff.json"
  local tmp="$file.tmp"
  local err="$file.err"

  if [[ ! -s "$file" ]]; then
    local hex attempt
    hex=$(printf '0x%x' "$b")
    for attempt in 1 2 3; do
      if cast rpc --rpc-url "$RPC_URL" --rpc-timeout 300 --raw \
        debug_traceBlockByNumber "[\"$hex\",$TRACER_CFG]" > "$tmp" 2> "$err" \
        && jq -e 'type == "array"' "$tmp" >/dev/null 2>&1; then
        mv "$tmp" "$file"
        rm -f "$err"
        break
      fi
      if (( attempt == 3 )); then
        # cast may report a JSON-RPC error on stdout with empty stderr.
        local msg
        msg=$(head -c 300 "$err" 2>/dev/null || true)
        [[ -n "$msg" ]] || msg=$(head -c 300 "$tmp" 2>/dev/null || true)
        echo "  block $b: failed after 3 attempts: $msg" >&2
        rm -f "$tmp" "$err"
        return 1
      fi
      rm -f "$tmp"
      sleep "$attempt"
    done
  fi

  local txs errs err_msg=""
  read -r txs errs < <(jq -r '[length, ([.[] | select(.error != null)] | length)] | @tsv' "$file")
  if (( errs > 0 )); then err_msg=", $errs trace errors"; fi
  printf "  block %s: %s txs%s\n" "$b" "$txs" "$err_msg"
}

export -f fetch_block
export OUT_DIR RPC_URL TRACER_CFG

if ! seq "$FIRST" "$LATEST" | xargs -P "$JOBS" -I {} bash -euo pipefail -c 'fetch_block "$@"' _ {}; then
  echo "some blocks failed to trace; rerun with the same --out to retry only the missing ones" >&2
  exit 1
fi

# Exact file list for this run, so stale cached blocks in a reused --out are ignored.
BLOCK_FILES=()
for (( b = FIRST; b <= LATEST; b++ )); do
  BLOCK_FILES+=("$OUT_DIR/blocks/$b.diff.json")
done

# Changed = union of pre and post keys: a slot changed to zero appears only in
# pre, a slot changed from zero may appear only in post. One line per
# (tx, address) and per (tx, address, slot); aggregated in one awk pass.
jq -r '
  .[] | (.result // {}) as $r
  | [($r.pre // {}), ($r.post // {})] | map(to_entries[])
  | group_by(.key | ascii_downcase)[]
  | (.[0].key | ascii_downcase) as $addr
  | "A\t\($addr)",
    ([.[] | (.value.storage // {}) | keys[] | ascii_downcase] | unique[]
     | "S\t\($addr)\t\(.)")
' "${BLOCK_FILES[@]}" | awk -F'\t' \
  -v addr_out="$OUT_DIR/addresses.tmp" \
  -v slot_out="$OUT_DIR/slots.tmp" '
  $1 == "A" { addr[$2]++ }
  $1 == "S" { slot[$2 "\t" $3]++ }
  END {
    for (a in addr) printf "%d\t%s\n", addr[a], a > addr_out
    for (s in slot) printf "%d\t%s\n", slot[s], s > slot_out
  }
'

touch "$OUT_DIR/addresses.tmp" "$OUT_DIR/slots.tmp"
LC_ALL=C sort -t$'\t' -k1,1nr -k2,2 "$OUT_DIR/addresses.tmp" > "$OUT_DIR/addresses.tsv"
LC_ALL=C sort -t$'\t' -k1,1nr -k2,2 -k3,3 "$OUT_DIR/slots.tmp" > "$OUT_DIR/slots.tsv"
rm -f "$OUT_DIR/addresses.tmp" "$OUT_DIR/slots.tmp"

total_txs=$(jq 'length' "${BLOCK_FILES[@]}" | awk '{s += $1} END {print s + 0}')
uniq_addrs=$(wc -l < "$OUT_DIR/addresses.tsv" | tr -d ' ')
uniq_slots=$(wc -l < "$OUT_DIR/slots.tsv" | tr -d ' ')

print_top() {
  if [[ -s "$1" ]]; then head -n "$TOP" "$1" | column -t; else echo "  (none)"; fi
}

echo
echo "Transactions traced:   $total_txs"
echo "Changed addresses:     $uniq_addrs"
echo "Changed storage slots: $uniq_slots"
echo
echo "Top $TOP changed addresses (txs changing it):"
print_top "$OUT_DIR/addresses.tsv"
echo
echo "Top $TOP changed storage slots (txs changing it):"
print_top "$OUT_DIR/slots.tsv"
echo
echo "Full results: $OUT_DIR/addresses.tsv, $OUT_DIR/slots.tsv"
