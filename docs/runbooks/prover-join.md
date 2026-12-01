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
| Repository | The network's record in [`deployments/`](../../deployments/README.md) and the release the network runs |
| Network team | Registration by the manager owner (gate), the CA for Composer client certificates, and each Composer's client fingerprint |
| Prover operator | The host, a public name or IP and port reachable by every Composer, the server certificate's issuer, and an L1 RPC for the checks |

## 1. Instance and attester key

Create the instance and copy the record ([host layout](composer-host-layout.md#create-an-instance)).
Then generate the attester key with the wallet block of
[existing-rollup §2](chiado-existing-rollup.md#2-install-files-and-configure-this-composer), using
`EX=.env.prover.example; KEY=EEZ_PROOF_SIGNER_KEY`. Set in `.env`: `EEZ_ATTESTER_ADDRESS`
(the printed address), the image line from `RELEASE`, `EEZ_L1_CHAIN_CONFIG`,
`EEZ_PROOF_SIGNER_ADDR`, and the absolute `FRESH_GENESIS` and `EEZ_PROOF_SIGNER_TLS_DIR`
(`$N/genesis/genesis.json`, `$N/prover-tls`). Send the attester address to the network team.

## 2. Proof system, vkey and registration (network team)

Deploy a proof system for the attester and register it, using the manager owner's
Foundry keystore (prompts for its password; no key on the command line):

```bash
ATTESTER='<attester address>'; RPC='<L1 RPC>'; ACCOUNT='<keystore name>'; DEPLOY='<EEZ_DEPLOY_IMAGE from RELEASE>'
docker run --rm -it --platform linux/amd64 --network host \
  -v "$HOME/.foundry/keystores:/root/.foundry/keystores:ro" "$DEPLOY" \
  "cd /repo/contracts && forge script script/DeployECDSAProofSystem.s.sol:DeployECDSAProofSystem \
   --sig 'run(address)' $ATTESTER --rpc-url $RPC --account $ACCOUNT --broadcast"
```

Record the printed `ECDSA_PS` as `EEZ_PROOF_SYSTEM`. Both sides derive the vkey
independently from the record and must get the same value:

```bash
PS='<proof system>'; ATTESTER='<attester address>'
( set -euo pipefail; set -a; . ./deployments.env; set +a
  DEPLOY=$(sed -n 's/^EEZ_DEPLOY_IMAGE=//p' RELEASE); L1=$(sed -n 's/^EEZ_L1_CHAIN_CONFIG=//p' .env)
  P=$(docker run --rm --platform linux/amd64 --mount "type=bind,src=$PWD/genesis/genesis.json,dst=/genesis.json,readonly" \
    "$DEPLOY" "eez-genesis-block-hash /genesis.json --network-profile $L1")
  cast keccak "$(cast abi-encode 'f(bytes32,bytes32,address,address,address)' \
    "$(cast keccak EEZ_ROLLUPX_VERIFICATION_KEY_V1)" "$P" "$EEZ_REGISTRY_ADDRESS" "$PS" "$ATTESTER")" )
```

The manager owner then registers it (gate):
`cast send "$EEZ_ROLLUP_MANAGER_ADDRESS" 'addProofSystem(address,bytes32)' "$PS" "$VKEY" --account "$ACCOUNT" --rpc-url "$RPC"`.
Raising the threshold is a separate decision, made only after every Composer has the
new roster entry (step 5).

Set `EEZ_PROOF_SYSTEM` and `EEZ_VKEY` in the prover's `.env` and check on L1:

```bash
( set -euo pipefail; set -a; . ./deployments.env; set +a; RPC='<L1 RPC>'
  PS=$(sed -n 's/^EEZ_PROOF_SYSTEM=//p' .env); VKEY=$(sed -n 's/^EEZ_VKEY=//p' .env); A=$(sed -n 's/^EEZ_ATTESTER_ADDRESS=//p' .env)
  [ "$(cast call "$PS" 'signer()(address)' --rpc-url "$RPC" | tr A-F a-f)" = "$(tr A-F a-f <<<"$A")" ] || { echo "signer() differs"; exit 1; }
  [ "$(cast call "$EEZ_ROLLUP_MANAGER_ADDRESS" 'verificationKey(address)(bytes32)' "$PS" --rpc-url "$RPC")" = "$VKEY" ] || { echo "not registered with this vkey"; exit 1; }
  echo "registered: $PS, threshold $(cast call "$EEZ_ROLLUP_MANAGER_ADDRESS" 'threshold()(uint256)' --rpc-url "$RPC")" )
```

## 3. Server certificate and grants

In `prover-tls/` (this instance's server credentials) put `cert.pem` and `key.pem`
(a server leaf whose SAN names the address Composers dial; [issue it](attestation-quorum.md#issue-certificates-with-openssl)
with `KIND=server`), `ca.pem` (the issuer of Composer client certificates) and
`allowed-clients.sha256` (one granted Composer fingerprint per line), as in
[on each prover host](attestation-quorum.md#on-each-prover-host). The signer runs as UID 65532:
`chmod 755 prover-tls; chmod 644 prover-tls/*`. Keep `key.pem` out of every other place. Give each Composer operator the
`https://<name>:<port>` origin, the server CA, `EEZ_ATTESTER_ADDRESS` and `EEZ_PROOF_SYSTEM`.

## 4. Start and verify

```bash
dc(){ env -i HOME="$HOME" PATH="/usr/local/bin:/usr/bin:/bin" docker compose "$@"; }
( set -euo pipefail; set +x; set -a; . ./deployments.env; . ./.env; set +a
  cmp -s "$FRESH_GENESIS" "$EEZ_L2_GENESIS_PATH" || { echo "FRESH_GENESIS differs from the registered genesis"; exit 1; }
  for f in cert.pem key.pem ca.pem allowed-clients.sha256; do [ -s "$EEZ_PROOF_SIGNER_TLS_DIR/$f" ] || { echo "missing $f"; exit 1; }; done
  svc=$(dc config --services) || { echo "compose config failed"; exit 1; }
  [ "$svc" = eez-proof-signer ] || { echo "unexpected services: $svc"; exit 1; }
  dc config --format json | jq '.services[]|{image, mounts: [.volumes[]?|"\(.source) -> \(.target)"]}' ) \
  && dc up -d && dc ps
```

The image must be the pinned digest. A wrong key, attester, genesis or vkey stops the
signer at startup (`dc logs eez-proof-signer`). From each granted Composer host, the
[pool probe](attestation-quorum.md#verify-the-pool) must report the same
`validationIdentity` as the network's other provers.

## 5. Composers adopt the prover

Each Composer operator adds `https://<name>:<port>=<attester>=<proof system>` to
`EEZ_PROVERS`, installs its client credentials in `prover-tls/<name>:<port>/`, runs the
probe and recreates its node (`dc up -d --no-deps --force-recreate eez-node`). Once
every Composer uses the new roster, the network team may raise the threshold.

Granting another Composer later: add its fingerprint to `allowed-clients.sha256` and
`dc restart eez-proof-signer` (credentials load at startup; with threshold equal to
the number of provers, a restart pauses settlement). Upgrades and rollbacks follow the
[host layout](composer-host-layout.md#upgrade-or-roll-back); rotation and withdrawal follow
[attestation quorum](attestation-quorum.md#rotation-withdrawal-and-rollback).
