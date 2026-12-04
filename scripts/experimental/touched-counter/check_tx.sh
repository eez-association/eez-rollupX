#!/usr/bin/env bash
# Says whether a single tx (already mined, or one you want to send) is easy or
# difficult to land, and why. Run with --help for details.
set -euo pipefail

SCRIPT_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)

usage() {
  local me="${0##*/}"
  cat <<EOF
Says whether a single tx is EASY or DIFFICULT to land, and why.

DIFFICULT when, outside whitelisted contracts, the tx:
  - changes a "warm" storage slot: one whose value other txs changed in at
    least --warm-min txs of the recent window (net change per tx, as computed
    by trace_touched.sh; reads and set-then-reset writes don't count), or
  - executes PREVRANDAO, COINBASE or GASLIMIT (values the block's builder or
    proposer chooses; the list lives in opcode_tracer.js).
BLOCKHASH, NUMBER, TIMESTAMP, BASEFEE and BLOBBASEFEE are predictable when the
tx is composed, so they are not checked.

Whitelisted contracts (their opcodes and storage are ignored entirely):
  - every address in --whitelist (default: whitelist.txt next to this script)
  - EEZ and the rollup contract reported by the composer's eez_composerInfo
  - the EIP-1967 implementation of each of the above
  - CrossChainProxies registered in EEZ (authorizedProxies(addr).isProxy)

Usage:
  Mined tx:   ./$me --rpc-url <URL> --tx <hash>
  Unsent tx:  ./$me --rpc-url <URL> --from <addr> --to <addr> [--data 0x..] [--value <wei>] [--gas <n>]

Options:
  --rpc-url <URL>     L1 RPC with debug_trace* and JS tracers (or ETH_RPC_URL)
  --tx <hash>         Mined tx to analyse (traced in its original position)
  --from/--to <addr>  Unsent tx, simulated with debug_traceCall on --block
  --data <hex>        Calldata of the unsent tx (default: 0x)
  --value <wei>       Value of the unsent tx (decimal or 0x hex)
  --gas <n>           Gas limit of the unsent tx (default: node default)
  --block <n|latest>  State to simulate the unsent tx on (default: latest)
  --slots <file>      slots.tsv to compare against (default: run trace_touched.sh
                      on the --blocks blocks before the tx, or ending at --block)
  --blocks <N>        Window size for the default slots.tsv (default: 10)
  --warm-min <N>      Txs in the window that changed a slot to call it warm (default: 3)
  --whitelist <file>  Whitelist file (default: $SCRIPT_DIR/whitelist.txt)
  --composer <URL>    EEZ composer RPC for eez_composerInfo, or "none"
                      (default: https://rollupx.eez.dev/composer/l1)
  --eez <addr>        EEZ address for the proxy check (default: from the composer)
  -h, --help          Show this help

The node must still have the state of the traced blocks (this RPC keeps ~10k blocks).
EOF
}

RPC_URL="${ETH_RPC_URL:-}"
TX_HASH=""; FROM=""; TO=""; DATA="0x"; VALUE=""; GAS=""; BLOCK_TAG="latest"
SLOTS_FILE=""; NUM_BLOCKS=10; WARM_MIN=3
WHITELIST_FILE="$SCRIPT_DIR/whitelist.txt"
COMPOSER_URL="https://rollupx.eez.dev/composer/l1"
EEZ_ADDR=""

die() { echo "error: $*" >&2; exit 1; }
require_arg() { [[ $# -ge 2 ]] || die "missing value for $1"; }
is_pos_int() { [[ "$1" =~ ^[1-9][0-9]*$ ]]; }
is_addr() { [[ "$1" =~ ^0x[0-9a-fA-F]{40}$ ]]; }

while [[ $# -gt 0 ]]; do
  case "$1" in
    --rpc-url)   require_arg "$@"; RPC_URL="$2"; shift 2 ;;
    --tx)        require_arg "$@"; TX_HASH="$2"; shift 2 ;;
    --from)      require_arg "$@"; FROM="$2"; shift 2 ;;
    --to)        require_arg "$@"; TO="$2"; shift 2 ;;
    --data)      require_arg "$@"; DATA="$2"; shift 2 ;;
    --value)     require_arg "$@"; VALUE="$2"; shift 2 ;;
    --gas)       require_arg "$@"; GAS="$2"; shift 2 ;;
    --block)     require_arg "$@"; BLOCK_TAG="$2"; shift 2 ;;
    --slots)     require_arg "$@"; SLOTS_FILE="$2"; shift 2 ;;
    --blocks)    require_arg "$@"; NUM_BLOCKS="$2"; shift 2 ;;
    --warm-min)  require_arg "$@"; WARM_MIN="$2"; shift 2 ;;
    --whitelist) require_arg "$@"; WHITELIST_FILE="$2"; shift 2 ;;
    --composer)  require_arg "$@"; COMPOSER_URL="$2"; shift 2 ;;
    --eez)       require_arg "$@"; EEZ_ADDR="$2"; shift 2 ;;
    -h|--help)   usage; exit 0 ;;
    *) die "unknown argument: $1" ;;
  esac
