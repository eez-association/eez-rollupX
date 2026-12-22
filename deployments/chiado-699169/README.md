# Chiado L2 testnet (chain 699169)

| Field | Value |
| --- | --- |
| Status | Running; new Composers join with the [eez-composer-deploy skill](../../.agents/skills/eez-composer-deploy/SKILL.md) |
| L1 | Gnosis Chiado (chain 10200) |
| L2 chain ID | 699169 |
| Rollup ID | 2 |
| EEZ registry (proxy) | `0x6258189d3a04eb31a196a8931077dfe001a9f6fd`, deploy block 23731528 |
| Rollup registered | L1 block 23731532 (first block where `rollups(id)` returns the manager) |
| Rollup manager (proxy) | `0xf321dbb2e5ad31d3154da951a0257a38a7867ba7` |
| Proof system (ECDSA) | `0x1fb73b0954026b91d9771a378ccd6b0c71100d4c` |
| Genesis block hash | `0x283b471b65276c23867b5351fe1973fc9438310d865b6f833d1cd6666478ccb0` |
| Genesis state root | `0x2e09b0500a7fc5d147f7a4ec7f3fa8b447cb89b131585689f8625e0556fab321` |

## Check

Check copied files from the directory that holds them:

```bash
sha256sum -c <<'EOF'
a13b372869cd205ada78b763409584a38cc22d18bf085da1fdbb2a69271fd263  genesis.json
c5f192abaaa56cd97baee62c64b2c0cffe7896a2655f123c8774f5844c004331  genesis.profile.json
EOF
```

## Provenance

Copied on 2026-12-01 from the running deployment. The file's computed block hash
and state root (deploy image `eez-genesis-block-hash` / `eez-genesis-state-root`)
match block 0 on the network and the values above, and the registry's
`rollups(2)` returns the rollup manager above.

## Changes after genesis

None recorded.
