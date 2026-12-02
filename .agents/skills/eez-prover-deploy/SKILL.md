---
name: eez-prover-deploy
description: Add a Rust prover (eez-proof-signer) to an existing EEZ rollup's quorum on Chiado or Ethereum. Sequences the prover runbook with approval gates, secret-safe commands and per-phase checks.
license: MIT
metadata:
  version: "1.2.0"
---

# Run a prover for an existing EEZ rollup (agent workflow)

The [prover runbook](../../../docs/runbooks/prover-join.md) is the procedure; this skill is
how an agent runs it safely. Scope: one Rust prover joining an existing rollup with a
joinable [record](../../../deployments/README.md), on the
[host layout](../../../docs/runbooks/composer-host-layout.md). A new rollup's first prover
comes with the deployment. Collect the runbook's Inputs before starting.

## Working rules

- Run the runbook's sections in order and report what each check showed. Steps that only
  touch this instance don't need an OK; stop at the gates.
- A step is done only when its check passes. On a failure, stop and report; don't improvise.
- The attester key is generated on the prover host and never printed, copied or sent;
  report only its address. Never put any key on a command line.
- Use a clean shell (`env -i ...`) for `docker compose`; exported variables override `.env`.
- **Gates:** opening the listener port (prover operator); deploying the proof system
  (network team); registering it and changing the threshold (manager owner); recreating
  a live Composer (its operator); restarting a prover that serves a live network;
  anything on mainnet.

## Phases

0. **Decide:** network, instance name (`<network>-prover`), listen port, public name.
   Read the manager's `threshold()` and registered proof systems
   (`cast logs --address <manager> 'ProofSystemAdded(address,bytes32)' --from-block <EEZ_REGISTRY_DEPLOY_BLOCK>`,
   minus `ProofSystemRemoved(address)`). Rosters may list fewer provers than are registered.
1. **Host:** Docker with Compose, `jq`, Foundry `cast`, OpenSSL; the network's release
   must include `docker-compose.prover.yml`.
2. **Instance and key:** runbook §1; report the attester address.
3. **Registration:** runbook §2. Derive the vkey yourself and compare before the owner
   registers; done when the L1 check prints `registered`.
4. **Certificates and start:** runbook §3–4; done when the signer is healthy.
5. **Composers adopt it:** runbook §5; done when each Composer's probe prints
   `ok <name>:<port>` with the network's identity and its logs show this proof system's
   `attestation member result` as verified.
6. **Hand over** (in `records/`): origin, attester, proof system, vkey, registration
   transaction, image digest, granted fingerprints, and monitoring signals: container
   health, member results in Composer logs, certificate expiry.