done

[[ -n "$RPC_URL" ]] || die "set --rpc-url or ETH_RPC_URL"
if [[ -n "$TX_HASH" ]]; then
  [[ -z "$FROM$TO" ]] || die "use either --tx or --from/--to, not both"
  [[ "$TX_HASH" =~ ^0x[0-9a-fA-F]{64}$ ]] || die "--tx must be a 32-byte hex hash"
else
  is_addr "$FROM" && is_addr "$TO" || die "give --tx <hash>, or --from and --to addresses"
  [[ "$DATA" =~ ^0x([0-9a-fA-F]{2})*$ ]] || die "--data must be 0x-prefixed hex"
  [[ "$BLOCK_TAG" == latest || "$BLOCK_TAG" =~ ^[0-9]+$ ]] || die "--block must be a number or latest"
fi
is_pos_int "$NUM_BLOCKS" || die "--blocks must be a positive integer"
is_pos_int "$WARM_MIN" || die "--warm-min must be a positive integer"
[[ -z "$EEZ_ADDR" ]] || is_addr "$EEZ_ADDR" || die "--eez must be an address"
[[ -f "$WHITELIST_FILE" ]] || die "whitelist not found: $WHITELIST_FILE"
[[ -z "$SLOTS_FILE" || -f "$SLOTS_FILE" ]] || die "slots file not found: $SLOTS_FILE"
for bin in cast jq awk sort; do
  command -v "$bin" >/dev/null || die "missing dependency: $bin"
done

WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

rpc() { cast rpc --rpc-url "$RPC_URL" --rpc-timeout 300 --raw "$1" "$2"; }

# ---------------------------------------------------------------- whitelist
declare -A WL   # lowercase address -> label
add_wl() {
  local a="${1,,}"
  is_addr "$a" && [[ "$a" != 0x0000000000000000000000000000000000000000 ]] || return 0
  [[ -n "${WL[$a]:-}" ]] || WL[$a]="$2"
}

while read -r addr label; do
  [[ -n "$addr" ]] || continue
  is_addr "$addr" || die "bad whitelist entry: $addr"
  add_wl "$addr" "${label:-whitelisted}"
done < <(sed 's/#.*//' "$WHITELIST_FILE")

if [[ "$COMPOSER_URL" != none ]]; then
  if info=$(cast rpc --rpc-url "$COMPOSER_URL" eez_composerInfo 2>"$WORK/composer.err"); then
    reg=$(jq -r '.eezContracts.eezRegistryAddress // empty' <<<"$info")
    mgr=$(jq -r '.eezContracts.eezRollupManagerAddress // empty' <<<"$info")
    [[ -z "$reg" ]] || add_wl "$reg" "EEZ (composer)"
    [[ -z "$mgr" ]] || add_wl "$mgr" "Rollup contract (composer)"
    EEZ_ADDR="${EEZ_ADDR:-$reg}"
  else
    echo "warning: eez_composerInfo failed, using the whitelist file only: $(head -c 200 "$WORK/composer.err")" >&2
  fi
fi
EEZ_ADDR="${EEZ_ADDR,,}"

for a in "${!WL[@]}"; do
  impl=$(cast implementation --rpc-url "$RPC_URL" "$a" 2>/dev/null || true)
  add_wl "$impl" "implementation of ${WL[$a]}"
done

