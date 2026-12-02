---
name: eez-prover-deploy
description: Add a Rust prover (eez-proof-signer) to an existing EEZ rollup's quorum on Chiado or Ethereum. Sequences the prover runbook with approval gates, secret-safe commands and per-phase checks.
license: MIT
metadata:
  version: "1.1.0"
---

# Run a prover for an existing EEZ rollup (agent workflow)

The [prover runbook](../../../docs/runbooks/prover-join.md) is the procedure; this skill is
how an agent runs it safely. Scope: one Rust prover joining an existing rollup, on the
[host layout](../../../docs/runbooks/composer-host-layout.md). A new rollup's first prover
comes with the deployment; other attester implementations are out of scope.

## Inputs

**From the repository:** the network's record in [`deployments/`](../../../deployments/README.md)
and the release the network runs.

**From the network team:** registration of this prover's proof system by the manager
owner, the CA that signs Composer client certificates, and the fingerprints of the
Composers to grant.

**From the prover operator:** the host, a public name or IP and port every Composer can
reach (and the firewall rule for it), who issues the server certificate, and an L1 RPC.

## Working rules

- Run phases in order and report what each check showed. Phases that only touch this
  instance don't need an OK; stop for the gates below.
- A step is done only when its check passes. On a failure, stop and report; don't improvise.
- The attester key is generated on the prover host and never printed, copied or sent;
  report only its address. Never put any key on a command line.
- Use a clean shell (`env -i ...`) for `docker compose`; exported variables override `.env`.
- **Gates (ask the approver):** registering the proof system (manager owner), changing the
  threshold, opening the listener to the internet, restarting a prover that serves a
  live network, anything on mainnet.

## Phases

0. **Decide:** network, instance name (`<network>-prover`), listen port, public name.
   Through an L1 RPC, read the manager's `threshold()` and its registered proof systems
   (`cast logs --address <manager> 'ProofSystemAdded(address,bytes32)' --from-block <registry deploy block>`,
   minus `ProofSystemRemoved(address)`). Rosters may list fewer provers than are registered.
1. **Host:** [prerequisites](../../../docs/runbooks/chiado-deployment.md#shell-host-and-network-prerequisites);
   the listener port is opened to any source (gate); mTLS grants decide who is served.
2. **Release and instance:** the same [host layout](../../../docs/runbooks/composer-host-layout.md)
   as a Composer: fetch and verify the release (shared with any Composer on the host), create
   `~/eez/<network>-prover`, copy and check the record.
3. **Attester key:** [runbook §1](../../../docs/runbooks/prover-join.md#1-instance-and-attester-key);
   report the attester address to the network team.
4. **Registration (gate):** [runbook §2](../../../docs/runbooks/prover-join.md#2-proof-system-vkey-and-registration-network-team).
   Derive the vkey yourself and compare it with the team's before they register; done when
   the L1 check prints `registered`.
5. **Certificates and grants:** [runbook §3](../../../docs/runbooks/prover-join.md#3-server-certificate-and-grants).
6. **Start:** [runbook §4](../../../docs/runbooks/prover-join.md#4-start-and-verify). Done when the
   signer is healthy and a granted Composer's probe reports the network's `validationIdentity`.
7. **Composers adopt it:** [runbook §5](../../../docs/runbooks/prover-join.md#5-composers-adopt-the-prover).
   Done when Composers log its `attestation member result` as verified and recent
   settlements on L1 include this proof system (the check in §5).
8. **Hand over:** origin, attester, proof system, vkey, image digest, granted fingerprints,
   and monitoring signals: container health, member results in Composer logs, certificate expiry.
