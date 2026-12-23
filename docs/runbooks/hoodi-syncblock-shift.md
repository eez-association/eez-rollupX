# Hoodi SyncBlock Shift test rollup

Use branch `test/hoodi-syncblock-shift-reth-2.12.1` on an isolated Linux host. The L1 is
Hoodi (560048). The L2 is **926969**.
This Ethereum-only build rejects Gnosis and Chiado, including private
`gnosis:` profiles. Use the original branch for those networks.

**Internal tests only.** The Composer keeps a 16,777,216 gas ceiling for its
L1 post. Signed Hoodi transactions can declare additional state gas. A valid
transaction can still wait if its whole group or declared limit does not fit.
Use the [Amsterdam gas policy](../configurable-settlement-policy.md#amsterdam-gas-planning)
when interpreting a capacity cut. A fee quote can underestimate actual cost.
Admission does not guarantee inclusion.

## Updating an existing Reth 2.12.1 shift deployment

For the gas update, upgrade the Composer and its RPC fronts together. Older
fronts and SDKs may reject larger Hoodi limits. The L2, contracts, signer and
follower rules are unchanged. Rollback restores the earlier estimates and limits.

To remove the startup wait, build the updated node image from step 1 and use
the matching Compose files. **Skip snapshot import and deployment. Do not
rerun `scripts/deploy.sh`.** Keep the registration, genesis, data directories,
builders and prover roster.

Remove `EEZ_STARTUP_RELAY_URL` and `EEZ_STARTUP_FOLLOWER_RPC_URL`. Rolling both
image and Compose files back restores the old requirements. Composer’s queue
is in memory. Pause submissions and record unsettled requests before restart.
Reconcile them against L1 before resubmitting.

## Fresh setup before spending Hoodi ETH

Use fresh keys and empty L2 storage. Never reuse the local prototype's genesis
or remap an existing rollup.

1. Check out the reviewed commit, initialize its pinned submodules and use the
   [repository toolchain](../../AGENTS.md#build-and-validate). Build both role
   images from this exact tree. The ordinary build includes the Hoodi profile.
   The Cargo midpoint feature is only needed for the private 1337 fixture.

   ```bash
   git submodule update --init --recursive eez-core-protocol
   git status --short
   rev=$(git rev-parse HEAD)
   docker build -f Dockerfile -t "eez-hoodi-node:$rev" .
   docker build -f Dockerfile.signer -t "eez-hoodi-signer:$rev" .
   cargo +1.100.0 build --locked -p eez-node --example genesis_block_hash --example genesis_state_root
   forge build --root contracts
   ```

   Use a clean PATH with this revision's genesis helpers or let the deploy
   script run them via Cargo. Record the source commit, image IDs and Core pin.
   Transfer the signer image privately to the prover hosts.

2. Follow the [Ethereum host prerequisites](ethereum-node.md#prerequisites).
   Bootstrap the execution client with [Reth v2.12.1](https://github.com/paradigmxyz/reth/releases/tag/v2.12.1)
   and the built-in `--chain hoodi --full`. Sync standalone Reth first, then
   stop it and confirm the process exited before starting the embedded client.
   Keep the generated `reth.toml` in the same datadir. Check the embedded
   client's `Pruner initialized` log for the intended history and receipt
   distances. A missing file can leave pruning disabled. Keep older databases
   separate. Do not downgrade a writable database or share it between processes.

   For a faster test bootstrap use [EthPandaOps](https://ethpandaops.io/data/snapshots/).
   Verify the selected block's [client version](https://snapshots.ethpandaops.io/hoodi/reth/4260000/_snapshot_web3_clientVersion.json)
   and [pruning profile](https://snapshots.ethpandaops.io/hoodi/reth/4260000/_snapshot_metadata.json).
   Block 4260000 is a v2.12.1 full snapshot. A newer snapshot needs the same
   checks. As an unprivileged user, extract only `db`, `static_files`, `rocksdb` and
   `blobstore` into a fresh `L1_SNAPSHOT_DIR`. Skip locks, symlinks, keys and
   configuration from the archive. Use your own JWT and network identity. Verify
   the restored block hash and state root against an independent RPC, then
   sync to the tip. This comparison still requires trusting the snapshot
   provider for unexamined state. An execution snapshot has no beacon history.
   The full preset keeps 10,064 blocks of receipts and state history. Keep a
   separate archive source for longer derivation gaps and check [recovery
   requirements](ethereum-node.md#recovery-with-a-pruned-l1) before relying on it.
   Use a [Gloas-capable Lighthouse](https://github.com/sigp/lighthouse/releases/tag/v8.4.0-rc.2)
   with full blob access. Confirm the post-fork ID `0x3ae0b2e6`, EL and CL
   synchronization, advancing finalized hashes matching an independent Hoodi
   endpoint, and retrieval of a recent blob. Stop here on disagreement, missing
   history or Engine errors. Do not copy a newer database into 2.11.

3. Start with a new copy of [the Ethereum environment](../../.env.ethereum.example).
   Apply the values below to `.env` and replace every mainnet endpoint.
   Remove the template's `EEZ_SETTLEMENT_START_AFTER_BLOCK=3`. The overlay fixes the start
   at block 2 plus 1250 ms for both roles. The deploy script selects finalized
   Hoodi, 12 s L1 slots, 2 s L2 blocks and history offset 5.

   ```dotenv
   COMPOSE_FILE=docker-compose.ethereum-node.yml:docker-compose.remote-provers.yml:docker-compose.hoodi-shift.yml
   EEZ_HOODI_SYNC_SHIFT=1
   EEZ_L1_NETWORK=hoodi
   EEZ_L1_CHAIN_ID=560048
   EEZ_SETTLEMENT_PURE_L2_MODE=always
   EEZ_SETTLEMENT_MAX_UNSETTLED_L2_BLOCKS=30
   EEZ_NODE_IMAGE=eez-hoodi-node:<commit>
   LIGHTHOUSE_IMAGE=sigp/lighthouse:v8.4.0-rc.2
   LH_CHECKPOINT_URL=https://checkpoint-sync.hoodi.ethpandaops.io
   EEZ_L1_POSTBATCH_PRIORITY_PERCENTILE=90
   EEZ_L1_POSTBATCH_MIN_PRIORITY_FEE=1000000000
   EEZ_L1_BUILDER_RPC_URL=https://rpc-hoodi.titanbuilder.xyz,https://builder-rpc-eu-hoodi.ultrasound.money,https://builder-hoodi.nflaig.dev/rpc,https://realtime-rpc.ethgas.com/hoodi/builder
   ```

   For busy Hoodi slots we recommend p90 and a 1 gwei floor. Budget for higher
   tips. Each builder receives the signed bundle and may still include an earlier
   submission. Use only trusted endpoints. ETHGas also offers `/hoodi-test/builder`.
   MigaLabs requires allowlisting. Acceptance does not guarantee inclusion.
   If any builder rejects refund fields, use [L1 fees without refunds](../configurable-settlement-policy.md#cross-chain-fee-configuration).

   The deploy script sources `.env` as Bash. Pin the node image and remove unused
   image placeholders, including the signer and deploy image lines. Run
   `bash -n .env` before preflight. Use Forge and Cast 1.11.0
   for preflight and deployment. Leave `EEZ_SCRIPT_KEY` unset. The script sets it
   internally for each Forge call. Confirm each builder accepts timestamp-pinned
   blob bundles. Set `EEZ_L1_RPC_URL` to the synchronized deployment EL.

   Supply a dedicated poster, deployment owner, unfunded bundle signer, fee
   recipient and treasury recipient. Set `EEZ_DEPLOY_ATTESTER_ADDRESS` to the
   first prover's public address. Remove `EEZ_PROOF_SIGNER_KEY` from Composer.
   Review fee caps and poster balance. Active traffic can still spend test ETH
   every slot. Keep RPC ports private, including debug and Engine APIs.
   Check the [posting and CPU settings](#posting-and-cpu-settings) before startup.

4. Run this non-broadcast check from the checkout root. It uses a fresh output
   path and does not create `deployments.env`. Confirm the genesis and profile
   hash. The final run samples a new finalized reference, so hashes may differ.

   ```bash
   set -eu
   preview=$(mktemp -d)
   EEZ_GENESIS_OUT="$preview/genesis.json" bash scripts/deploy.sh --preflight-only
   jq -e '.config.chainId == 926969 and (.config.rollupX |
     .l1Reference.chainId == 560048 and .blockIntervalSeconds == 2 and
     .syncIntervalBlocks == 6 and .historyUpdateOffset == 5)' "$preview/genesis.json"
   ```

## Posting and CPU settings

With only empty or history-only blocks, the 30-block trigger targets one post
per minute instead of every 12 seconds. Ordinary user activity with `always`
and eligible cross-chain work can each trigger the next opportunity. The +6
Sync and +12 L1 target stay fixed. Longer batches can take more time to prove
and leave more blocks subject to replay. Misses can extend the gap further.

Check each prover's `EEZ_PROOF_SIGNER_MAX_REQUEST_BLOCKS` before startup.
Allow 35 blocks (30 plus grid alignment) and six more per missed slot.
The [standalone example](../../.env.prover.example) allows 2048. A smaller
window can force split posts or delay live work. Keep
`EEZ_MAX_SPECULATIVE_DEPTH=0` (unbounded). A finite value must be at least
35 and can pause cross-chain preparation during a backlog.

Existing deployments can keep their [posting policy](../configurable-settlement-policy.md).
To switch, pause submissions and reconcile pending work as above. Raise any
undersized prover limits first, then set the trigger to 30 with `always` and
recreate Composer so it reads the new limits. To revert, restore 6 and
recreate Composer. Drain the backlog before lowering limits and recreate
Composer after any prover limit change. No new registration is needed.

Prefer dedicated prover hosts. On a shared Linux host, use
`lscpu -e=CPU,SOCKET,CORE` to choose disjoint CPU lists, keeping siblings of
each physical core together. Size the node set for both L1 clients
and leave spare CPUs for the OS.
Use comma-separated CPU IDs or ranges in each project's own `.env`.

- Append `:docker-compose.hoodi-cpus.yml` to the node's `COMPOSE_FILE` and set
  `EEZ_HOODI_CPUSET` for Composer, embedded Reth, follower and Lighthouse.
- Append `:docker-compose.prover-cpus.yml` to the standalone prover's
  `COMPOSE_FILE` and set `EEZ_PROVER_CPUSET` for that signer.

Compare both projects against the online CPUs before changing services.
An explicit `-f` overrides `COMPOSE_FILE`. Compose checks for missing lists
but accepts invalid IDs and overlap. Check each project separately.

```bash
docker compose config --format json | jq -e '.services | map_values(.cpuset // error("missing cpuset"))'
cat /sys/devices/system/cpu/online
```

After startup, check all three node services and the standalone signer with
`docker inspect --format '{{.Name}} {{.HostConfig.CpusetCpus}}' $(docker compose ps -aq)`.
An empty value means unpinned. Docker does not reserve these CPUs. Compare
proof completion, misses and +8/+10/+12 inclusion under the same load.
Before adding or removing overlays on a running stack, pause submissions and
reconcile pending work before recreating affected services.

## Register and start

Registration is irreversible. Obtain approval for the accounts, budget and
broadcast first. Use the same reviewed configuration and an unused output path.
Run `bash scripts/deploy.sh` once. Preserve `deployments.env`, genesis and the
profile. If any transaction fails, reconcile on-chain receipts before continuing.

Register additional provers and set the intended threshold using the
[quorum procedure](attestation-quorum.md). Provision matching genesis, bindings,
signer image, `EEZ_L1_CHAIN_CONFIG=hoodi` and per-member mTLS. Set
`EEZ_PROVERS` and `EEZ_PROVER_TLS_DIR` on the Composer. Wait for the synchronized
EL to include every registration. Stop the standalone EL and CL before handing
their datadirs and JWT to Compose. Only one writer may own each database.

```bash
docker compose config --quiet
docker compose up -d
docker compose ps
cast chain-id --rpc-url http://127.0.0.1:18645
cast chain-id --rpc-url http://127.0.0.1:18688
cast block safe --rpc-url http://127.0.0.1:18788 --field hash
```

Before sending traffic, verify that the embedded EL advances and agrees on
finalized hashes with an independent Hoodi endpoint. The standalone sync alone cannot qualify the embedded client. Stop on divergence or Engine errors.

Expect 560048 and 926969. Composer can select work without waiting for relay
delivery or follower progress. The follower has a separate volume and derives
safe blocks from L1 independently.

## Acceptance and recovery

Start with a small, approved L1→L2 deposit through the L1 front (18999).
Budget for the deposit and fees. Verify the actual L1 post and blob replay.
Compare the follower's advancing safe hash and state root with Composer at the
**same height**. Expect gaps between idle posts. Pause traffic if the follower
fails to replay a confirmed post or disagrees. Once the
deposit settles, test the reverse direction through the L2 front (18998).

Check a live Sync at +6 against the actual +12 L1 parent and timestamp.
Record +7/+9/+11 arrivals, inclusion at +8/+10/+12,
proof completion, misses, replay order and follower hashes and roots. Run the
counter workloads with fee quotes and strict checks. Report unobserved outcomes
separately. A responding RPC or an accepted bundle cannot prove inclusion.

The [private experiment](private-midpoint-devnet.md) describes admission,
charged reverts after resolution and restart limitations. Old binaries cannot
follow this genesis. Roll back only to a compatible build or stop the stack
with `docker compose stop` and retain evidence. Changing the +6/+12 schedule requires
a new registration. No live sync, bundle inclusion or settlement is certified
by the offline preflight.
