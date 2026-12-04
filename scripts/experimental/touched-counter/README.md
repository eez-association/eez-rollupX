# touched-counter

Two scripts that estimate how hard an Ethereum L1 transaction is to land, meaning
how likely its result is to change between simulation and inclusion.

| File | What it does |
|---|---|
| `trace_touched.sh` | Traces the last N blocks and counts, per account and per storage slot, how many txs changed it. |
| `check_tx.sh` | Takes one tx (mined, or not yet sent) and says EASY or DIFFICULT, and why. |
| `opcode_tracer.js` | JS tracer used by `check_tx.sh` to record block-dependent opcodes and the contract that ran them. |
| `whitelist.txt` | Contracts whose opcodes and storage are ignored (the EEZ deployment). |

## Requirements

- `cast` (Foundry), `jq`, `awk`, `sort`, `xargs`, `column`.
- An L1 RPC that serves `debug_traceBlockByNumber`, `debug_traceTransaction` and
  `debug_traceCall`, including JS tracers. `https://rollupx.eez.dev/rpc/l1` works.
- The node must still have the state of the blocks you trace. That RPC keeps
  about the last 10k blocks (~33 hours); older txs fail with
  "insufficient changesets".

## 1. Count changed slots: `trace_touched.sh`

```bash
./trace_touched.sh --rpc-url https://rollupx.eez.dev/rpc/l1            # last 10 blocks
./trace_touched.sh --rpc-url <URL> --blocks 20 --to-block 26556090 --out ./run1
```

For every tx it uses `prestateTracer` in diff mode, which reports only what is
different after the tx:

- A slot counts when its final value differs from its value before the tx. Reads
  (SLOAD) don't count, and neither do writes that end where they started (a
  mutex set and reset in the same tx).
- An address counts when its balance, nonce, code or storage changed. The block's
  fee recipient and every sender show up in almost every tx because of gas fees.

Counts are per tx: a tx changing a slot five times counts once.

Output in `--out` (default `./out-<lastBlock>`):

| File | Content |
|---|---|
| `blocks/<n>.diff.json` | Raw trace per block. Reused on later runs, so blocks are fetched once. |
| `addresses.tsv` | `count  address`, highest first |
| `slots.tsv` | `count  address  slot`, highest first |

Other options: `--top <N>` (rows printed, default 20), `--jobs <N>` (parallel
requests, default 8). `--help` lists everything.

## 2. Assess one tx: `check_tx.sh`

```bash
# already mined
./check_tx.sh --rpc-url https://rollupx.eez.dev/rpc/l1 --tx <hash>

# not sent yet (simulated with debug_traceCall on the latest block)
./check_tx.sh --rpc-url https://rollupx.eez.dev/rpc/l1 \
  --from <addr> --to <addr> --data 0x... [--value <wei>] [--gas <n>] [--block <n>]
```

The tx is **DIFFICULT** if, outside whitelisted contracts, it:

- **changes a warm slot**, one changed by at least `--warm-min` txs (default 3)
  in the recent window; or
- **executes PREVRANDAO, COINBASE or GASLIMIT**, values the block's builder or
  proposer chooses, so they can't be known when the tx is composed.

Otherwise it is **EASY**. BLOCKHASH, NUMBER, TIMESTAMP, BASEFEE and BLOBBASEFEE
are predictable when composing the tx (BASEFEE and BLOBBASEFEE follow from the
parent block), so they are not checked. The opcode list is `ops` at the top of
`opcode_tracer.js`.

The window is the `--blocks` blocks (default 10) just before the tx's block for a
mined tx, or ending at `--block` for an unsent one. The script builds it by running
`trace_touched.sh` into `out-<block>/` here, reusing cached blocks. Pass
`--slots <slots.tsv>` to compare against a window you built yourself.

### Whitelist

Whitelisted contracts are ignored for both checks. The list is built on every run from:

- `whitelist.txt` (`<address> <label>` per line, `#` for comments): the EEZ batch
  poster, EEZ, the rollup contract, the proof system and their implementations;
- EEZ and the rollup contract reported by the composer's `eez_composerInfo`
  (`--composer <URL>`, default `https://rollupx.eez.dev/composer/l1`), so a
  redeploy is picked up;
- the EIP-1967 implementation of every address above;
- CrossChainProxies, checked with `EEZ.authorizedProxies(addr)`.

An opcode is whitelisted when the contract it runs in (the storage context, so a
proxy rather than its implementation) is whitelisted. `--composer none` uses the
file only; `--eez <addr>` sets the EEZ address for the proxy check.

### Reading the report

```
Unpredictable opcodes (PREVRANDAO, COINBASE, GASLIMIT):
  COINBASE    x1    in 0x5ac3…5e7c (code 0x88a9…48e1) -> ok [whitelisted: Rollup contract (proxy)]
  PREVRANDAO  x1    in 0x1234…abcd -> DIFFICULT

Changed storage slots (11), with the number of window txs that changed each:
     31  0xe055…939f  0x00…00  WARM
      0  0x4b27…402c  0x6797…  ignored [whitelisted: EEZ (proxy)]
      0  0xa0b8…eb48  0x6b06…  cold

Verdict: DIFFICULT
  - changes 5 warm storage slot(s), the hottest changed by 31 txs in the window
```

- `in <address>`: the contract the opcode ran in; `(code <address>)` appears when the
  code came from another address (DELEGATECALL).
- Slot states: `WARM` (≥ `--warm-min`), `cool` (changed by fewer txs), `cold`
  (changed by none), `ignored` (whitelisted).
- `Execution error:` appears when the tx (or simulation) reverted; the analysis
  then covers the failed run.

## Known limitations

- A simulated tx runs on the latest state; a mined tx is replayed in its real position.
- Warm counts come from one short window. A slot that is quiet in those blocks
  but busy at other times will look cold.
- `trace_touched.sh` deletes every `*.tmp` file in the top level of `--out` on exit;
  don't point `--out` at a folder holding your own `.tmp` files.

## Future additions

- **Check whether block values actually change the result.** Today the script only
  reports that PREVRANDAO, COINBASE, etc. ran; it doesn't know if the outcome depends on
  them (for example, Uniswap v3 reads TIMESTAMP only for its price oracle, not for the
  swap amounts). Plan: simulate the tx twice with `debug_traceCall`, the second time
  with `blockOverrides` changing prevrandao, coinbase and gas limit, then
  compare return data and changed slots outside the whitelist. Each opcode would then
  be reported as "used, result does not depend on it" or "result depends on it".
  Works directly for unsent txs; for mined txs it is an approximation, because the
  simulation starts from the previous block's state without the earlier txs of the
  same block. First step: confirm the node accepts `blockOverrides`.
