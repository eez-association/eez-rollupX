# Run a prover for an existing rollup

Adds a Rust prover (`eez-proof-signer`) to an existing rollup's quorum, on Chiado or
Ethereum, on a [host layout](composer-host-layout.md) instance (e.g. `~/eez/<network>-prover`).
Run every command from the instance directory; stop on any failure. A new rollup's
first prover is set up with the [deployment](attestation-quorum.md#share-a-pool-of-remote-provers);
it starts like step 4 below.

Each prover has its own attester key, its own proof-system contract (fixed to that
attester) and its own vkey. The rollup manager's owner registers the proof system;
Composers then add the prover to their `EEZ_PROVERS` roster.

## Inputs

| From | Input |
| --- | --- |
| Repository | A joinable record in [`deployments/`](../../deployments/README.md) and the release the network runs (it must include `docker-compose.prover.yml`) |
| Network team | Registration by the manager owner (gate), the pool's proof window (`EEZ_PROOF_SIGNER_MAX_REQUEST_BLOCKS`), the CA for Composer client certificates, and each Composer's client fingerprint |
| Prover operator | The host, a public name or IP and port reachable by every Composer, the server certificate's issuer, and an L1 RPC for the checks |

## 1. Instance and attester key

Create the instance (e.g. `~/eez/devnet-prover`) and copy the record
([host layout](composer-host-layout.md#create-an-instance)), then `chmod 700 "$N"`: the
server key inside is readable by the signer's UID. Generate the attester key with the
wallet block of [existing-rollup §2](chiado-existing-rollup.md#2-install-files-and-configure-this-composer),
using `EX=.env.prover.example; KEY=EEZ_PROOF_SIGNER_KEY`. Set in `.env`:
`COMPOSE_PROJECT_NAME` and `EEZ_STACK_NAME` (the instance name), `EEZ_ATTESTER_ADDRESS`
(the printed address), the image line from `RELEASE`, `EEZ_L1_CHAIN_CONFIG`,
`EEZ_PROOF_SIGNER_ADDR`, `EEZ_PROOF_SIGNER_MAX_REQUEST_BLOCKS` (the same as the network's
other provers: a smaller window makes Composers split posts), and the absolute `FRESH_GENESIS` and `EEZ_PROOF_SIGNER_TLS_DIR`
(`$N/genesis/genesis.json`, `$N/prover-tls`). Send the attester address to the network team.

Open the listener port to any source (e.g. `ufw allow 50061/tcp comment 'eez prover'`):
the mTLS grants decide who is served. Restrict by source only when the set of Composer
hosts is fixed. Over non-interactive SSH, add `~/.foundry/bin` to `PATH` for `cast`.

## 2. Proof system, vkey and registration (network team)

The network team checks the RPC against the record, then deploys a proof system for the
attester with a Foundry keystore (prompts for its password; no key on the command line).
Run from a host-layout instance or release directory (`<record>` as in `deployments/`):

```bash
ATTESTER='<attester address>'; RPC='<L1 RPC>'; ACCOUNT='<keystore name>'; L1='<chiado|mainnet|hoodi|sepolia>'
REC='deployments/<record>'; DEPLOY=$(sed -n 's/^EEZ_DEPLOY_IMAGE=//p' RELEASE)
( set -euo pipefail; set -a; . "$REC/deployments.env"; set +a
  case "$L1" in chiado) CID=10200;; mainnet) CID=1;; hoodi) CID=560048;; sepolia) CID=11155111;; *) exit 1;; esac
  [ "$(cast chain-id --rpc-url "$RPC")" = "$CID" ] || { echo "RPC is not $L1"; exit 1; }
  M=$(cast call "$EEZ_REGISTRY_ADDRESS" 'rollups(uint64)(address,bytes32,uint256)' "$EEZ_ROLLUP_ID" --rpc-url "$RPC" | head -1)
  [ "${M,,}" = "${EEZ_ROLLUP_MANAGER_ADDRESS,,}" ] || { echo "the record does not match L1"; exit 1; }
  docker run --rm -it --platform linux/amd64 --network host -e ATTESTER="$ATTESTER" -e RPC="$RPC" -e ACCOUNT="$ACCOUNT" \
    -v "$HOME/.foundry/keystores:/root/.foundry/keystores:ro" "$DEPLOY" \
    'cd /repo/contracts && forge script script/DeployECDSAProofSystem.s.sol:DeployECDSAProofSystem --sig "run(address)" "$ATTESTER" --rpc-url "$RPC" --account "$ACCOUNT" --broadcast' )
```

The printed `ECDSA_PS` is this prover's `EEZ_PROOF_SYSTEM`. Both sides derive the vkey
independently and must get the same value (`P` is
the network-profile commitment of the genesis and L1 rules, not the genesis hash):

```bash
PS='<proof system>'; ATTESTER='<attester address>'; L1='<chiado|mainnet|hoodi|sepolia>'
REC='deployments/<record>'; DEPLOY=$(sed -n 's/^EEZ_DEPLOY_IMAGE=//p' RELEASE)
( set -euo pipefail; set -a; . "$REC/deployments.env"; set +a
  P=$(docker run --rm --platform linux/amd64 --mount "type=bind,src=$(realpath "$REC/genesis.json"),dst=/genesis.json,readonly" \
    "$DEPLOY" "eez-genesis-block-hash /genesis.json --network-profile $L1")
  grep -qiE '^0x[0-9a-f]{64}$' <<<"$P" || { echo "profile commitment failed"; exit 1; }
  D=$(cast keccak EEZ_ROLLUPX_VERIFICATION_KEY_V1)
  E=$(cast abi-encode 'f(bytes32,bytes32,address,address,address)' "$D" "$P" "$EEZ_REGISTRY_ADDRESS" "$PS" "$ATTESTER")
  cast keccak "$E" )
```

Once both values match, the manager owner registers it (gate). Raising the threshold is
a separate decision, made only after every Composer has the new roster entry (§5).

```bash
PS='<proof system>'; ATTESTER='<attester address>'; VKEY='<agreed vkey>'; RPC='<L1 RPC>'; ACCOUNT='<keystore name>'
L1='<chiado|mainnet|hoodi|sepolia>'; REC='deployments/<record>'
( set -euo pipefail; set -a; . "$REC/deployments.env"; set +a
  case "$L1" in chiado) CID=10200;; mainnet) CID=1;; hoodi) CID=560048;; sepolia) CID=11155111;; *) exit 1;; esac
  [ "$(cast chain-id --rpc-url "$RPC")" = "$CID" ] || { echo "RPC is not $L1"; exit 1; }
  M=$(cast call "$EEZ_REGISTRY_ADDRESS" 'rollups(uint64)(address,bytes32,uint256)' "$EEZ_ROLLUP_ID" --rpc-url "$RPC" | head -1)
  [ "${M,,}" = "${EEZ_ROLLUP_MANAGER_ADDRESS,,}" ] || { echo "the record does not match L1"; exit 1; }
  S=$(cast call "$PS" 'signer()(address)' --rpc-url "$RPC"); [ "${S,,}" = "${ATTESTER,,}" ] || { echo "signer() differs"; exit 1; }
  grep -qiE '^0x[0-9a-f]{64}$' <<<"$VKEY" && [ "${VKEY,,}" != "0x$(printf '0%.0s' {1..64})" ] || { echo "bad vkey"; exit 1; }
  cast send "$EEZ_ROLLUP_MANAGER_ADDRESS" 'addProofSystem(address,bytes32)' "$PS" "$VKEY" --account "$ACCOUNT" --rpc-url "$RPC" )
```

The prover operator sets `EEZ_PROOF_SYSTEM` and `EEZ_VKEY` in `.env` and, once the
transaction is mined, checks on L1 (`not registered` before that):

```bash
( set -euo pipefail; set -a; . ./deployments.env; set +a; RPC='<L1 RPC>'
  PS=$(sed -n 's/^EEZ_PROOF_SYSTEM=//p' .env); VKEY=$(sed -n 's/^EEZ_VKEY=//p' .env); A=$(sed -n 's/^EEZ_ATTESTER_ADDRESS=//p' .env)
  grep -qiE '^0x[0-9a-f]{64}$' <<<"$VKEY" && [ "${VKEY,,}" != "0x$(printf '0%.0s' {1..64})" ] || { echo "EEZ_VKEY unset"; exit 1; }
  S=$(cast call "$PS" 'signer()(address)' --rpc-url "$RPC")
  K=$(cast call "$EEZ_ROLLUP_MANAGER_ADDRESS" 'verificationKey(address)(bytes32)' "$PS" --rpc-url "$RPC")
  T=$(cast call "$EEZ_ROLLUP_MANAGER_ADDRESS" 'threshold()(uint256)' --rpc-url "$RPC")
  [ "${S,,}" = "${A,,}" ] || { echo "signer() differs"; exit 1; }
  [ "${K,,}" = "${VKEY,,}" ] || { echo "not registered with this vkey"; exit 1; }
  echo "registered: $PS, threshold $T" )
```

## 3. Server certificate and grants

Create the server key and CSR on this host and send only the CSR to the issuer, who
signs it with `KIND=server` and the same SAN ([issuing block](attestation-quorum.md#issue-certificates-with-openssl)):

```bash
SAN='IP:<public IP>'   # or DNS:<name>; must match the origin Composers dial
( set -euo pipefail; umask 077; cd prover-tls; [ ! -e key.pem ] || { echo "key.pem exists"; exit 1; }
  openssl req -new -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -subj "/CN=$(basename "$(dirname "$PWD")")" \
    -addext "subjectAltName=$SAN" -keyout key.pem -out server.csr; echo "send prover-tls/server.csr" )
```

Then put in `prover-tls/`: the returned `cert.pem`, `ca.pem` (the issuer of Composer client
certificates) and `allowed-clients.sha256` (one granted Composer fingerprint per line,
vouched for by the network team; see [on each prover host](attestation-quorum.md#on-each-prover-host)).
The signer runs as UID 65532: `chmod 755 prover-tls; chmod 644 prover-tls/*`. Give each
Composer operator the `https://<name>:<port>` origin, the server CA, `EEZ_ATTESTER_ADDRESS`
and `EEZ_PROOF_SYSTEM`.

## 4. Start

```bash
dc(){ env -i HOME="$HOME" PATH="/usr/local/bin:/usr/bin:/bin" docker compose "$@"; }
( set -euo pipefail; set +x; set -a; . ./deployments.env; . ./.env; set +a
  cmp -s "$FRESH_GENESIS" "$EEZ_L2_GENESIS_PATH" || { echo "FRESH_GENESIS differs from the registered genesis"; exit 1; }
  for f in cert.pem key.pem ca.pem allowed-clients.sha256; do [ -s "$EEZ_PROOF_SIGNER_TLS_DIR/$f" ] || { echo "missing $f"; exit 1; }; done
  r=$(dc config --format json) || { echo "compose config failed"; exit 1; }
  [ "$(jq -r '.services|keys|join(" ")' <<<"$r")" = eez-proof-signer ] || { echo "unexpected services"; exit 1; }
  [ "$(jq -r '.services[].image' <<<"$r")" = "$(sed -n 's/^EEZ_PROOF_SIGNER_IMAGE=//p' RELEASE)" ] || { echo "image is not the release's"; exit 1; }
  [ "$(jq -r '[.services[].volumes[]|"\(.source)>\(.target)>\(.read_only)"]|sort|join(" ")' <<<"$r")" = \
    "$FRESH_GENESIS>/app/genesis.json>true $EEZ_PROOF_SIGNER_TLS_DIR>/run/eez/signer-tls>true" ] || { echo "unexpected mounts"; exit 1; } ) \
  && dc up -d --wait --wait-timeout 120 && dc ps
```

A wrong key, attester, genesis or vkey stops the signer at startup (`dc logs eez-proof-signer`);
healthy logs end with `serving Prove`.

## 5. Composers adopt the prover

Each Composer operator, on its own host:

1. Saves `.env` in `records/`, adds `https://<name>:<port>=<attester>=<proof system>` to
   `EEZ_PROVERS`, and creates `prover-tls/<name>:<port>/` with the prover's server CA as
   `ca.pem` and a client `cert.pem` and `key.pem` (its existing client leaf works if this
   prover trusts its issuer), as in [on each Composer host](attestation-quorum.md#on-each-composer-host).
   A Composer still on a single local signer keeps that prover: on Chiado it moves to the
   [shared signer](attestation-quorum.md#host-the-shared-signer-and-a-composer-on-one-chiado-host);
   elsewhere it first runs that signer as a prover instance on the same host with this
   runbook (§1, §3, §4 with its existing key, proof system and vkey from the record; no
   registration), adds both, then switches to [remote provers only](attestation-quorum.md#run-a-packaged-composer-without-a-local-signer).
2. Runs the [pool probe](attestation-quorum.md#verify-the-pool): it must print
   `ok <name>:<port>` and `ALL READY` (same identity and window as the other provers).
3. Recreates its node (`dc up -d --no-deps --force-recreate eez-node`). Its startup reports
   `prover configuration agreement established` with one more attester, and its logs show
   `attestation member result` with `outcome: verified` for the new proof system. Below
   the threshold, not every batch carries this prover's signature.

Once every Composer uses the new roster, the network team may raise the threshold.

Granting another Composer later: add its fingerprint to `allowed-clients.sha256` and
`dc restart eez-proof-signer` (credentials load at startup; with threshold equal to
the number of provers, a restart pauses settlement). Upgrades and rollbacks follow the
[host layout](composer-host-layout.md#upgrade-or-roll-back); rotation and withdrawal follow
[attestation quorum](attestation-quorum.md#rotation-withdrawal-and-rollback).
