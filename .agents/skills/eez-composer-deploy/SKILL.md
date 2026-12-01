---
name: eez-composer-deploy
description: Add or replace a Composer on an existing EEZ rollup (Chiado or Ethereum L1) that uses remote mTLS provers. Sequences the network's runbooks with approval gates, secret-safe commands and per-phase checks.
license: MIT
metadata:
  version: "1.5.0"
---

# Run a Composer for an existing EEZ rollup (agent workflow)

The runbooks are the procedure; this skill is how an agent runs it safely. Scope: a
Composer that uses remote provers (no local signer) on a rollup that already exists.
For a local or shared signer, or a new rollup, follow the runbooks directly. Re-read
the sections you use at the checked-out commit.

## Networks

Find the L1 network first, then use its column; everything else is shared.

| | Chiado | Ethereum (mainnet, Hoodi, Sepolia) |
|---|---|---|
| Runbooks | [Existing-rollup Composer](../../../docs/runbooks/chiado-existing-rollup.md), [Chiado deployment](../../../docs/runbooks/chiado-deployment.md) | [Ethereum Composer](../../../docs/runbooks/ethereum-node.md) |
| Compose and env | `docker-compose.chiado-node.yml`, `.env.chiado.example` | `docker-compose.ethereum-node.yml`, `.env.ethereum.example` |
| Keys | poster | poster, plus an **unfunded** `EEZ_L1_BUNDLE_SIGNING_KEY` |
| L1 data | `reth_gnosis` snapshot into an unused directory | an existing reth datadir (stopped first) whose head includes the rollup's registration ([#197](https://github.com/eez-association/eez-rollupX/issues/197)); Lighthouse checkpoint sync |
| L2 state | backup copy checklist, or replay if L1 still covers the history | not documented: ask the team |

On Ethereum, stop and confirm with the team before each phase that has no Ethereum
runbook step; don't carry Chiado steps over.

## Inputs

Ask for anything missing in one message. Joining is not self-service: every prover
must grant this Composer.

**From the repository:** the network's record in
[`deployments/<l1>-<L2 chain id>/`](../../../deployments/README.md): `deployments.env`
(registry, deploy block, rollup id, contracts, genesis commitments), `genesis.json` and
`genesis.profile.json`. Records marked retired are not joinable.

**From the network team** (only they can provide these):

| Input | Details |
|---|---|
| Network | which network to join; the deployment files only if it has no record in `deployments/` |
| Release | "current `main`" or the full commit the network runs |
| Provers, one row each | `https://host:port`, attester address, proof-system address, and the CA that signed **its server** certificate |
| Network identity | the `validationIdentity` every prover reports, if known |
| Client certificate | who signs this Composer's CSR and who grants it on each prover |
| L2 starting state | which Composer provides the backup (its operator approves the stop), or confirmation that replay is covered |
| Network rules, if any | settings every Composer must share; otherwise the release defaults apply |

**From this Composer's operator** (their own decisions and resources):

| Input | Details |
|---|---|
| Host | the machine, its owner's rules (firewall, ports), and a free port block if co-hosted |
| Settings | fees, settlement and admission policy, builder relays, within any network rules |
| Recipients | `EEZ_L2_FEE_RECIPIENT`, and the refund pair if used: addresses the operator controls |
| Funding | the funding wallet for the poster, and approval of the amount |
| Ethereum only | approval for mainnet steps; an existing reth datadir to reuse, if any |

## Working rules

- One phase at a time: propose it as a short numbered plan, wait for an explicit OK, run
  it, report what its checks showed. Before touching a new machine, only test the connection.
- A step is done only when its check passes. On a failure, stop and report; don't improvise.
- Never print, paste or relay private keys; generate them where they are used and report
  only addresses and fingerprints. Never print unfiltered `docker compose config`.
- Use a clean shell (`env -i HOME="$HOME" PATH=...`): exported `EEZ_*`/`COMPOSE_*`
  variables override `.env` silently.
- After env changes recreate only the node: `docker compose up -d --no-deps --force-recreate eez-node`;
  a restart keeps the old env.
