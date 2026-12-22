# Composer host layout

Every host that runs packaged Composers or provers (Chiado or Ethereum) uses this
layout: no git checkout, one verified release per commit, one directory per instance
(a prover is its own instance, e.g. `testnet-prover`; see [prover join](prover-join.md)).

```
~/eez/
├── releases/<sha>/      runtime files of one rollupX commit, never edited, plus RELEASE
├── <network>-prover/    a prover instance: same shape, prover-tls/ holds its server
│                        credentials (755, files 644 for the signer's UID 65532), data/ unused
└── <network>/           one Composer instance per network (devnet, testnet, hoodi, mainnet, ...)
    ├── release -> ../releases/<sha>      upgrade or rollback = repoint this link and recreate
    ├── every top-level entry of the release -> release/...  symlinks
    ├── .env               600   this Composer's settings and poster key; absolute data paths
    ├── deployments.env    644   copied from the network's record in deployments/
    ├── genesis/           755   genesis.json, genesis.profile.json (644)
    ├── prover-tls/        700   <host:port>/{ca.pem, cert.pem, key.pem 600}
    ├── records/           700   the operator's notes and evidence (handoff record, receipts, logs)
    └── data/              700   jwt.hex (600), <l1>-l1/, <l1>-lighthouse/, eez-l2/, posting-logs/
```

The images carry the binaries; a release holds only the files the fetch block lists
(Compose files, env examples, `configs/chiado/`, the prover proto and `deployments/`),
so one release serves every Chiado and Ethereum instance on a host.

Plain `docker compose` runs from the instance directory; `COMPOSE_FILE` and
`COMPOSE_PROJECT_NAME` in `.env` select the files and the project.

## Fetch a release

