# Chiado L2 devnet (chain 916969)

| Field | Value |
| --- | --- |
| Status | Running; new Composers join with the [eez-composer-deploy skill](../../.agents/skills/eez-composer-deploy/SKILL.md) |
| L1 | Gnosis Chiado (chain 10200) |
| L2 chain ID | 916969 |
| Rollup ID | 4 |
| EEZ registry (proxy) | `0x3b1d212f8f352c2d9334733aa31cf7546f15c239`, deploy block 23731484 |
| Rollup registered | L1 block 23731484 (first block where `rollups(id)` returns the manager) |
| Rollup manager (proxy) | `0x2431b13661BEDb128cD2405A4644242A9225eE7d` |
| Proof system (ECDSA) | `0xd666246aedba76584181d451e179772f84a00d16` |
| Genesis block hash | `0xbb9e52d97581ec62134cdfd6a4c21330de6002557f66fb8bd49b3e2f800d80ae` |
| Genesis state root | `0x0b4679c7fa435b5f542d605212abb50165397164ae0aa43badf21e2fae7f8549` |

## Check

Check copied files from the directory that holds them:

```bash
sha256sum -c <<'EOF'
aa6be6d68a4d0f8f3173eb245058cd95a9efb498204a0559e59f286292ef4f7d  genesis.json
e873369844ce051cfcd52620c67d273f2fb2900986ef310b9d0ba734c677d40d  genesis.profile.json
EOF
```

## Provenance

Copied on 2026-12-01 from the running deployment. The file's computed block hash
and state root (deploy image `eez-genesis-block-hash` / `eez-genesis-state-root`)
match block 0 on the network and the values above, and the registry's
`rollups(4)` returns the rollup manager above.

## Changes after genesis

None recorded.
