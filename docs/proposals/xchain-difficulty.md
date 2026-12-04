# Experimental cross-chain transaction difficulty

Status: experimental, opt-in (`EEZ_COMPOSER_XCHAIN_DIFFICULTY=1`). With the
flag unset, empty, `0` or `false`, quotes, admission, composition order and
the quote JSON are unchanged.

A cross-chain request is *difficult* when its L1 execution is hard to
precompute: the result simulated during composition may differ at inclusion.
The composer rates each quoted request, charges difficult requests a premium,
and composes them after easier requests. This is a native reimplementation of
the `trace_touched.sh` / `check_tx.sh` reference scripts; it uses no debug RPC.

## Configuration

| Variable | Default | Meaning |
| --- | --- | --- |
| `EEZ_COMPOSER_XCHAIN_DIFFICULTY` | off | `1`/`true` enables; `0`/`false`/empty/unset disable. |
| `EEZ_COMPOSER_XCHAIN_DIFFICULTY_WINDOW_BLOCKS` | 10 | Recent canonical L1 blocks in the warm window (1–256). |
| `EEZ_COMPOSER_XCHAIN_DIFFICULTY_WARM_MIN` | 3 | Window transactions that must change a slot to make it warm (≥ 1). |
| `EEZ_COMPOSER_XCHAIN_DIFFICULTY_FEE_PERCENT` | 110 | Required-payment multiplier for difficult requests (100–1000). |

Setting a tuning variable without the enable flag fails startup. The variables
are read once with the other composer settings; the compose files do not pass
them yet, so enabling the feature in a container needs an explicit environment
entry.

## Warm-slot window

The node subscribes to the embedded L1's canonical-state notifications. Each
committed block is replayed natively on its parent state through the
composer's L1 client, one transaction at a time; for every transaction the
slots whose final value differs from the value before that transaction are
counted once (reads and set-then-reset writes do not count). Pre-block system
calls (beacon root, history, Gnosis withdrawals) are not replayed; a
transaction that fails validation in the replay is counted as unreplayed and
reported in the window diagnostics.

The window keeps per-block counts for the last `WINDOW_BLOCKS` heights,
subtracting a block's counts when it leaves the window or is reorged out. A
reorg notification drops the reverted segment before the new blocks are
replayed. Notification bursts (L1 catch-up) are coalesced so that only blocks
that can remain in the window are executed. The window is in memory only: it is
empty after a restart and warms up over the next `WINDOW_BLOCKS` blocks.

## Assessment

Quotes (`eez_quoteFee`, `eez_debugQuoteFee`) and signed tariff admission
already run the request natively. While the feature is on, the quote worker
collects, for the L1 chain only:

* the net-changed slots of every L1 execution in the request: L1 target frames
  of an outbound request, the L1 source simulation of an inbound request, and
  L1 re-entry sessions;
* every PREVRANDAO (`0x44`), COINBASE (`0x41`) and GASLIMIT (`0x45`)
  execution, keyed by storage context and code address. Under DELEGATECALL the
  context is the delegating contract (for example a proxy), not its
  implementation. BLOCKHASH, NUMBER, TIMESTAMP, BASEFEE and BLOBBASEFEE are
  predictable and ignored.

Whitelisted contracts never make a request difficult: the EEZ registry, the
rollup manager, the postBatch target, every configured proof system, the
EIP-1967 implementation of each, and every registered CrossChainProxy
(`authorizedProxies(addr).isProxy` at the quote's L1 state, or registered by
the request itself). Implementations and proxies are read at the quote's pinned
L1 state; an unreadable value never whitelists.

The request is **difficult** when, outside the whitelist, it changes at least
one warm slot or executes one of the three opcodes. Its score is the number of
warm slots changed plus the number of distinct opcode sites; `0` is easy.

## Premium and admission

For a difficult request, every required amount of the quote's payment is
multiplied by `FEE_PERCENT / 100`, rounded up: `requiredL1`, `requiredL2Tip`,
`minimumL1` and `minimumL2Tip` (outbound), `requiredL1` and `minimumL1`
(inbound, before the refund gross-up). Subtotal, risk and profit remain the
measured components. Signed admission runs the same quote at the signed fees
and compares the signed tip against the scaled minimum, so a request that pays
its difficult quote is admitted and an unscaled payment is rejected with the
existing `l2_tip_underfunded` / `l1_tip_underfunded` errors.

Composition-time tariff checks of the cumulative candidate and the final
dispatch check do not apply the premium; they remain lower bounds of what
admission enforced.

## Response

When enabled and the request executes on L1, `estimate.difficulty` is added:

```json
{
  "tier": "difficult",
  "score": 2,
  "feePercent": 110,
  "reasons": {
    "warmSlots": 1,
    "hottestWarmSlotChanges": 31,
    "warmSlotSamples": [{"address": "0x…", "slot": "0x…", "windowChanges": 31}],
    "opcodes": [{"opcode": "PREVRANDAO", "context": "0x…", "code": "0x…", "count": 1}]
  },
  "changedSlots": 11,
  "whitelistedSlots": 2,
  "whitelistedOpcodeSites": 1,
  "observationTruncated": false,
  "window": {"warmMin": 3, "blocks": 10, "firstBlock": 100, "lastBlock": 109,
             "transactions": 1520, "unreplayedTransactions": 0}
}
```

`feePercent` is `100` for easy requests. Samples are limited to eight entries.

## Ordering

Signed admission records each source's score under its transaction hash (a
bounded in-memory table of 16,384 entries). Composition partitions sources into
the existing outbound and inbound phases and stable-sorts each phase by score,
most difficult last. A source inherits the highest score of its own chain's
lower nonces, so every `(sender, direction)` nonce chain keeps its order;
equal scores keep FIFO order. Selection, capacity cuts and FIFO-prefix repair
still use the original FIFO indices. Sources without a record (tariff not
enforced, record evicted, restart) order as easy.

## Limitations

* The window replays blocks without pre-block system calls; on Gnosis the
  replay uses the L1 simulation configuration rather than the full Gnosis
  block executor.
* The assessment is an upper bound: L1 executions of rejected frames are
  included.
* Difficulty is recorded only by signed tariff admission. Without an enforced
  tariff for the direction, ordering is unchanged.
* Reordering can change which of several interdependent sources from different
  senders succeeds in a slot; the existing simulation still decides.
* The opcode check does not test whether the result depends on the opcode
  value (the reference's proposed `blockOverrides` comparison).

## Compatibility

No wire format, storage, protocol or signer change. All state is in memory.
Mixed versions and rollback need no migration; disabling the flag restores the
previous behaviour at the next restart.
