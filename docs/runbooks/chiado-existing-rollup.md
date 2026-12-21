# Run a Composer for an existing Chiado rollup

Adds or replaces a Composer for a Chiado L2 created with this revision's
offline-history profile, on a [host layout](composer-host-layout.md) instance.
Run every command from the instance directory; stop on any failure. For remote
provers, complete the [remote prover setup](attestation-quorum.md#share-a-pool-of-remote-provers)
too. An unchanged installation only needs a [restart](chiado-deployment.md#restart-and-stop).

**Do not deploy or regenerate genesis.** The node derives settled L2 history from
L1 transactions and Beacon blobs, and starts sequencing and posting by itself
after catch-up. Networks on an earlier profile keep their original runtime; see
the [compatibility boundary](chiado-deployment.md#offline-v2-proving-and-fresh-network-boundary).

## 1. Inputs and state source

Host prerequisites: [shell, host and network](chiado-deployment.md#shell-host-and-network-prerequisites).
Each Composer needs its own poster, databases, Compose project, host ports and
container names (`EEZ_STACK_NAME`; see [port ownership](chiado-deployment.md#ports-and-service-ownership)).

| Input | Source |
| --- | --- |
| Deployment files | The network's record in [`deployments/`](../../deployments/README.md), copied as in [create an instance](composer-host-layout.md#create-an-instance); otherwise the original `deployments.env`, `genesis.json` and `genesis.profile.json` from the network team, unchanged except for the two genesis paths. |
| Release | Images and files of the commit the network runs ([image selection](chiado-deployment.md#image-selection)). |
| Signer | Remote provers: the roster and this Composer's client certificates. Local signer: the registered attester key, supplied privately. The system address is always `0xfffffffffffffffffffffffffffffffffffffffe`; it has no key. |
| Poster | A new `EEZ_L1_POSTER_KEY` funded with Chiado xDAI, used by no other Composer. |
| L2 state: backup | A consistent copy of a Composer's whole `L2_DATA_DIR` (chain data, witnesses, `eez-correlations`), taken with its writer stopped ([below](#copy-a-backup-from-a-running-composer)). The node checks the correlation tail against L1 and scans from that L1 block, inclusive. |
| L2 state: replay | No `data/eez-l2`; the node replays from the registry deploy block. Every settled batch's transactions, logs and blobs must still be available. |

Without a usable correlation index the node scans from the deploy block even with
L2 data present. Never erase a database to force replay; use separate storage.

Either way, the embedded L1 must serve every canonical header from the predecessor's
authenticated history endpoint through each required anchor, and every body and log
in the scan range,
and the Beacon source every batch's blobs (a checkpoint-synced Lighthouse has no
old blobs). A higher head does not prove coverage: snapshots prune differently
(see `[prune]` in `data/chiado-l1/reth.toml`). Before relying on a backup, check that
the L1 serves the logs and body of its last settlement and that the Beacon source
still has its blobs. Replay of an old rollup needs an archive L1 and a blob archive;
none is provided here. With a valid checkpoint, older history may be pruned; see
[pruned-L1 recovery](ethereum-node.md#recovery-with-a-pruned-l1).

## 2. Install files and configure this Composer

Create `.env` and the poster key without displaying it. The block keeps an existing
key, replaces only the `0xCHANGE_ME` placeholder and stops on anything else. Record
the printed address; funding and settlement checks use it. (On Ethereum use
`EX=.env.ethereum.example`, then run it again with `KEY=EEZ_L1_BUNDLE_SIGNING_KEY`;
never fund that key.)

```bash
EX=.env.chiado.example; KEY=EEZ_L1_POSTER_KEY
( set -euo pipefail; set +x; umask 077; E=.env
  [ -e "$E" ] || cp "$EX" "$E"; chmod 600 "$E"
  re="^[[:space:]]*(export[[:space:]]+)?$KEY="
  [ "$(grep -cE "$re" "$E" || true)" -le 1 ] || { echo "several $KEY lines: fix by hand"; exit 1; }
  cur=$(grep -E "$re" "$E" | sed -E "s/$re//; s/[[:space:]]+#.*$//" | tr -d "\"' " || true)
  if [[ $cur =~ ^0x[0-9a-fA-F]{64}$ ]]; then echo "$KEY already set: not replacing (use the address recorded when it was created)"; exit 0; fi
  [ -z "$cur" ] || [ "$cur" = 0xCHANGE_ME ] || { echo "$KEY has an unrecognised value: fix by hand"; exit 1; }
  w=$(cast wallet new --json); k=$(jq -r '.[0].private_key' <<<"$w"); a=$(jq -r '.[0].address' <<<"$w"); unset w
  [[ $k =~ ^0x[0-9a-fA-F]{64}$ && $a =~ ^0x[0-9a-fA-F]{40}$ ]] || { echo "wallet generation failed"; exit 1; }
  T=$(mktemp "$E.XXXXXX"); trap 'rm -f "$T"' EXIT
  grep -vE "$re" "$E" > "$T" || [ $? -eq 1 ]
  printf '%s=%s\n' "$KEY" "$k" >> "$T"; unset k
  mv "$T" "$E"; trap - EXIT; echo "new $KEY address: $a" )
```

Then set in `.env`:
- the image lines from `RELEASE` and the data paths, as in
  [create an instance](composer-host-layout.md#create-an-instance);
- a synchronized Chiado `EEZ_L1_RPC_URL`, used by the identity and funding checks;
- `EEZ_L2_FEE_RECIPIENT` (not derived from the poster) and the network's settlement
  settings, keeping any existing operator settings;
- remote provers: `COMPOSE_FILE` with `docker-compose.remote-provers.yml`, `EEZ_PROVERS`
  and `EEZ_PROVER_TLS_DIR` ([on each Composer host](attestation-quorum.md#on-each-composer-host));
- `EEZ_L1_BEACON_URL` only if local Lighthouse cannot serve the replay range: an archival
  Chiado Beacon API serving `/eth/v1/beacon/blobs/{slot}` for historical batches. The
  node itself always reads L1 from its embedded reth.

**L1 data.** Keep the L1 and Lighthouse databases and JWT of a restored installation.
Otherwise fill the unused `data/chiado-l1` from a consistent copy, or download the snapshot:

```bash
docker run --rm -v "$PWD/data/chiado-l1:/data" \
  ghcr.io/gnosischain/reth_gnosis:v2.0.0 \
  download --chain chiado --minimal --datadir /data
[ -e data/jwt.hex ] || ( umask 077; set -o noclobber; openssl rand -hex 32 > data/jwt.hex )
```

With remote provers the node reads the rollup's registration from its embedded L1
before syncing. If the L1 data's head is before the record's **rollup registered**
block (or a later prover change the network team names), it exits with
`invalid rollup registration` and never syncs
([#197](https://github.com/eez-association/eez-rollupX/issues/197)). Then start from a
consistent copy of another Composer's synced `chiado-l1` instead (that node stopped,
without its `discovery-secret` and `known-peers.json`).

Restore the L2 backup if you use one ([below](#copy-a-backup-from-a-running-composer)),
then run the [deployment identity checks](chiado-deployment.md#deployment-identity).
Keep genesis readable by the signer (UID 65532); do not set signer chain RPCs.

### Copy a backup from a running Composer

Stopping the source needs its operator's approval; the rollup keeps settling only
if another caught-up, funded Composer with a reachable quorum runs meanwhile. Work from the source host with SSH
to the new host, and restart the source whatever happens.

1. Identify the source node container (`docker ps`).
2. On the new host, check that `<data>/eez-l2` does not exist and
   `mkdir <data>/eez-l2.incoming`. If that exists, stop: another copy may be running.
3. Copy while the source runs, skipping node-identity files:

   ```bash
   NODE='<source node container>'; DEST='<user>@<new host>'; DATA='<new instance>/data'
   SRC=$(docker inspect -f '{{range .Mounts}}{{if eq .Destination "/l2"}}{{.Source}}{{end}}{{end}}' "$NODE")
   [[ -n "$SRC" && "$SRC" != / && -d "$SRC" && -n "$(ls -A "$SRC")" ]] || { echo "no usable /l2 mount for $NODE"; exit 1; }
   X=(--exclude=/discovery-secret --exclude=/known-peers.json --exclude=/jwt.hex --exclude=/invalid_block_hooks)
   rsync -a --delete "${X[@]}" "$SRC/" "$DEST:$DATA/eez-l2.incoming/"
   ```

4. Record the [settlement diagnostic](chiado-deployment.md#settlement-diagnostic)'s
   `l1BlockNumber`, `l1TransactionHash` and `l2Range` end; `canonicalL2` must be `true`.
5. Pause the source's ingress ([coordinated recovery](chiado-deployment.md#coordinated-recovery-procedure),
   step 1), then `docker stop -t 600 "$NODE"`. Clean stop: exit code 0
   (`docker inspect -f '{{.State.ExitCode}}' "$NODE"`), `Received SIGTERM`, and no ERROR
   or `embedded L1 graceful shutdown timed out` after it. Otherwise restart it and discard the copy.
6. Copy again with `--checksum`, then once more with `--checksum --dry-run --itemize-changes`:
   it must print nothing.
7. `docker start "$NODE"`; it must start without errors and settle again.
8. On the new host, only if 6 and 7 passed, with `.env` sourced:
   `mv -T --no-clobber <data>/eez-l2.incoming "$L2_DATA_DIR" && [ ! -e <data>/eez-l2.incoming ] && echo promoted`.
   No `promoted` means the target exists: stop and check. Otherwise delete the staging directory.

## 3. Start, catch up, and verify

Starting can spend the poster's funds once caught up. A replacement takes over only
after the old Composer stopped using its poster; an additional Composer keeps its own.

Run the [pre-start check and `dc up -d`](composer-host-layout.md#start-and-stop), then
follow `dc logs -f --tail=100 eez-node lighthouse`. Verify:

1. L1 and Beacon catch up ([health checks](chiado-deployment.md#health-checks)); a responding
   L2 RPC alone proves nothing.
2. With a backup: `boot seeded from the persistent L1/L2 correlation index`, with
   `l1_block` at or after the recorded `l1BlockNumber`, then `starting batch scan`. A scan
   from the deploy block means the backup tail was unusable: see [below](#if-catch-up-stalls).
   Then `spawning eez composer umbrella`: sequencing and posting are on.
3. [Settlement diagnostic](chiado-deployment.md#settlement-diagnostic): record the current
   commitment; it resolves with `canonicalL2=true` and an `l1TransactionHash`.
4. The commitment advances past the recorded one with a settlement **sent from this poster**
   (another Composer may win a batch; then check later ones), and the
   [blob diagnostic](chiado-deployment.md#blob-diagnostic--read-only) retrieves all its blobs:

```bash
poster_address='<poster address>'   # recorded when the key was created
read -r -p 'Settled L1 transaction hash: ' settlement_tx
cast tx "$settlement_tx" --rpc-url "http://127.0.0.1:${L1_HTTP_PORT:-18645}" --json | jq '{hash, from}'
```

`from` must equal `poster_address` (case-insensitive).

Pending requests are not in a backup: reconcile receipts and nonces before resubmitting
unsettled work. Never redeploy or reset state to make startup pass.

## If catch-up stalls

| Symptom | First action |
| --- | --- |
| `invalid rollup registration` at startup | The L1 data predates the rollup's registration: see §2, L1 data. |
| `L1 preflight never became ready` | Check chain ID, head and genesis-reference finality. |
| `L1 never became able to serve block` or `boot_catch_up.source_incomplete` | The embedded L1 lacks that history: recover or backfill its database. |
| Missing blobs, or an HTTP error naming an old slot | [Blob diagnostic](chiado-deployment.md#blob-diagnostic--read-only); set an `EEZ_L1_BEACON_URL` with that history. |
| `correlation.tail_rejected`, or replay from the deploy block despite a backup | The backup is inconsistent (or a reorg moved the anchor). Keep the files; take a new consistent copy. |
| Genesis/key mismatch or signer rejection | Recheck [deployment identity](chiado-deployment.md#deployment-identity); never replace keys or genesis. |
| Caught up but this poster never settles | Signer/node logs, poster funds and nonce, [settlement diagnostic](chiado-deployment.md#settlement-diagnostic). |

Afterwards use [restart/stop](chiado-deployment.md#restart-and-stop) and keep the
[handoff record](chiado-deployment.md#handoff-record).