# ---------------------------------------------------------------- trace the tx
DIFF_CFG='{"tracer":"prestateTracer","tracerConfig":{"diffMode":true,"disableCode":true}}'
OPS_CFG=$(jq -nc --rawfile t "$SCRIPT_DIR/opcode_tracer.js" '{tracer: $t, timeout: "120s"}')

if [[ -n "$TX_HASH" ]]; then
  txjson=$(cast rpc --rpc-url "$RPC_URL" eth_getTransactionByHash "$TX_HASH")
  [[ "$txjson" != null ]] || die "tx not found: $TX_HASH"
  blk_hex=$(jq -r '.blockNumber // empty' <<<"$txjson")
  [[ -n "$blk_hex" ]] || die "tx is still pending; simulate it with --from/--to/--data instead"
  TX_BLOCK=$(( blk_hex ))
  status=$(cast rpc --rpc-url "$RPC_URL" eth_getTransactionReceipt "$TX_HASH" | jq -r '.status')
  [[ "$status" == 0x1 ]] && STATUS="success" || STATUS="reverted"
  SUBJECT="Tx $TX_HASH (block $TX_BLOCK, $STATUS)"
  METHOD=debug_traceTransaction
  diff_params=$(jq -nc --arg h "$TX_HASH" --argjson c "$DIFF_CFG" '[$h, $c]')
  ops_params=$(jq -nc --arg h "$TX_HASH" --argjson c "$OPS_CFG" '[$h, $c]')
  WINDOW_TO=$(( TX_BLOCK - 1 ))
