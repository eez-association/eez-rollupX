# Deployed networks

Each directory records a running network by `<l1-network>-<l2ChainId>`. Its
`genesis.json` is the exact chain document the network's nodes use as
`--chain`, copied byte for byte from a running deployment and checked against
that network's block 0.

These files are history. A protocol pin bump or an in-place contract upgrade
never changes them: an upgrade replaces implementations behind proxies after
genesis, so block 0, its state root and its block hash stay fixed. The base
`genesis.json` and `genesis.dev.json` at the repository root are templates for
**new** deployments only.

Verify a recorded genesis:

```bash
# State root of the file; must equal block 0's stateRoot on the network.
cargo +1.100.0 run --quiet --locked --package eez-node --example genesis_state_root -- \
  "deployments/${NETWORK:?set the network directory}/genesis.json"
# Block 0 as served by the network.
cast rpc eth_getBlockByNumber 0x0 false --rpc-url "${L2_RPC:?set the L2 RPC URL}" | jq '{hash, stateRoot}'
```

A network that new Composers can join also records `deployments.env` (registry,
deploy block, rollup id, contracts and genesis commitments, as written by
`scripts/deploy.sh`, with the genesis paths relative to a
[Composer instance](../docs/runbooks/composer-host-layout.md)) and
`genesis.profile.json`. Composers copy these files instead of receiving them
from the network team. The prover roster is not recorded: it changes with the
network's operators.

| Record | Network | Status |
| --- | --- | --- |
| [`chiado-699169`](chiado-699169/README.md) | Chiado testnet, rollup 2 | Running, joinable |
| [`chiado-916969`](chiado-916969/README.md) | Chiado devnet, rollup 4 | Running, joinable |
| [`ethereum-696990`](ethereum-696990/README.md) | Ethereum mainnet (protocol `855fe06`) | Not joinable with this release: no registry until the rc2 upgrade |
| [`chiado-906969`](chiado-906969/README.md) | Chiado (protocol `855fe06`) | Retired |

Do not edit a recorded `genesis.json`. Record upgrades and other post-genesis
changes in the network's `README.md`.