Get the commit and digests from [image selection](chiado-deployment.md#image-selection), then:

```bash
SHA='<full commit>'; NODE='<EEZ_NODE_IMAGE line value>'; SIGNER='<EEZ_PROOF_SIGNER_IMAGE value>'; DEPLOY='<EEZ_DEPLOY_IMAGE value>'
( set -euo pipefail; B="$HOME/eez/releases"; D="$B/$SHA"; mkdir -p "$B"
  [ ! -e "$D" ] || { echo "$D exists: verify it instead"; exit 1; }
  T=$(mktemp -d "$B/.fetch-XXXX"); trap 'rm -rf "$T"' EXIT
  git init -q "$T/git"; git -C "$T/git" remote add origin https://github.com/eez-association/eez-rollupX.git
  git -C "$T/git" sparse-checkout set --no-cone /docker-compose.chiado-node.yml /docker-compose.remote-provers.yml \
    /docker-compose.chiado-shared-prover.yml /configs/chiado/ /.env.chiado.example \
    /docker-compose.hoodi-shift.yml /docker-compose.hoodi-cpus.yml /docker-compose.prover-cpus.yml \
    /docker-compose.ethereum-node.yml /.env.ethereum.example /docker-compose.prover.yml /.env.prover.example \
    /crates/eez-control-rpc/proto/ /deployments/
  git -C "$T/git" fetch -q --depth 1 --filter=blob:none origin "$SHA"; git -C "$T/git" checkout -q FETCH_HEAD
  [ "$(git -C "$T/git" rev-parse HEAD)" = "$SHA" ]
  mkdir "$T/rel"; (cd "$T/git" && find . -path ./.git -prune -o \( -type f -o -type l \) -print0 | xargs -0 cp -P --parents -t "$T/rel")
  { echo "ROLLUPX_SHA=$SHA"; echo "EEZ_NODE_IMAGE=$NODE"; echo "EEZ_PROOF_SIGNER_IMAGE=$SIGNER"
    echo "EEZ_DEPLOY_IMAGE=$DEPLOY"; echo "FETCHED_AT=$(date -u +%FT%TZ)"; echo "# sha256 of bundled files"
    (cd "$T/rel" && find . -type f ! -name RELEASE -print0 | LC_ALL=C sort -z | xargs -0 sha256sum | sed 's/^/# /'
     find . -type l -printf '# link %p -> %l\n' | LC_ALL=C sort); } > "$T/rel/RELEASE"
  mv "$T/rel" "$D"; echo "fetched $D" )
```

## Verify a release (before first use and before each start)

```bash
SHA='<full commit>'
( set -euo pipefail; D="$HOME/eez/releases/$SHA"; cd "$D"
  grep -qx "ROLLUPX_SHA=$SHA" RELEASE || { echo "RELEASE is for another commit"; exit 1; }
  sed -n 's/^# \([0-9a-f]\{64\}  .*\)/\1/p' RELEASE | sha256sum --quiet -c - || { echo "release files changed"; exit 1; }
  n=$(find . -type f ! -name RELEASE | wc -l); [ "$n" -eq "$(grep -c '^# [0-9a-f]\{64\}  ' RELEASE)" ] \
    || { echo "unexpected files in the release"; exit 1; }
  [ "$(find . -type l -printf '# link %p -> %l\n' | LC_ALL=C sort)" = "$(grep '^# link ' RELEASE)" ] \
    || { echo "release links changed"; exit 1; }
  for i in node proof-signer deploy; do
    v=$(tr 'a-z-' 'A-Z_' <<<"$i"); ref=$(sed -n "s/^EEZ_${v}_IMAGE=//p" RELEASE)
    have=$(docker buildx imagetools inspect "${ref%@*}:$SHA" --format '{{.Manifest.Digest}}')
    [ "${ref#*@}" = "$have" ] || { echo "$i:$SHA now resolves to $have"; exit 1; }
  done; echo "release $SHA intact" )
```

A changed commit tag means CI rebuilt it: stop and ask the team which digest is right.

## Create an instance

```bash
SHA='<full commit>'; NET='<network name>'; N="$HOME/eez/$NET"
( set -euo pipefail; [ -d "$HOME/eez/releases/$SHA" ] || { echo "fetch the release first"; exit 1; }
  mkdir "$N" || { echo "$N exists: to upgrade it, see Upgrade or roll back"; exit 1; }
  mkdir -p "$N/genesis" "$N/prover-tls" "$N/records" "$N/data"; chmod 755 "$N/genesis"; chmod 700 "$N/prover-tls" "$N/records" "$N/data"
  ln -s "../releases/$SHA" "$N/release"
  for f in $(ls -A "$HOME/eez/releases/$SHA"); do ln -s "release/$f" "$N/$f"; done
  ls -l "$N" )
```

Keep notes and evidence in `records/`, nothing else. Then, from the instance directory:

1. Copy the network's record (`<l1>-<L2 chain id>`, e.g. `chiado-699169`) and check it
   with the `sha256sum -c` block in its README:
   `R=release/deployments/<record>; cp "$R/deployments.env" .; cp "$R"/genesis*.json genesis/`.
   If the release predates the record, copy the record's files from GitHub at the
   commit that added it (find it with `git log --diff-filter=A -- deployments/<record>`
   in any clone). Without a record, get the three
   files from the network team and set `EEZ_L2_GENESIS_PATH=genesis/genesis.json` and
   `EEZ_L2_GENESIS_PROFILE_PATH=genesis/genesis.profile.json`.
2. Create `.env` and keys ([existing-rollup §2](chiado-existing-rollup.md#2-install-files-and-configure-this-composer)),
   then set the image lines from `RELEASE` and absolute data paths inside `$N`:
   `L1_SNAPSHOT_DIR`, `L2_DATA_DIR`, `LIGHTHOUSE_DATA`, `POSTING_LOGS_DIR`, `JWT_FILE`,
   `FRESH_GENESIS` (`$N/genesis/genesis.json`), `EEZ_PROVER_TLS_DIR` (`$N/prover-tls`),
   and on Chiado `CHIADO_CONFIG_DIR` (`$N/configs/chiado`).
3. Continue with the network's runbook ([Chiado](chiado-existing-rollup.md),
   [Ethereum](ethereum-node.md)).

## Start and stop

Run from `$N` with a clean environment, so exported variables can't override `.env`:

```bash
dc(){ env -i HOME="$HOME" PATH="$HOME/.foundry/bin:/usr/local/bin:/usr/bin:/bin" docker compose "$@"; }
( set -euo pipefail; set +x; set -a; . ./.env; . ./deployments.env; set +a
  cmp -s "$FRESH_GENESIS" "$EEZ_L2_GENESIS_PATH" || { echo "FRESH_GENESIS differs from the registered genesis"; exit 1; }
  [ -d "$L1_SNAPSHOT_DIR" ] || { echo "missing $L1_SNAPSHOT_DIR"; exit 1; }
  for f in "$JWT_FILE" ${CHIADO_CONFIG_DIR:+"$CHIADO_CONFIG_DIR/bootstrap_nodes.yaml"}; do
    [ -f "$f" ] && [ -s "$f" ] || { echo "missing $f"; exit 1; }; done
  cfg=$(dc config --format json) || { echo "compose config failed"; exit 1; }
  svc=$(jq -r '.services|keys|join(" ")' <<<"$cfg")
  case "$svc" in "eez-follower eez-node lighthouse"|"eez-node lighthouse"|"eez-node eez-proof-signer lighthouse") ;; *) echo "unexpected services: $svc"; exit 1;; esac
  jq '.services|map_values({image, mounts: [.volumes[]?|"\(.source) -> \(.target)"]})' <<<"$cfg" )
```

Check the printed images are the pinned digests and every mount source is inside the
instance. Then `dc up -d` and verify per the network
([Chiado §3](chiado-existing-rollup.md#3-start-catch-up-and-verify),
[Ethereum checks](ethereum-node.md#checks)). Stop the node with `dc stop -t 600 eez-node`,
the stack with `dc down` (data stays).

## Upgrade or roll back

1. Copy `.env` to `records/env.<old sha>` (mode 600) before changing anything.
2. Fetch and verify the new release; `diff` the old and new `.env.*.example` of your network
   and apply new or renamed settings; read the release's runbook notes, in particular
   database schema changes (e.g. the [Lighthouse upgrade](chiado-deployment.md#lighthouse-upgrades-and-checkpoint-boundary-pruning)).
   If a schema changes, stop the stack and back up the affected `data/` directories
   ([coordinated recovery](chiado-deployment.md#coordinated-recovery-procedure)).
3. Set the image lines from the new `RELEASE`, `ln -sfn ../releases/<new> release`,
   recreate the instance's links for any new top-level entry, and recreate the changed
   services with `dc up -d --force-recreate --no-deps <services>` (a plain `restart` keeps
   the old image and env; a node-only change leaves a shared signer running).
4. To roll back, restore `records/env.<old sha>` as `.env` and the old `release` link
   together, then recreate as in step 3. This is safe only when no database schema
   changed; otherwise also restore the step 2 backups, then catch up. Roll back only to
   a release compatible with the deployed profile and every settlement made since;
   restoring a database cannot undo L1 settlements. Keep old release directories until
   nothing points at them.