else
  if [[ "$BLOCK_TAG" == latest ]]; then
    SIM_BLOCK=$(cast block-number --rpc-url "$RPC_URL")
  else
    SIM_BLOCK="$BLOCK_TAG"
  fi
  value_hex=""; gas_hex=""
  if [[ -n "$VALUE" ]]; then
    [[ "$VALUE" == 0x* ]] && value_hex="$VALUE" || value_hex=$(cast to-hex "$VALUE")
  fi
  if [[ -n "$GAS" ]]; then
    [[ "$GAS" == 0x* ]] && gas_hex="$GAS" || gas_hex=$(cast to-hex "$GAS")
  fi
  call=$(jq -nc --arg f "$FROM" --arg t "$TO" --arg d "$DATA" --arg v "$value_hex" --arg g "$gas_hex" \
    '{from: $f, to: $t, data: $d}
     + (if $v != "" then {value: $v} else {} end)
     + (if $g != "" then {gas: $g} else {} end)')
  blk=$(printf '0x%x' "$SIM_BLOCK")
  SUBJECT="Simulated call $FROM -> $TO on top of block $SIM_BLOCK"
  METHOD=debug_traceCall
  diff_params=$(jq -nc --argjson c "$call" --arg b "$blk" --argjson cfg "$DIFF_CFG" '[$c, $b, $cfg]')
  ops_params=$(jq -nc --argjson c "$call" --arg b "$blk" --argjson cfg "$OPS_CFG" '[$c, $b, $cfg]')
  WINDOW_TO="$SIM_BLOCK"
fi

rpc "$METHOD" "$diff_params" > "$WORK/diff.json" || die "$METHOD (prestateTracer) failed"
rpc "$METHOD" "$ops_params" > "$WORK/ops.json" || die "$METHOD (opcode tracer) failed"
EXEC_ERROR=$(jq -r '.error // empty' "$WORK/ops.json")

# address <TAB> slot, for every slot whose value differs after the tx
jq -r '
  [(.pre // {}), (.post // {})] | map(to_entries[])
  | group_by(.key | ascii_downcase)[]
  | (.[0].key | ascii_downcase) as $a
  | [.[] | (.value.storage // {}) | keys[] | ascii_downcase] | unique[]
  | "\($a)\t\(.)"
' "$WORK/diff.json" > "$WORK/tx_slots.tsv"

# op <TAB> context <TAB> code <TAB> count
jq -r '.hits[] | "\(.op)\t\(.context | ascii_downcase)\t\(.code | ascii_downcase)\t\(.count)"' \
  "$WORK/ops.json" | LC_ALL=C sort > "$WORK/tx_ops.tsv"

# CrossChainProxies are whitelisted: ask EEZ about every other address involved.
if [[ -n "$EEZ_ADDR" ]]; then
  while read -r a; do
    [[ -z "${WL[$a]:-}" ]] || continue
    is_proxy=$(cast call --rpc-url "$RPC_URL" "$EEZ_ADDR" \
      'authorizedProxies(address)(bool,address,uint64)' "$a" 2>/dev/null | head -n1 || true)
    [[ "$is_proxy" != true ]] || WL[$a]="CrossChainProxy"
  done < <({ cut -f1 "$WORK/tx_slots.tsv"; cut -f2 "$WORK/tx_ops.tsv"; } | sort -u)
fi

# ---------------------------------------------------------------- slot window
if [[ -z "$SLOTS_FILE" ]]; then
  WIN_DIR="$SCRIPT_DIR/out-$WINDOW_TO"
  if ! "$SCRIPT_DIR/trace_touched.sh" --rpc-url "$RPC_URL" --blocks "$NUM_BLOCKS" \
      --to-block "$WINDOW_TO" --out "$WIN_DIR" > "$WORK/window.log" 2>&1; then
    cat "$WORK/window.log" >&2
    die "could not build the slot window"
  fi
  SLOTS_FILE="$WIN_DIR/slots.tsv"
  win_txs=$(awk -F': *' '/^Transactions traced/ {print $2}' "$WORK/window.log")
  first=$(( WINDOW_TO - NUM_BLOCKS + 1 )); (( first < 0 )) && first=0
  WINDOW_DESC="blocks $first..$WINDOW_TO ($win_txs txs)"
else
  WINDOW_DESC="$SLOTS_FILE"
fi

# window count <TAB> address <TAB> slot, hottest first
awk -F'\t' -v OFS='\t' '
  NR == FNR { c[$2 FS $3] = $1; next }
  { k = $1 FS $2; print ((k in c) ? c[k] : 0), $1, $2 }
' "$SLOTS_FILE" "$WORK/tx_slots.tsv" | LC_ALL=C sort -t$'\t' -k1,1nr -k2,2 > "$WORK/joined.tsv"

# ---------------------------------------------------------------- report
REASONS=()
label_of() { [[ -n "${WL[$1]:-}" ]] && echo " [whitelisted: ${WL[$1]}]" || true; }

echo "$SUBJECT"
[[ -z "$EXEC_ERROR" ]] || echo "Execution error: $EXEC_ERROR (analysis covers the failed run)"
echo "Slot window: $WINDOW_DESC, warm = changed by >= $WARM_MIN txs"
echo

echo "Unpredictable opcodes (PREVRANDAO, COINBASE, GASLIMIT):"
if [[ ! -s "$WORK/tx_ops.tsv" ]]; then
  echo "  none"
else
  while IFS=$'\t' read -r op ctx code n; do
    where="in $ctx"
    [[ "$code" == "$ctx" ]] || where+=" (code $code)"
    if [[ -n "${WL[$ctx]:-}" ]]; then
      verdict="ok$(label_of "$ctx")"
    else
      verdict="DIFFICULT"
      REASONS+=("executes $op ($n×) in non-whitelisted $ctx")
    fi
    printf "  %-11s x%-4s %s -> %s\n" "$op" "$n" "$where" "$verdict"
  done < "$WORK/tx_ops.tsv"
fi
echo

total=$(wc -l < "$WORK/joined.tsv" | tr -d ' ')
echo "Changed storage slots ($total), with the number of window txs that changed each:"
warm=0; max_warm=0
if (( total == 0 )); then
  echo "  none"
else
  while IFS=$'\t' read -r n addr slot; do
    if [[ -n "${WL[$addr]:-}" ]]; then
      state="ignored$(label_of "$addr")"
    elif (( n >= WARM_MIN )); then
      state="WARM"
      warm=$(( warm + 1 ))
      if (( n > max_warm )); then max_warm=$n; fi
    elif (( n > 0 )); then
      state="cool"
    else
      state="cold"
    fi
    printf "  %5s  %s  %s  %s\n" "$n" "$addr" "$slot" "$state"
  done < "$WORK/joined.tsv"
fi
(( warm == 0 )) || REASONS+=("changes $warm warm storage slot(s), the hottest changed by $max_warm txs in the window")
echo

if (( ${#REASONS[@]} == 0 )); then
  echo "Verdict: EASY"
else
  echo "Verdict: DIFFICULT"
  for r in "${REASONS[@]}"; do echo "  - $r"; done
fi
