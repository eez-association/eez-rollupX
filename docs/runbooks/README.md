# Runbooks

Repeatable review and operational procedures for humans and agents. Start here
before reconstructing a process from scripts, old logs, or an earlier conversation.

| Task | Procedure | Verification status |
| --- | --- | --- |
| Review and implement backports from rollup0 or another source | [Backport review and implementation](backport-review.md) | Procedure only; each review records its own baseline and evidence |
| Retire homelab CI, transfer ownership, and publish source/packages | [Public release](public-release.md) | Preparation PR; hosted execution and administrative cutover require verification |
| New Chiado rollup: minimal command sequence | [Chiado quick start](chiado-quickstart.md) | Published-image procedure; fresh-host rehearsal pending |
| Lay out releases and per-network instance directories on a Composer host | [Composer host layout](composer-host-layout.md) | Used by two agent joins that settled (2026-12-01); file list and hashes match an existing host |
| Add or replace a Composer on a Chiado L2 created with the offline profile | [Existing-rollup Composer](chiado-existing-rollup.md) | Devnet backup join completed (2026-11-30); clean-host rehearsal and full replay pending |
| Deploy, start, check, and stop a Chiado rollup | [Chiado deployment](chiado-deployment.md) | Source reviewed; static checks; full deployment rehearsal pending |
| Validate a delayed-cutoff canary with sustained mixed traffic | [Mixed-load validation](chiado-mixed-validation.md) | Complete live workload/replay with funding intervention; later safeguards checked offline |
| Measure compact fee quotes and nested/Safe settlement | [Chiado fee load](chiado-fee-load.md) | Live candidate ramp and burst completed; expanded independent verification passed after a retained availability-wait correction |
| Run a Nethermind L2 follower on an existing RollupX network | [Nethermind follower](nethermind-follower.md) | Operated on Chiado-backed and Ethereum-backed networks; see the exact source and topology limits |
| Serve SNAP or bootstrap a fresh Nethermind RollupX follower | [Nethermind SNAP](nethermind-snap.md) | Exact Compose download/follow/restart passed across public discovery between Nethermind nodes on separate VMs |
| Test a new shifted Hoodi rollup (L2 926969) | [Hoodi SyncBlock Shift](hoodi-syncblock-shift.md) | Experimental fresh genesis, requires live validation |
| Start and check a Composer on Ethereum mainnet, Hoodi or Sepolia | [Ethereum node](ethereum-node.md) | Static Compose checks, unit tests and builder acceptance probes; not yet run against a synced Ethereum node |
| Add a Rust prover to an existing rollup's quorum | [Prover join](prover-join.md) | A prover joined devnet on a separate host (2026-12-01): registered, adopted by two Composers, in settled batches |
| Share remote provers between Composers on the same rollup | [Remote prover setup and rotation](attestation-quorum.md#share-a-pool-of-remote-provers) | Two Composers and three provers exercised on an isolated rollup at threshold two. All three Compose stacks rendered. |
| Trace Composer gas for selected source hashes or an address | [Composer gas traces](composer-gas-tracing.md) | Hash-mode Chiado evidence; address-mode local coverage |
| Run L2 Blockscout, Chiado Blobscan, or both | [Optional explorers](explorers.md) | Compose/helper and isolated Blobscan source checks; full stack rehearsal pending; operated outside CI |

Agents adding a Composer can follow the
[`eez-composer-deploy` skill](../../.agents/skills/eez-composer-deploy/SKILL.md): it sequences the
Chiado or Ethereum runbooks and the remote-prover setup with approval gates and
secret-safe commands,
and links here for every procedure. Agents adding a prover use the
[`eez-prover-deploy` skill](../../.agents/skills/eez-prover-deploy/SKILL.md).

Use `docs/proposals/` for intended changes, `docs/audits/` for dated evidence,
and `docs/runbooks/` for the current procedure. Keep host-specific deployment
inventories and secrets in the operator's private records; link sanitized
execution evidence from an [audit](../audits/TEMPLATE.md).

When adding or updating a runbook, include:

- Scope, supported topology, source baseline, and verification status.
- Prerequisites, required inputs, resource ownership, and files to preserve.
- Ordered commands with working directory, expected results, and stop conditions.
- Separate first-time operations from repeatable start/stop and recovery.
- Health checks, common failures, rollback limits, and a handoff record.

Link the scripts and configuration that implement the procedure. Keep one
authoritative walkthrough and link it from the README and `AGENTS.md`. When
an operation reveals a missing step, update the procedure after verifying it;
record one-off observations and unverified hypotheses in the audit. Reading a
runbook does not itself authorize deployment, funding, or destructive recovery.