- Long jobs (snapshot downloads, L1 sync, catch-up) run detached; poll with a bound.
- Change host security settings (SSH, firewall policy) only as the host owner asks.
- **Gates (ask the approver):** funding the poster; stopping another operator's Composer;
  restarting or exposing a prover; anything on mainnet or a production stack.

## Phase 0: decide

Network, dedicated host or co-hosted (one packaged network per host; on Chiado a free
port block per [ports and service ownership](../../../docs/runbooks/chiado-deployment.md#ports-and-service-ownership)),
and the L2 state source from the table. Through a public L1 RPC, check that the rollup
manager's `threshold()` is not above the number of provers the team listed.

## Phase 1: host

Meet the [prerequisites](../../../docs/runbooks/chiado-deployment.md#shell-host-and-network-prerequisites),
with the operator user in the `docker` group, and restrict access per that section's
firewall note: only the P2P ports are public. Ethereum also needs the disk for its L1.

## Phase 2: release

Default: the images CI published for the current `main`. Run the pinning block in
[image selection](../../../docs/runbooks/chiado-deployment.md#image-selection) with `TAG=latest` (or the
full commit the team names, if the network hasn't moved to `main`). Fetch and verify
that release and create the network's instance directory with the
[host layout](../../../docs/runbooks/composer-host-layout.md) blocks (an existing instance is upgraded
instead); every later phase runs in that directory. Phase 6 confirms the provers agree.

## Phase 3: files, keys and `.env`

1. Copy and check the network's record ([create an instance](../../../docs/runbooks/composer-host-layout.md#create-an-instance)).
2. Create `.env` and keys ([existing-rollup §2](../../../docs/runbooks/chiado-existing-rollup.md#2-install-files-and-configure-this-composer));
   report the printed addresses (never keys) and ask the operator for `EEZ_L2_FEE_RECIPIENT`.
3. Set the rest per §2 and [On each Composer host](../../../docs/runbooks/attestation-quorum.md#on-each-composer-host).
   Don't copy recipients from another Composer's `.env`; set both refund settings or neither.
4. Run the [deployment identity checks](../../../docs/runbooks/chiado-deployment.md#deployment-identity) (Chiado)
   or the Ethereum prerequisites, then the [pre-start check](../../../docs/runbooks/composer-host-layout.md#start-and-stop):
   pinned digests, mounts inside the instance, no secrets printed.

## Phase 4: fund the poster (gate)

Size from the last settlement's real cost (`gasUsed × effectiveGasPrice + blobGasUsed × blobGasPrice`
of its receipt, times expected batches). Fund from a funding wallet, never from another
live Composer's poster (nonce races). Never fund the bundle-signing key. Confirm the
recorded poster address's balance with the network's settlement checks.

## Phase 5: L1 data

Per the table: Chiado §2 "L1 data" (check §1's coverage note first), Ethereum's
prerequisites. Run downloads and syncs detached; accept only a clean finish.

## Phase 6: prover access (mTLS)

[Issue certificates](../../../docs/runbooks/attestation-quorum.md#issue-certificates-with-openssl) (key and CSR
on this host) and get a grant on every prover. Ready when [Verify the pool](../../../docs/runbooks/attestation-quorum.md#verify-the-pool)
prints `ALL READY` (with `EXPECT` when the team gave the identity).

## Phase 7: L2 starting state (gate: stopping the source)

Skip for a Chiado replay. With a backup: follow [Copy a backup from a running Composer](../../../docs/runbooks/chiado-existing-rollup.md#copy-a-backup-from-a-running-composer)
one step at a time, report each result, and restart the source on any failure. Keep the
recorded settlement and start soon after. Ethereum: ask the team; there is no runbook step.

## Phase 8: start and verify

[Start](../../../docs/runbooks/composer-host-layout.md#start-and-stop) and verify with bounded polling
([Chiado §3](../../../docs/runbooks/chiado-existing-rollup.md#3-start-catch-up-and-verify), Ethereum checks).
Done only when the commitment advances with a settlement **sent from this poster**.

## Phase 9: hand over

Fill the [handoff record](../../../docs/runbooks/chiado-deployment.md#handoff-record) privately.
Signals for the operator's monitoring: last settlement age, poster balance, both
containers up, L1 peers and head lag, per-prover `attestation member result` outcomes.
