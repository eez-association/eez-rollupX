# EEZ proof signer specification

Status: normative current profile

This document specifies the behavior of `eez-proof-signer` for the currently
supported single-rollup profile. It is intentionally narrower than the complete
EEZ protocol.

The protocol sources are this checkout's `eez-core-protocol` gitlink and the fork's
[`Core Rollup`](../../eez-core-protocol/src/rollupContract/Rollup.sol). Source revisions and current
validation gaps are recorded in the [feature audit](../../docs/audits/2026-10-24-fee-vault-rpc/README.md).
This profile is for fresh networks, active from genesis. Stateless execution uses the
[EEZ Stateless fork](https://github.com/eez-association/stateless/tree/9dd4cb3840b3b0535daae436ed44b9c3b1a04c0d),
pinned to commit `9dd4cb3840b3b0535daae436ed44b9c3b1a04c0d`. Its
[recovered-block and checkpoint APIs](https://github.com/eez-association/stateless/tree/9dd4cb3840b3b0535daae436ed44b9c3b1a04c0d#eez-reth-compatibility-branch) preserve the transaction
checkpoints required by this profile; the root lockfile selects the runtime
dependency graph.

The words **MUST**, **MUST NOT**, **SHOULD**, and **MAY** are normative. Solidity
defines on-chain behavior. This document defines the additional conditions the
signer applies before producing an attestation. If the pinned Solidity ABI or
hash construction changes, the signer, shared Rust mirrors, vectors, and this
document MUST be updated atomically.

For Composer request construction, response validation, and recovery, see the
[Composer-to-prover RPC specification](../eez-control-rpc/SPEC.md).

External v2 provers MUST enforce the same execution, encoding, evidence,
settlement, public-input and signature validation requirements. References to
Stateless/Reth APIs, Rust types, daemon configuration and worker implementation
describe this Rust signer. Another engine may implement the same validation
contract with the resource/session policies permitted by the
[streaming baseline](../eez-control-rpc/STREAMING_SPEC.md#1-required-interface);
matching an identity never substitutes for validation. See the
[external integration guide](../eez-control-rpc/conformance/IMPLEMENTING.md).

Partial L1 consumption does not relax this proof profile. The signer validates
the full proposal and the original native-blob commitments. Canonical prefix
selection and signed-user recovery belong to the deriver and Composer, as
specified in [settlement ownership](../eez-control-rpc/SPEC.md#8-settlement-ownership-after-submission).

An explicit Composer quorum presents each signer with the same existing singleton v2 request profile and its own registered verifier and key. Composer owns final membership selection under the [RPC contract](../eez-control-rpc/SPEC.md#5-validating-and-using-the-response).

## 1. Purpose and supported profile

The signer accepts one Composer-supplied L2 block window, validates every block
with witness-backed Stateless/Reth execution, binds one canonical
`postAndVerifyBatch` payload to the validated execution, recomputes the one
supported public-input hash, and signs that hash.

The only supported mutable-entry sequence is:

```text
anchor, outbound*, (inbound-effect | inbound-lookup)*
```

where:

- the anchor commits the validated L2 state transition before settlement
  effects;
- each outbound effect represents the single L1 settlement host for one
  L2-origin user transaction. Its roots share that host, including roots with
  supported nested callbacks. Callbacks execute within the original frame;
  a source-frame rollback and subsequent retry reuse the source-table cursor;
- each inbound effect represents one successful, source-committed mutable
  L1-origin call tree; and
- each inbound lookup represents a failed destination call or a call whose L1
  source frame later reverts. It retains the source-visible outcome but has no
  L2 effect. Live composition may instead share an identical committing entry
  across adjacent successful retries in flat, callback-free, single-call rollback
  scopes. Those reverted attempts are omitted from the canonical action stream;
  this does not change validation of historical lookup entries.

Top-level L1-origin static calls are carried separately in `staticEntries` and
are pinned at their exact FIFO positions relative to mutable entries.

The profile supports exactly one nonzero rollup ID, one nonzero proof-system
address, and one nonzero proof-system verification key. It supports nested and
reentrant calls alternating between L1 and that L2, multi-root outbound
transactions, failed mutable calls with bound descendants, and recursive static
reads and callbacks (including failed reads and callbacks). Calls rolled back
inside a recovered source-chain frame use canonical, properly nested
`revertNextNCalls` windows. Multi-root lookup rollback uses temporary state
shared only within its bound source scopes. Explicit call gas, crossing or out-of-bounds rollback windows,
sender binding, other L2 targets, and multiple proof systems are unsupported. Both actual-parent
and historical L1 anchor modes are supported under the distinct rules below.

No failed stage may produce a signature. A successful signature authorizes the
locally recomputed public-input hash only under all rules in this document.

### 1.1 What the signature does not establish

The signer has no chain provider. It validates a complete witness-backed
execution and L1 header chain against a fixed local deployment profile. Its
signature is conditional on the exact L1 anchor in the recomputed public input.
Core `Rollup.getCustomData()` supplies the actual timestamp/hash at inclusion;
the registered vkey binds the independently configured network and program.
Core checks each signed entry's starting root when consuming it.
This is still an
ECDSA attestation: the configured attester is trusted to execute these checks;
there is no ZK verification of the execution trace.

The signature does **not** establish:

- future canonicality, finality, or sequencer authorization;
- future on-chain applicability of a root update;
- successful future execution of an L1 target call;
- the results of an L1-origin static read's callbacks to L1. Replay answers
  them with their claimed results (section 11); L1 executes them when it
  resolves the static entry and rejects results that differ from the entry's
  static rolling hash;
- proof-system registration, threshold configuration, or verification-key
  equality in the deployed rollup manager;
- code identity at the fixed EEZL2 address;
- immediate-versus-queued dispatch, eventual execution, or availability of
  every proved entry;
- the contents of `proofs`;
- a standalone on-chain commitment to the RPC window bounds, block hashes,
  block RLP, witnesses, or transaction checkpoints; or
- caller authentication or transport confidentiality.

Actual-parent binding prevents reuse under another inclusion parent/time.
Historical binding permits later inclusion while B is available, the registered
key and signed settlement remain valid, and Core's entry checks succeed. It does not add transaction-scoped wrapper authorization or
replace the pinned registry's consumption rules.

Operators MUST supply those guarantees separately where required.

The window data in the previous list is nevertheless security-critical input
to the signer's decision: it is validated and used to authorize the entries
and DA bytes that are committed by the final digest. The distinction is that a
verifier cannot recover or independently inspect that execution evidence from
the signature alone.

### 1.2 Scheduling boundary

`immediateEntryCount` and `immediateStaticEntryCount` are unproven dispatch
parameters in the pinned protocol. They are absent from the public-input hash.

Before signing, this implementation MUST require:

```text
immediateEntryCount == number of leading entries with proxyEntryHash == 0
immediateStaticEntryCount == 0
```

This is an admission policy, not a cryptographic commitment. Changing either
count after signing does not change the signed digest. Verifiers and operators
MUST NOT infer immediate or queued execution from the signature alone.

The pinned contract intentionally lets the poster select the dispatch path for
eligible entries beyond the mandatory complete leading zero-proxy run. A
deployment that requires dispatch integrity MUST add an independent binding or
submission policy.

The follower may replay those dispatch choices without widening signer admission.
This support requires canonical outer `postAndVerifyBatch(batch)` calldata forwarded
verbatim to EEZ and the fork's native blob layout. Arbitrary wrapper ABIs, internal
batch rewrites, trailing calldata, and reordered or additional blobs remain outside
the follower profile. Core acceptance alone does not establish that profile.

[`docs/unbound-scheduling-counts-assessment.md`](docs/unbound-scheduling-counts-assessment.md)
records the accepted protocol semantics and the mutation evidence behind this
boundary.

## 2. Authority and data provenance

Values are classified as follows:

| Source | Authority and required treatment |
| --- | --- |
| Operator configuration | Authoritative for execution-chain rules, expected rollup ID, proof-system address and vkey, attester identity and resource limits. The deployment MUST use the fixed EEZL2 and native system addresses. System reconstruction has no private-key input. |
| Composer stream | Untrusted, including range, hashes, RLP, L1/L2 witnesses and settlement calldata. There is no authoritative claimed public-input hash. |
| Stateless/Reth output | Security-critical derived evidence. It MUST be consumed and checked against the corresponding admitted blocks before settlement uses it. |
| Pinned EEZ contracts | Authoritative for on-chain ABI layouts, selectors, hashes, and execution behavior. |
| `eez-protocol` mirrors | Shared local implementations used by the signer; they MUST match the pinned contracts and independent vectors. |
| L1 witness chain | Untrusted raw headers; exact decoding, linkage, fork layout, selection and termination are checked locally. The manager binds the endpoint to actual L1 at inclusion. |
| Core Rollup manager | Supplies the actual timestamp/hash context and registered vkey. Core checks signed entry roots at consumption. |
| L2 execution state | Supplied as witnesses and independently replayed; no live L2 RPC or full L2 database is required. |

Names in code and diagnostics SHOULD preserve this distinction. Composer values
SHOULD be described as `claimed`, `declared`, or `submitted`; replay results as
`computed`, `recomputed`, or `validated`; and values that passed a complete
direction-specific gate as `authorized`.

## 3. Startup configuration

Every option is available as a CLI flag with the listed environment fallback.
The CLI value takes precedence.

| CLI flag | Environment variable | Default | Requirement |
| --- | --- | --- | --- |
| `--listen-addr` | `EEZ_PROOF_SIGNER_ADDR` | `127.0.0.1:50061` | Valid socket address. |
| `--tls-dir` | `EEZ_PROOF_SIGNER_TLS_DIR` | unset | Absolute server credential and client grant directory. Required on non-loopback sockets. Setting this option also enables mTLS on loopback. See the [credential layout and restart procedure](../../docs/runbooks/attestation-quorum.md#share-a-pool-of-remote-provers). |
| `--chain-config` | `EEZ_CHAIN_CONFIG` | none | Path to the complete, strict L2 `Genesis` document. |
| `--l1-chain-config` | `EEZ_L1_CHAIN_CONFIG` | none | Required local L1 profile: supported named preset or complete Genesis path, binding the actual L1 genesis and effective fork/blob rules. |
| `--registry-address` | `EEZ_REGISTRY_ADDRESS` | none | Required nonzero deployed EEZ registry. |
| `--manager-address` | `EEZ_ROLLUP_MANAGER_ADDRESS` | none | Required nonzero offline manager for that registry/rollup. |
| `--rollup-id` | `EEZ_ROLLUP_ID` | none | Nonzero L1 registry rollup ID. This is not the L2 EIP-155 chain ID. |
| `--vkey` | `EEZ_VKEY` | none | Nonzero 32-byte proof-system vkey. |
| `--signer-key` | `EEZ_PROOF_SIGNER_KEY` | none | Valid secp256k1 attestation private key. |
| `--attester-address` | `EEZ_ATTESTER_ADDRESS` | none | MUST equal the address derived from `--signer-key`. |
| `--l2-system-address` | `EEZ_L2_SYSTEM_ADDRESS` | `0xfffffffffffffffffffffffffffffffffffffffe` | MUST equal the fixed native system address embedded in EEZL2. |
| `--proof-system` | `EEZ_PROOF_SYSTEM` | none | Nonzero expected proof-system contract address. |
| `--max-request-blocks` | `EEZ_PROOF_SIGNER_MAX_REQUEST_BLOCKS` | `65536` | Nonzero; lower explicit limits remain effective. |
| `--max-request-bytes` | `EEZ_PROOF_SIGNER_MAX_REQUEST_BYTES` | `536870912` | Nonzero. |
| `--max-request-witness-items` | `EEZ_PROOF_SIGNER_MAX_REQUEST_WITNESS_ITEMS` | `1000000` | Nonzero. |
| `--stream-idle-timeout-secs` | `EEZ_PROOF_SIGNER_STREAM_IDLE_TIMEOUT_SECS` | `120` | Nonzero; representable as an `Instant` deadline and u64 milliseconds. |
| `--request-timeout-secs` | `EEZ_PROOF_SIGNER_REQUEST_TIMEOUT_SECS` | `600` | Nonzero; representable as an `Instant` deadline and u64 milliseconds. |

Startup, Block, Finalize and restart use local configuration plus complete
request evidence. The signer has no chain-provider settings or RPC fallback.

Private-key syntax errors MUST be reported without echoing the supplied secret.
Debug formatting MUST NOT reveal private keys.

The attestation key MUST NOT derive `SYSTEM_ADDRESS`. Attestation authorizes
validated settlement; native reconstruction is keyless and MUST NOT load or
require a system private key. The removed `--l2-system-key` flag is rejected.

The chain document MUST contain an explicit `chainId`. Unknown supported-level
and extension fields MUST be rejected rather than silently ignored. A complete
Genesis document is required for L2; a bare `ChainConfig` is rejected. The
L2 loader checks the fixed Osaka-from-genesis profile, 30,000,000 gas limit,
1 gwei initial base fee, canonical EIP-2935 history predeploy and exact permanent
L1 history proxy, initial implementation, ProxyAdmin and empty history storage.
The authenticated bootstrap origin is in genesis configuration. Schedule parameters include the fixed
update offset; invalid or incomplete old genesis files reject. It applies
RollupX's fixed EIP-1559 elasticity 2 and denominator 50 to that same document.
These rules do not change the separately configured L1 profile. Duplicate keys, including
escaped aliases and nested objects, MUST be rejected before deserialization.
The loader derives the canonical document digest and execution rules from the
same read. The digest precedes spelling normalization/defaults; see the
[identity contract](../eez-control-rpc/SPEC.md#21-validation-identity-and-capability-discovery).


The active deployment bindings are:

```text
SYSTEM_ADDRESS = 0xfffffffffffffffffffffffffffffffffffffffe
EEZL2_ADDRESS  = 0x4B2760F84B83d6b3829E30A7573B0172B6d6402C
L1_HISTORY    = 0xeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee0077
```

The signer rejects a noncanonical `EEZ_L2_SYSTEM_ADDRESS`. Matching EEZL2's
immutable system address to this fixed value remains a genesis/deployment
invariant; the signer does not independently query deployed code.

`EEZL2_ADDRESS` is an upgradeable `EEZProxy` genesis predeploy, as in the pinned
protocol's `deployment/Deploy.s.sol`. Its genesis implementation is
`0x4C3D971b1079E58843D0E1af155A2e54b9E54dbA` and its ProxyAdmin is
`CREATE(EEZL2_ADDRESS, 1)`, owned by the deployment's L2 upgrade owner. The proxy
holds EEZL2's storage, balance and events and deploys its cross-chain proxies,
so every rule below applies to `EEZL2_ADDRESS`. An upgrade is an ordinary L2
transaction from that owner, and execution validation uses whatever
implementation is in state: the upgrade owner is therefore trusted with the L2
manager's behaviour. An implementation that changes the ABI, events or table
semantics this profile assumes requires a coordinated Composer/signer release
before the upgrade transaction is sequenced.

`L1_HISTORY` is likewise an `EEZProxy`, with a dedicated ProxyAdmin initially
owned by the same L2 upgrade owner. The genesis-bound proxy is fixed; its active
implementation comes from authenticated state and witness code. Upgrades preserve
records through the proxy and are replayed as ordinary transactions. The owner is
trusted with contract behavior; proofs do not establish correctness of arbitrary
future code. Compatible upgrades must retain the storage/ABI and execution rules
in the [history contract](../../contracts/L1_HISTORY_SPEC.md#proxy-and-authority).
No chain RPC or current-code substitution is allowed in historical replay.

Cross-chain native transactions are `0x45 || rlp([chainId, sourceHash, gasLimit,
to, value, input])`, with the fixed implicit sender and zero fees.
The [native contract](../../docs/proposals/native-system-transactions.md) defines
canonical RLP, execution-group source identity, RPC placeholders and exact gas/value rules.
The signer independently recomputes each sourceHash from authenticated context
and complete-group ordinals in the full Live Sync block. Decoding a native transaction does not authorize
its execution or minting. EEZL2 actions target EEZL2. HistoryUpdate uses the
dedicated `0x46` envelope specified below, with no sourceHash.

The encoded gas limit MUST equal `min(16_777_216, remaining block gas)` for
cross-chain actions. History derives `min(2_000_000, remaining block gas)`
without an encoded gas field. Prior
cumulative gas comes from replayed receipts. Reject a mismatched encoded limit;
never clamp or normalize received bytes. A budget below intrinsic gas, including
the active EIP-7623 floor, invalidates the block. Only actual charged gas counts
toward block usage. Native execution never checks or increments the SYSTEM
account nonce, even temporarily. Receipts preserve type `0x45` or `0x46`. Public RPC/txpool
admission rejects native transactions.

Ordinary Ethereum transactions retain normal nonce checks and fee deductions.
Their final charged base-fee portion is credited after each transaction to the
required genesis `config.rollupX.feeCollector`, including revert and halt; tips
retain the active Ethereum beneficiary rules. Every prefix commitment includes
the credit. Profile authenticates the collector, with no runtime override.
The genesis renderer selects the fixed FeeVault predeploy. Its owner-controlled
recipient and permissionless withdrawals are ordinary witnessed L2 execution;
neither changes the network profile nor requires a chain RPC in the signer.
Collector deletion, aliases, overflow and synthetic execution follow the
[native fee contract](../../docs/proposals/native-system-transactions.md#fee-collector-configuration-and-execution).

An EEZL2 native transaction's `value` is minted to `SYSTEM_ADDRESS` immediately before
execution and removed again if the call reverts or halts. Finalization of every
L2 block sets the balances of `EEZL2_ADDRESS` and `SYSTEM_ADDRESS` to zero; an
absent or zero-balance account is left untouched. `SYSTEM_ADDRESS` receives EEZL2's
outbound value, and EEZL2 retains committed funding through its complete group.
Both balances are cleared after that group in its final transaction's state delta.
Ordinary donations outside groups remain visible until the block closes or a
complete group clears them. Proxy recovery sweeps go to EEZL2's separate
`RECOVERY_ADDRESS` genesis immutable (the deployment's L1 poster by default)
and are not burned: they move ether already held at an undeployed proxy
address and mint nothing. Together these rules are the node-side accounting the
pinned core protocol requires for
[L2 funding and inventory](../../eez-core-protocol/docs/CORE_PROTOCOL_SPEC.md#l2-funding-and-inventory):
each load's funding is minted for its own transaction, and unused or reverted
inventory is never reused across complete groups. The group cleanup is included
in its final transaction's state delta before the per-transaction state root;
block finalization catches all remaining ordinary donations. Canonical prefix
hashes finalize a disposable copy; continuing execution retains the unfinalized
prefix. FIFO observations run at their locally derived transaction boundary,
**before** block-finalization cleanup, including at the final transaction. Their
hash binds that execution prefix through its body and authenticated parent;
it does not mean an `eth_call` on the closed prefix state root. The independent
terminal root check must use the unmodified executor output, so checkpoint
projection cannot hide a missing finalization transition.

Validated inbound transport remains an `InboundSidecar` through reconstruction.
Conversion rejects settlement root updates, wrong routing/source, malformed
root shape and call identity. Flat rolling hashes are checked at conversion;
nested/reverted tables additionally require complementary settlement
verification. A checked shape alone never authorizes signing or value minting.

Deploy the native-v1 contracts, genesis and matching execution/proving binaries
on a fresh network. This profile has no migration or activation switch.

## 4. Service and RPC behavior

The daemon serves `prove.v2.Prover.ProveStream` and the shared Capabilities query.
`ProveStream` is the only proving method. The
[v2 runtime contract](../eez-control-rpc/STREAMING_SPEC.md#6-rollupx-runtime-profile)
is normative for attachment epochs, queues, byte accounting, duplicates,
Resume/Rewind/Cancel and subrange finalization.

Capabilities reports operations tag 1, offline profile 2, validation identity
and effective limits without acquiring an expensive worker or signing.
Every stream requires matching `eez-validation-identity-bin` metadata before
admission. Identity binds loaded chain/deployment/profile and proof rules, not
request truth. Missing or mismatching identities never reach execution.

Ordinary and empty blocks need no transaction checkpoints: their validated full
hash is the ordinary-prefix commitment. Native-effect blocks derive all required
prefix hashes, including the post-system-call B[0] state. Retained terminal
witnesses remain available for independent static/lookup replay at Finalize.

### 4.1 Single-flight execution

KZG settings initialize in one awaited blocking worker before listening. Failure
prevents readiness; no startup request or signature is produced. The listener
admits bounded sessions, while expensive validation shares one worker. Finalize
also owns its request permit through settlement/signing. A detached or expired
blocking job retains its permits until actual exit. Graceful shutdown waits for
owned work; RPC timeout does not stop a running EVM job.

### 4.2 Message and request limits

The message decode ceiling is `min(max_request_bytes, 256 MiB)`. Session defaults
are 65,536 blocks, 512 MiB and 1,000,000 witness items. Known-field encoded lengths
include Begin and full accepted Block frames; Finalize must fit with retained
bytes. L1 headers count toward item/byte limits alongside state/code/key/L2-header
witness elements. Integer overflow rejects. Per-message limits bound decode
allocation; aggregate accounting does not undo allocation already performed.

Queues and session/stream counts have the finite bounds in the streaming
specification. An ACKed duplicate does not charge a second retained copy, but
changed witness data is not an exact duplicate. Rewind restores evidence quotas
and the exact L1 chain checkpoint as well as the L2 prefix.

### 4.3 Deadlines and cancellation

Idle timeout bounds input silence and response backpressure. Each ordered Block
or Finalize has an absolute deadline including worker admission and processing.
Progress does not extend that operation deadline. Composer additionally bounds
the whole settlement attempt, including reconnect/backfill, under its original
exclusive submission cutoff.

CPU-heavy parsing/execution/witness work runs off async threads. Queued work may
be aborted; running jobs observe cooperative cancellation between phases. An
expired or fenced job cannot publish an ACK or usable Proof, even if signing
completed locally. Successful Finalize returns exactly one Proof followed by EOF.
Half-close drains accepted work; EOF without Proof is never success. Sessions
are volatile and restart requires complete witness backfill.

## 5. Stream admission

Admission establishes framing and quotas only. It does not authorize signing.

### 5.1 Begin and Finalize

Begin requires the configured nonzero rollup ID, representable predecessor
number and exact 32-byte predecessor hash/state root. These are untrusted claims.
The first replayed block supplies its exact parent header; its coordinates and
hash/root must match Begin. A subrange uses its retained, fully replayed parent.

Finalize selects a nonempty retained range and exact terminal hash, with present
settlement calldata and blobs. Candidate ranges cover whole Sync-to-Sync
intervals. The batch contains exactly one nonzero root pin for the configured
rollup. This unsigned pin is an on-chain admission assertion, never authority
for replay or signing. The signed entry chain and validated whole-group
checkpoints determine which effects can be consumed by Core.

Actual-parent mode uses `blockNumber == uint64.max`, requires posting_context
and ends the complete L1 evidence chain at the exact named parent. The target is
the child's exact timestamp; actions require live timing. Historical mode uses
explicit nonzero B and forbids posting_context. Its chain ends at B, terminal
time is at most timestamp(B), and B must be strictly later than every relevant
source cutoff. Every cross-chain action is forbidden, including static, failed,
nested or reverted observations producing no L2 transaction.

The [experimental Hoodi profile](../../docs/runbooks/hoodi-syncblock-shift.md)
binds the same actual L1 parent and timestamp S. Live actions require E + 6 = S
for this fresh genesis only. The signer derives the activation and consensus
clock locally, requires both Amsterdam header fields and verifies the slot
against the timestamp. It hashes the complete header including the BAL hash.
L2 remains Osaka. Later slots permit only ordinary catch-up.

The manager checks actual inclusion facts: exact parent/time for actual mode,
or nonzero available blockhash with age 1..256 for historical mode. Network and
program configuration is bound through the registered vkey. The signer checks all internal
consistency and execution; it does not claim future inclusion or finality. Missing
or inconsistent evidence rejects without an RPC lookup or signing call.

### 5.2 Blocks and L1 evidence

New Block frames must extend the validated prefix with exact number/hash/parent
and a present witness. Full RLP identity and state continuity are checked before
ACK. Identical duplicates are idempotent; gaps/conflicts do not change progress.

`witness.headers` retains L2 ancestry. Dedicated `l1_headers_rlp` segments form a
single consecutive raw-header chain starting at the authenticated previous
history endpoint. Exact fork-aware RLP decoding, hash computation, consecutive
numbers, parent links and strictly increasing timestamps are mandatory. Headers
are individually bounded to 2048 bytes; aggregate quotas also apply. Every
produced bridge-only header remains required. Finalize verifies exact termination
at the chosen anchor and membership of every recorded origin in that ancestry.
A later eligible header does not invalidate an earlier recorded omission.

There is no separate provenance claim, canonical-state RPC, seed-history cache or
registration-to-tip scan. Execution facts remain separate from conditional
settlement authority. Core verifies the registered-key signature, then checks
signed entry roots and immediate-entry requirements during consumption.

## 6. Execution validation

The production backend is always the pinned in-process Stateless/Reth backend.
The operator-configured chain document determines fork rules and the EIP-155
chain ID; the Composer cannot override either.

### L1 history and synchronized PREVRANDAO

The shared schedule is `I = delta * k`, `T(n) = T0 + n * I` and
`U(T) = T + (q + 1) * delta`, with `0 <= q < k`. At U(T), transaction
zero MAY be `0x46 || RLP([version = 1, chainId, [[number, blockHash], ...]])`.
Exactly 1–64 positive, strictly increasing pairs must match checked L1 headers;
the selected endpoint timestamp is at most T. Stored gaps are allowed, but every
intervening produced header remains required for ancestry authentication.
The first import may publish the positive genesis reference itself; it cannot
regress below that reference. Later imports strictly advance beyond the stored
endpoint. Block zero is never stored. The engine derives SYSTEM_ADDRESS, history
destination, zero value, canonical `importL1Blocks` calldata and gas. There is no
sourceHash. Duplicate, misplaced, off-schedule, empty or noncanonical updates reject.

Omission leaves storage and origin unchanged, including eligible empty blocks,
and MUST independently validate inherited header/opcode PREVRANDAO. Before the
first import, public history is empty but execution inherits the configured
genesis reference. The genesis schedule fixes the phase; no empty imports advance
a cursor. The chosen source need not be the latest eligible header. Missing new
headers permits omission; missing evidence for an inherited or recorded choice
still rejects. Replay follows the block, never header arrival time.

The selected header's `prevRandao` MUST match both the L2 header and actual EVM
PREVRANDAO. Keep it and the origin until the next scheduled update, including
across Sync boundaries. The delay is a minimum age, not finality, freshness or
unpredictability. The sequencer may defer an otherwise eligible advance.

Pre-execution applies EIP-2935 parent history. Block finalization clears residual
protocol balances, preserving donations throughout ordinary execution.
Additionally, each complete cross-chain group clears SYSTEM/EEZL2 balances in its
terminating transaction's state delta, before its checkpoint: after a native
inbound delivery or the signed user following an outbound load. No cleanup occurs
between load and user, inside callbacks, after history or after unpaired ordinary
transactions. Included revert/halt receipts retain their status/gas and receive the
same cleanup; existing settlement failure rejection remains mandatory. Discarded
results/candidates commit neither cleanup nor cursor advancement. See the
[normative group rules](../../docs/proposals/native-system-transactions.md#complete-group-balance-cleanup).
These rules apply equally to full-block and selected-prefix Stateless execution;
no caller-provided boundary is permitted. Checkpoint-only root projection closes
a copy; it cannot replace validation of the actual terminal execution output.
The recorded history transaction then executes before applications. It preserves
the system nonce, has a successful receipt, zero fees and zero minted value, and contributes actual gas to the 30M block budget, capped at 2M gas.
Wrong code/state, duplicate/misplaced transactions, malformed hash lists,
wrong version/chain, conflicting imports, unexpected output/logs, revert or
budget exhaustion invalidate the block. The prover cannot substitute a hidden
call or silently repair the input. Prefix commitments include the transaction
exactly once and retain its bytes when reconstructing cross-chain groups.

The permanent contract stores every numbered hash from the configured starting
block to the recorded endpoint, including never-selected intermediate headers.
Absence rejects explicitly. Public V0/V1 operations carry the exact history
transaction in their ordinary prefix; it is not a cross-chain action and is
allowed in historical mode. EEZL2 native actions retain terminal-only framing
and all existing settlement authorization checks.

### 6.1 Decode and identity binding

For every admitted block, the backend MUST:

1. exact-decode the supplied consensus RLP with no trailing bytes;
2. match the decoded number and parent hash to the admitted claims;
3. recompute the block-header hash and match the admitted hash; and
4. recover every transaction signer using the configured fork rules, including
   the Homestead low-`s` rule when active.

Signer recovery alone is not execution validation.

### 6.2 Local checkpoint plan

Only the terminal block may request transaction-state checkpoints. For each
recovered terminal transaction define:

```text
system[i] = tx[i].type == 0x45
            && signer(tx[i]) == SYSTEM_ADDRESS
            && tx[i].to == EEZL2_ADDRESS
```

Let `p` be the first native transaction position (or the transaction count if
there are none). Ordinary positions before `p` are not action candidates. The
locally selected action checkpoint positions are:

```text
C = { i >= p | !system[i] || system[i + 1] || i is the last transaction }
```

An absent `system[i + 1]` at block end is treated as `true`. Thus an outbound
`[system-load, user]` pair ends at the user transaction, while a standalone
inbound system transaction ends at itself.

The Composer MUST NOT nominate checkpoint positions. The complete plan MUST be
derived before earlier blocks are replayed. The backend MUST return exactly the
requested positions in strict order. The replay plan additionally selects
`p - 1` when the ordinary prefix is nonempty and captures the empty prefix after
pre-execution changes. Close a disposable copy of each selected prefix by applying
block-finalization cleanup before hashing it. This independently derives B[0],
even for an empty ordinary prefix. It is kept separate from action checkpoints. Preceding blocks
MUST return no settlement checkpoints.

### 6.3 Stateless replay guarantees

For every block, successful Stateless validation MUST establish against the
supplied witness and configured chain rules:

- consensus/header validity;
- executable witness-backed pre-state;
- transaction execution and receipt results;
- the computed block hash;
- the computed post-state root and its header commitment; and
- any selected post-transaction state roots.

The pre-state root of each block after the first MUST equal the preceding
block's computed post-state root. This state-root telescope is an internal
execution-consistency check; state roots are not settlement commitments.

For every selected terminal transaction boundary, the signer MUST construct a
canonical prefix block header from the exact validated block, replacing the
transaction root, receipt root, logs bloom, gas used, state root, and blob gas
used with values independently derived for that prefix, including finalization
cleanup in its state root. The continuing EVM state remains unfinalized. Verify
the unmodified full-block execution output separately from any checkpoint-only
projection. The resulting header hash is the effect checkpoint. A final prefix MUST equal the validated full
block hash. Prefix commitments MUST reject nonempty withdrawals, ommers, or
EIP-7685 requests until their per-prefix post-block semantics are represented.

#### Supported prefix-commitment block profile

These restrictions apply to every L2 block, including empty ordinary blocks
and terminal blocks without effect-prefix checkpoints. The exact decoding and
receipt/state-root checks remain required.

- Osaka MUST be active from genesis; a later execution fork needs an explicit
  L2 lifecycle and activation rule before it can be enabled.
- The ommer list, difficulty and nonce MUST be empty or zero as applicable.
- The block gas limit MUST be 30,000,000. Ordinary and native transactions
  consume the same budget. The base fee uses the actual parent's gas usage
  with EIP-1559 elasticity 2 and denominator 50, starting at 1 gwei in genesis.
- EIP-4895 withdrawals MUST be present and empty. These validator withdrawals
  are unrelated to EEZ bridge or outbound ETH calls.
- `parentBeaconBlockRoot` MUST be present and zero. Execution MUST NOT call
  the EIP-4788 beacon-roots contract.
- EIP-7685 requests MUST be empty, committing SHA-256 of the empty byte string.
  Execution MUST NOT extract EIP-6110 requests or run the EIP-7002/7251 calls.
- L2 blob transactions MUST be rejected before replay. `blobGasUsed` is zero;
  standard parent-derived `excessBlobGas` stays zero from genesis.
- The real EIP-2935 parent-hash update MUST run before the first transaction in
  every block, including an empty block. Reusable execution snapshots include
  this update exactly once and remain before block finalization. Canonical
  prefix hashes close copies of those snapshots.

L1 source simulation and posting validation retain their own Ethereum/Gnosis
rules. No L2 placeholder field disables an L1 system call.

The validated window exposes:

- `window_pre_block_hash`: parent hash of the first validated block;
- `settling_pre_block_hash`: parent hash of the terminal block; and
- `window_post_block_hash`: validated hash of the terminal block.

These hashes bind ancestry and complete header commitments. They do not by
themselves prove that the first parent belongs to the live canonical chain.

### 6.4 Settlement evidence

From the validated block and receipts, the backend MUST retain:

- one receipt-success flag per transaction;
- one validated cross-chain `SYSTEM_ADDRESS` flag per transaction. History
  imports MUST have a false flag: they belong to the ordinary prefix despite
  using native system envelopes. Observation replay MUST use the same boundary
  as the ordinary-prefix commitment;
- every log emitted by `EEZL2_ADDRESS` whose first topic is the current
  `CrossChainCallExecuted` signature, ordered by transaction and log position;
  and
- the decoded event's `crossChainCallHash` and `callGas` when the complete log
  encoding is canonical.

A signature-matched but malformed or noncanonical event MUST remain an
observation without decoded fields. It MUST NOT be silently discarded.

Before settlement, a shared consuming check MUST bind one backend output to
each admitted block and verify block count, identities, hashes, exact RLP
transaction counts, receipt and sender-flag coverage, event coordinate bounds
and strict ordering, and checkpoint bounds/order. A backend that claims success
with malformed output is an internal failure, not an input rejection.

### 6.5 Derivable-operation reconstruction evidence

Successful Stateless replay additionally attempts
whole-block reassembly before discarding receipts and execution requests. The
parent is the exact ancestor consumed by replay, hash-bound to the child and
state-bound to the replay pre-state. Reth's pinned assembler takes the actual
execution inputs, replay receipts/requests/gas and independently recomputed
post-state root. Its complete canonical RLP MUST equal the accepted original.
The adapter forbids state-provider reads; it is not another execution backend.

Only this successful check constructs reconstruction evidence, bound to the
computed block hash at the consuming backend boundary. It retains the actual
beneficiary and extraData. Fixed fields and omitted timestamp/seed inputs remain
bound by the genesis profile, authenticated parent and canonical L1 context.
Unsupported shapes and failed reconstruction retain no such evidence; every
operations position MUST reject missing evidence. Reconstruction evidence does not authorize system transactions,
outbound observations, terminal effects, DA or signing.

## 7. Canonical batch and public-input profile

Before signing, the signer MUST independently reject every forwarded L1 call
whose destination is the configured deployed EEZ registry address. This includes
mutable entries, nested expected L1-to-L2 rows, and static-entry callback arrays.
The checked identity is the executing EEZ proxy under delegatecall, not its
implementation or the separate RollupX manager. This check does not depend on
Composer admission or L1 settlement rehearsal.

`Finalize.settlement.abi_calldata` MUST exact-decode as the current
`postAndVerifyBatch(ProofSystemBatchPerVerificationEntries)` ABI with selector
`0xe4a480e4`. Re-encoding the decoded argument MUST reproduce every byte after
the selector. Alternate, partial, or trailing encodings MUST be rejected.

Canonical decoding establishes byte identity only; every decoded claim remains
untrusted until the corresponding gate below succeeds.

The decoded batch MUST satisfy all of these profile rules:

1. `proofSystems` contains exactly the configured proof-system address.
2. `rollupIdsWithProofSystems` contains exactly one item with the expected
   rollup ID and `proofSystemIndexes == [0]`.
3. `expectedRootPerRollup` contains exactly one nonzero pin for the configured rollup,
   authorized against the predecessor or replayed whole-group checkpoint.
4. Every mutable entry has `destinationRollupId == expected_rollup_id`.
5. Every static entry has the canonical supported shape, targets the expected
   rollup, and contains exactly one pin for that rollup.
6. `immediateStaticEntryCount == 0`.
7. `immediateEntryCount` equals the complete leading run of mutable entries
   whose `proxyEntryHash == 0`.
8. `blockNumber` selects actual-parent (`uint64.max`) or explicit nonzero historical B,
   with the distinct evidence/action rules in section 5.
9. `bindMsgSenderInPublicInput == false`.

`blobIndices` is checked together with the mandatory physical DA carrier in
section 11 and MUST equal `[0, 1, ..., blob_count - 1]`.

`proofs` is not inspected and is absent from the public-input hash. The caller
is responsible for inserting the returned signature into the correct proof
carrier and satisfying the on-chain `proofSystems.length == proofs.length`
requirement.

This profile requires the original Core Rollup context and network-bound
registered key in section 12. Changing actual-parent coordinates requires new
Finalize evidence. Historical reuse requires an available unchanged anchor,
valid key and signed settlement, and Core entry eligibility.

## 8. Block-hash commitment chain and effect binding

### 8.1 Commitment chain

The batch MUST contain at least one mutable entry. Every entry MUST contain
exactly one `RootUpdate` and that update's `rollupId` MUST equal the expected
rollup ID.

For entries `E[0..n)` with updates `U[0..n)`, the signer MUST require:

```text
U[0].currentRoot == window_pre_block_hash
U[i].currentRoot == U[i - 1].newRoot       for every i > 0
U[n - 1].newRoot == window_post_block_hash
```

The ABI retains the historical `RootUpdate`, `currentRoot`, and `newRoot`
names, but these `bytes32` values are block hashes in this profile. The checks
bind the continuous Composer claim to validated endpoints. Interior `newRoot`
values are bound to prefix-block hash checkpoints and their persistent
carriers below. Every static-entry pin MUST equal the commitment live at that
call's exact FIFO position.

### 8.2 Terminal-block framing

Every preceding block MUST contain neither:

- a native transaction of reserved type `0x45`;
- a transaction recovered from `SYSTEM_ADDRESS`; nor
- an observed EEZL2 outbound event.

In the terminal block:

- a transaction recovered from `SYSTEM_ADDRESS` MUST target `EEZL2_ADDRESS`;
- every such transaction MUST have a successful receipt; and
- a system-to-EEZL2 transaction beginning with selector `0xc3fb5f3d` is an
  inbound candidate even when the remainder of its calldata is malformed.

The number of effect-shaped entries after the anchor MUST equal the number of
locally derived candidate positions `C`. Lookup-only entries consume no
candidate. Effect claims and candidates are joined in order; skipping,
duplicating, or reordering either side MUST fail.

A candidate is classified from execution as:

```text
inbound  if its ending transaction is recovered from SYSTEM_ADDRESS
outbound otherwise
```

The claimed entry at the same position MUST have the same direction.

### 8.3 Entry classification

Every item in `entries` MUST be an anchor, a mutable effect, or an exact
lookup-only inbound entry. An outbound or applying inbound effect MUST be
successful. A lookup MAY report failure with nested callbacks, provided the
complete table is bound to native semantics and independently replayed as
specified in section 11. A successful lookup MUST have empty callback and
reentrant tables: its predicted source-frame rollback is not enforced by L1
and cannot authorize persistent callbacks without a canonical L2 transition.
A callback-free, zero-value lookup authenticates the observed target outcome;
it does not establish that an L2 transaction committed or that the enclosing L1
caller will revert at inclusion. Applications MUST NOT treat such a return value
as evidence of canonical L2 effects. Failed mutable nested rows retain their complete
reverted execution traces.
A mutable failure MUST bind the independently recomputed reverted execution
hash; a terminal static failure MUST carry the empty callback hash (zero).
Static callback result commitments MUST include both success and exact output,
and repeated identical callback lookups MUST agree on both. Successful mutable rows MUST have a zero
reverted hash. Every flat call, including calls in row sub-arrays, MUST have
`gas == 0`. A static call MUST carry zero value. A static call's descendants
MUST remain static; each pending read binds its own callback fold as described
in sections 10 and 11. A call MAY start a source rollback window by setting
`revertNextNCalls` to the number of consecutive calls in that window, including
itself. The window MUST fit in its current call array. Nested windows MUST be
properly contained; crossing windows are invalid.

The leading entry is a canonical anchor only if:

- `proxyEntryHash == 0`;
- `l2ToL1Calls` is empty;
- `destinationRollupId` is the expected rollup;
- `returnData` is empty; and
- `rollingHash` equals the L1 entry seed over its sole root update and a zero
  proxy hash.

Every later entry MUST be one of:

- **outbound:** `proxyEntryHash == 0` and a nonempty top-level
  `l2ToL1Calls` array; or
- **inbound effect:** `proxyEntryHash != 0`, successful, and exactly bound to a
  replayed L2 system transaction; or
- **inbound lookup:** `proxyEntryHash != 0` and a zero-value no-op root update.
  Empty callback tables additionally require the exact L1 seed for that proxy
  hash and current root. Nonempty callback tables require complete native
  semantic binding and authenticated observation replay.

Classification deliberately does not infer nested execution from one entry
alone. Sections 9 and 10 bind every effect to its exact complementary L2
execution table and reject extra roots, rows, or flat calls. Section 11 binds
lookup results and any source-reverted nested messages to the signed native
semantic blob. Lookup entries have no canonical L2 transaction; mutable
lookups derive a complementary scratch table from the bound native actions.

A second anchor or any other shape MUST be rejected.

The anchor's `etherDelta` MUST be zero. If no effects exist, the anchor alone
covers the complete window transition.

For every effect at candidate position `C[i]`, the backend checkpoint MUST
target `C[i]`. Immediate outbound commitment updates retain the following
persistent-carrier rule, because a failed immediate L1 entry would roll back
its root update together with the intentionally reverted call:

- a leading run of failed effects is carried by the successful anchor, whose
  `newRoot` equals the last checkpoint in that run;
- every successful effect carries its checkpoint and every immediately
  following failed effect checkpoint, so its `newRoot` equals the last such
  checkpoint; and
- every failed effect uses the root already persisted by that carrier, making
  its own stitched update a no-op (`currentRoot == newRoot`).

With no leading failures, the anchor's `newRoot` equals
`settling_pre_block_hash`. With no failures, every effect directly carries its
own computed prefix-block hash. Inbound lookups are not effects and never
participate in this carrier rule.

## 9. Inbound authorization

An inbound candidate is authorized only if all rules in this section pass.

### 9.1 Executed L2 transaction

The system transaction MUST have succeeded and its calldata MUST be the exact
canonical encoding of current `executeIncomingCrossChainCall`, selector
`0xc3fb5f3d`.

The decoded call MUST satisfy:

- `_entries` contains exactly one L2 mutable entry;
- `_staticEntries` is empty;
- that entry contains exactly one `incomingCall`;
- entry `success == true`;
- native transaction value equals the checked sum of every flat incoming call
  and every incoming sub-call in that entry's expected-outgoing rows;
- every `expectedOutgoingCall` and every call in its `incomingCalls` sub-array
  has the supported mutable shape from section 8.3;
- the first inner call has `sourceRollupId == 0`, and its target, value, data,
  source address, and source rollup are the canonical inbound identity; and
- that inner call has `isStatic == false` and `gas == 0`; because the entry has
  one root call, its `revertNextNCalls` MUST be either zero or one.

The signer MUST recompute the common mutable call hash with source rollup `0`
and target rollup `expected_rollup_id`. The hash MUST be nonzero and equal the
L2 entry's `proxyEntryHash`.

The complete L2 entry is retained as the target-side table. Its rolling hash,
rows, position keys, outcomes, and calls are verified recursively with the L1
source entry in section 9.2.

### 9.2 Claimed L1 entry

The corresponding batch entry MUST:

- target the expected rollup;
- have `success == true`;
- carry the recomputed nonzero call hash as `proxyEntryHash`;
- carry exactly the L2-observed root outcome; and
- pair with the executed L2 target table under the recursive verification
  below.

Starting from the L1 root-update seed and the L2 proxy seed, the signer MUST
inverse-execute both tables. Mutable lookups MUST select the first matching row
at or after the live cursor, advance that cursor, and restore it when the frame
reverts. Each row key MUST equal
`keccak256(sourceCallHash || currentDestinationRollingHash)`. Verification MUST
apply the exact `CALL_BEGIN`, `NESTED_BEGIN`, `CALL_END`, and `NESTED_END`
transitions and account for every row and complete callback array. Row coverage
is not a consumption cursor: reverted mutable calls and static reads may reuse
rows. Both final rolling hashes and every nested outcome MUST match.

Static lookups MUST scan from the unchanged mutable cursor, recompute each
candidate's callback-result commitment, and select the first matching candidate.
A later read MAY reuse an earlier candidate, including one skipped by an
intervening read after local writes. V0 construction retains one row per observation. V1 construction reuses a completed
reentrant static candidate only when its position key, complete callback array, callback-result
commitment, success and return bytes match, and the row is at or after the live
mutable cursor. Every read remains in the independently validated semantic stream. Coverage may match one byte-identical row per validated read. During one pending read, both host hashes
and cursors are fixed; verification MAY memoize recursively checked `(chain,
position key)` resolutions within that read. It MUST discard that memoization
before a subsequent direct call changes the host position. Cyclic resolution
graphs and depth beyond the supported nesting bound MUST reject; shared
subgraphs MUST NOT cause exponential verification work. A memoized resolution
MUST retain its maximum descendant depth and recheck it against the current
prefix; reaching a cached suffix through a longer path MUST NOT bypass the bound.
Only a successfully
resolved candidate and its checked callback graph establish row coverage.
Independent execution and semantic observation replay remain required; table
resolution alone does not establish that cached results are authentic. The update's `etherDelta` MUST equal the sum
of surviving L1-to-L2 values minus surviving L2-to-L1 values, within the
`int192` range. Failed frames and enclosing rollback scopes discard all their
nested transfers, including successful descendants.

Every L2-origin call recomputed from an inbound nested pair MUST have one
matching current six-field `EEZL2.CrossChainCallExecuted` event in the inbound
system transaction, in execution and receipt-log order. The event's `callGas`
MUST be zero, no matching event may remain unclaimed, and no L2-origin call may
use `SYSTEM_ADDRESS` as its source.

There MUST be exactly one canonical inbound candidate for every claimed inbound
effect and no unclaimed inbound candidate.

## 10. Outbound authorization

All outbound effects MUST precede all inbound effects.

Native semantic reconstruction MUST reproduce one canonical L1 host per L2
user transaction, covering its complete source load. Splitting that host into
several settlement entries is not an accepted native semantic encoding. The
effect-binding and recursive table validators can represent host slices, but
their success alone does not authorize signing.

An outbound candidate transaction MUST be immediately preceded by a canonical,
successful `SYSTEM_ADDRESS` call to `loadExecutionTable` containing
one or more L2 source entries. Its native value MUST equal the checked
`committed_l2_table_value` of its mutable sources, which includes value-bearing
callbacks in reentrant rows; static sources commit no value. An outbound load is
therefore not necessarily zero-value
([native funding](../../docs/proposals/native-system-transactions.md)).
A group MAY contain only mutable sources,
or static sources interleaved with mutable roots in one outbound host.
A multi-root host containing static sources MUST cover the complete load and
user transaction, including nested callbacks. Failed mutable roots and complete
root revert spans are permitted only with the same independent cursor, hash and
effect rollback checks as mutable-only groups. A restored cursor MUST resolve
the same complete source program; static reads never advance that cursor.

The load serializes mutable sources first, then static sources. Verification
MUST traverse the host's original call order, advancing the mutable cursor only
for mutable roots and matching static roots against their static source order.
Every source row MUST be accounted for exactly. Static sources use the native
L2 ABI (without L1 routing or root-pin fields). A static source MAY carry
`incomingCalls`: the callbacks to L2 made by the L1 target of the read. Each
MUST be static, with zero value, zero gas and no revert span, and a source
without callbacks MUST have a zero rolling hash. While verifying the static
root, each callback MUST resolve a host row at or after the unchanged mutable
cursor, allowing reuse; its position key is
the callback's hash and the host rolling hash after the root's `CALL_BEGIN`
(static rows do not advance it). A row MAY return or revert. Its static
sub-calls recursively resolve further source pool entries at the same mutable
cursor. Their untagged result fold MUST equal the row's
`revertedOrStaticRollingHash`; an empty callback list requires zero. Every
recursive source entry and host row MUST be consumed by this verification,
including exact call identities and outputs. The untagged static fold of the
rows' results MUST equal the source's `rollingHash`. L2 executes the callbacks
and checks that fold, so the values L1 returns are the values L2 computes.
Repeated callback candidates with the same position key and callback hash MUST
carry identical success and output. Candidates with different callback hashes
may represent different local states. The check spans the complete host,
including different pending read frames. Mixed groups may also contain mutable
callback rows, verified under the same recursive cursor and rollback rules. Each `expectedEntryIndex` MUST equal the mutable
cursor independently reconstructed at that root in the host's call order. The
complete `(expectedEntryIndex, proxyEntryHash, rollingHash)` lookup key MUST have identical
success and return bytes wherever repeated. Different positions MAY carry
different results for the same hash. Local writes without successful mutable
cross-chain consumption do not advance this cursor; different results at one
position require distinct callback-result commitments. Static rows do not advance
the mutable cursor. A recursive static pool belongs to one complete signed load;
the number of pool entries need not equal the number of top-level host calls.
The full position-bearing static ABI MUST be reconstructed from authenticated
native-blob semantics and compared with the executed load table. An L1-shaped
projection that drops the position MUST NOT authorize signing or replay.

For mutable-only groups the existing cursor/revert verification remains in
force. Every committed mutable L2-to-L1 call recomputed from the group MUST
have one matching current six-field
`EEZL2.CrossChainCallExecuted` event at the candidate transaction, in execution
and receipt-log order. Every matching EEZL2 event in the terminal receipts
MUST be claimed exactly once; malformed, missing, reordered, or extra
observations MUST fail.

Event consumption MUST use the independently verified number of committed
L2-origin calls. Source-table root/cursor counts MUST NOT be used as receipt
event counts: one nested root can emit multiple events, and a reverted call
can emit none. Host verification must account for every event in order without
reusing it or leaving trailing observations unclaimed.

The event's `callGas` MUST be zero. The batch entry MUST:

- target the expected rollup;
- contain one or more root `l2ToL1Calls`; hosts MAY contain valid mutable or
  static nested rows for multiple roots, subject to the supported recursive profile;
- use `proxyEntryHash == 0`;
- have `success == true`; and
- carry only calls and rows in the supported mutable shape from section 8.3.

Every L2-origin call source address MUST NOT be `SYSTEM_ADDRESS`.

The signer MUST verify each L1 host and its exact consecutive slice of the
loaded L2 source table with the same recursive inverse execution defined in
section 9.2. Each L2-origin source hash uses target rollup `0` and zero
`callGas`; mutable-call hashes MUST equal the ordered event hashes. Static roots
MUST contribute to the host rolling hash but MUST NOT require receipt events
or contribute transferred value. The update's
`etherDelta` MUST equal surviving L1-to-L2 value minus surviving L2-to-L1 value
across all roots covered by that host, within the `int192` range. Every failed
frame or enclosing rollback scope discards its complete descendant effects.

### Fresh-network profile boundary

The baseline manager/genesis profile remains required. This extension preserves
its signing domain 7 and registered verification key; it requires no contract,
genesis or datadir replacement. RPC validation version 9 and capability profile 2
identify the extended runtime contract before proving. Upgrade Composer, signer
and followers together and discard old sessions; older lookup requests may need
additional manager witnesses. Preserve the version-selected static row
layout so baseline-supported historical tables still bind exactly. Coverage of
a repeated static row requires an actual read of a byte-identical validated
program; extra, unselected or differing rows remain invalid. Baseline terminal failed
attempts also retain their serialized source slots even though the runtime cursor
rolls back; each identical slot requires a corresponding verified invocation.
Construction preserves first-match slot order; it does not reorder earlier
programs to make a later outcome reachable. For example, `B succeeds in a reverted
scope; A fails; B succeeds; A succeeds` is unsupported when the last A selects the
cached failed A. A different prearranged table could express that sequence, but
this builder rejects it instead of silently changing historical slot order.
Old followers cannot
replay newly admitted shapes.
No live migration of a pre-baseline network is established by these tests.
Configuration and wire inputs must match the runtime identity. Restart may require client
resubmission because queue ownership remains in memory; this feature does not
add durable request recovery or change retry attribution.

The destination manager remains forbidden for supported cross-chain calls;
static-callback, grouped/reverted-call and position-bound static-entry rules
above remain in force. Their existing security checks are not relaxed by either
anchor mode.

Upstream prose in `STATIC_ENTRY.md` and parts of the core specification still
describes hash-only matching; pinned `IEEZL2.sol`, `EEZL2.sol` and
`EEZL2StaticCursor.t.sol` establish the position-bearing contract implemented
here. The discrepancy is recorded in the [port proposal](../../docs/proposals/l2-static-execution-position.md).

## 11. Data-availability and Sync-block verification

New production uses direct RollupX V1 (`0x01`); readers also accept V0 (`0x00`)
under the [wire and action contract](../../docs/proposals/native-system-transactions.md#direct-v0-wire-contract).
Both use identical columns. The authenticated version selects static table
construction: V0 retains one row per observation; V1 reuses complete reentrant static candidates. Static pool allocation is unchanged.
There is no heuristic fallback or normalization of supplied tables. Historical V0
replay MUST reproduce its original table and native transaction bytes. Upgrade
readers and signers before enabling V1 producers; old readers reject V1. After V1
inclusion, rollback requires a V1-capable reader. No genesis/database migration
is required. The RPC capability profile remains a separate namespace.

The count, beneficiary and extraData columns cover every position, including the
terminal. Every pure transaction is carried as exact EIP-2718 bytes with a
positive u32 length. Pure counts are limited to 16,383 per position; total block
count uses the full u32 range subject to complete Sync intervals and configured
replay quotas. Empty runs still execute every block. Fixed headers, timestamps,
RANDAO and outputs are independently derived under sections 6 and 7.

There are no sidecar, group-size or checkpoint arrays in operations. The enclosing
native semantic stream supplies exact origin transactions and whole call trees,
including supported static and rollback regions. Checked reconstruction derives
all tables and outbound groups and binds them to settlement authorization. No
missing, reordered, unused, byte-different or unsupported action can be normalized
into a valid candidate.

Both versions MUST cover exactly the independently replayed window. Published metadata and
ordinary transaction bytes MUST match every block's reconstruction evidence. For
the terminal, operations contain the ordinary prefix, including the recorded history
transaction, before its first EEZL2 native action. The remaining actions MUST reconstruct byte for byte to the exact
validated suffix. B[0] includes the ordinary prefix and its recorded history
updates; it is a terminal-height block hash, not the H-1 parent hash.

Native reconstruction uses the fixed contract:

```text
type         = 0x45
sender       = 0xfffffffffffffffffffffffffffffffffffffffe
signature    = none
target       = EEZL2_ADDRESS
chain id     = operator-configured L2 EIP-155 chain ID
gas price    = 0, including nested execution
gas limit    = min(16_777_216, block gas limit - preceding cumulative gas), metered
rollup id    = expected_rollup_id
sourceHash   = independently recomputed occurrence identity
system nonce = neither checked nor changed
```

The canonical order is:

```text
[outbound load 0, outbound user 0,
 ...,
 outbound load K-1, outbound user K-1,
 inbound delivery 0,
 ...,
 inbound delivery M-1]
```

Each sourceHash uses the L2 EVM chain ID, authenticated intended L1 parent and
zero-based complete-group ordinal in the full terminal Sync block, under the
single `SOURCE_ENTRY_V1` ABI formula in the native specification. One outbound
load/user group counts once, even with static roots, callbacks or an included
reverted user; each applying inbound delivery counts once. Ordinary/history
transactions, anchors and inbound lookups without a native transaction do not
count. Derive ordinals from the complete semantic/execution stream before any
partial-consumption filtering. Preserve whole-prefix/checkpoint and signed-root
validation: no Composer-supplied offset is authoritative, and no new post/reproof
resets the count. A complete
outbound bracket has one load followed by the exact signed origin, with callbacks
inline in the source table. Each load/delivery value equals the checked sum of
its committed L2 incoming calls, including nested callbacks. The reconstructed
suffix length and every raw transaction byte MUST equal the validated
terminal block after its published ordinary prefix.

With no authorized effects, no Sync sequence is reconstructed.

The payload is transported only through native blobs. `batch.callData` MUST be
empty, at least one physical EIP-4844 blob MUST be supplied within the trusted
L1 profile's allowance at `post_batch.posting_context.target_timestamp`, and
`batch.blobIndices` MUST be exactly the ordered identity selection
`[0, 1, ...]`. Missing blobs and calldata-only batches are rejected.

The blobs MUST decode as the EEZ version-`00` message stream containing exactly
one leading `ChainOperation(expected_rollup_id, payload)`, zero or more complete
`InitiateCrossChainTransaction` … `FinishCrossChainTransaction` brackets, then
exactly one `CloseBlobStream`, with canonical field-element packing and zero
padding. The transaction brackets use the protocol-native `Call`, `StaticCall`,
`ReturnSuccess`, `ReturnFail`, `Snapshot`, and `Revert` messages. Carrier markers
cannot appear inside the semantic section. Calls with nonzero `gas` are rejected
because this deployment pins manager `useGasLeft = false` and supports only the
zero-gas table identity.

The signer decodes each semantic transaction back into the production call
forest and materializes it with the same table builder used by the Composer.
For every L2-origin transaction it requires:

- origin chain equal to `expected_rollup_id`;
- `tx_data` byte-for-byte equal to the positioned signed user transaction in
  the validated Sync block;
- the exact authorized L2 source and callback sidecars; and
- the exact authorized L1 settlement host entries. The signer copies only the
  independently authorized `rootUpdates` into the materialized table, runs the
  production symbolic trace finalizer, and then requires byte-for-byte equality
  of every root-dependent rolling hash, nested position key, destination, and
  remaining entry field.

All remaining semantic transactions MUST originate on L1. Their aggregate L1
source entries are finalized from independently authorized `rootUpdates` and
MUST byte-for-byte reproduce every authorized inbound entry; their L2 target
sidecars MUST likewise reproduce every authorized inbound delivery, with no
extra or foreign-chain target. Top-level L1 static transactions have no mutable
L2 delivery; their materialized L1 static-pool entries receive only the
independently validated FIFO-position root pins and MUST byte-for-byte reproduce
`postBatch.staticEntries`, including the `l2ToL1Calls` and untagged rolling hash
of any static callbacks to L1. Replay of such a read executes its L2 target at
the pinned prefix and answers each authorized-proxy dispatch only if it is the
next semantic callback, with the same caller, target and calldata, in a static
frame, with zero value. It returns or reverts with the callback's claimed output
according to its committed success bit, without
charging gas, as live simulation does. Any other dispatch, or a callback that is
never made, rejects the request. A recursive L1-origin static read has a separate
source pool entry and observation for each read back into L2. All pin the same
live prefix because static execution cannot change L2 state. Each observation
answers only its immediate L1 callbacks; deeper L2 reads MUST independently
re-execute against that prefix, and none may be omitted. The callback results themselves are enforced
on L1 (section 1.1).

For a mutable lookup, derive one complete L2 delivery table and its checked
funding from the bound native action subtree using the shared materializer.
Execute it through the authenticated L2 manager using the native system
transaction type and native gas cap, without committing its state. Manager
validation MUST succeed. Independently capture the root target frame selected
by exact proxy caller, target, calldata and value, and compare its success bit
and exact output to the claim. A manager validation revert MUST NOT count as
the target's claimed revert. Missing target execution, malformed tables, missing
witness data and third-chain execution MUST reject before signing. Callback
results supplied by the table remain bound to the source execution enforced on
L1. The source-visible outcome and the scratch delivery's completion status are
separate; a failed target may have a successfully validated scratch delivery.

Rollback confined to one root's subtree uses this discarded replay. For a
source rollback spanning multiple root calls, derive the observation ranges
from the bound native action spans, including static observations in their
original order. Ranges MUST remain at one canonical prefix and be properly
nested. Execute observations in a separate disposable state overlay; retain
mutable writes while a source rollback scope is open, restore the corresponding
snapshot at each scope end, and discard the overlay before canonical execution
continues. Reads MUST still reach the witness recorder. No temporary write may
enter canonical state. Source transactions with adjacent observations MUST NOT
share writes beyond their derived rollback scopes.

For each L1-origin semantic transaction, top-level source actions are projected
in their original order. A successful mutable action advances the live root to
its independently replayed transaction checkpoint only when its source frame
also commits. A failed destination call, or a call covered by a later source
frame revert, is lookup-only: it has no L2 delivery, a zero-value no-op root
update, and retains the signed return or revert data for the L1 caller. A static
action likewise creates no L2 transaction and pins the root live at its exact
position. Root-only entries are valid only for the leading anchor; no trailing
entry may advance the commitment without an executed effect. Every deferred
entry and static entry MUST be consumed exactly once by this schedule, with no
reordering or remainder.

An L1-origin transaction's `tx_data` MUST be empty; any other value is rejected.
The originating L1 transaction is not part of any L2 block, is not in the Prove
request, and is already published on L1, so a copy in the blob could never be
bound to anything. (The blob format leaves the field chain-defined; this
deployment defines it as empty for an L1 origin.) This signer validates the
`postBatch` transaction and L2 window but does not execute the later L1 user
transactions in the atomic bundle. Consequently, the aggregate effects are
exact, but L1 semantic transaction boundaries and the relative ordering of
transactions that land in different mutable/static pools are descriptive rather
than independently authenticated by this signer.

The signer recomputes every KZG versioned hash from physical blobs. Mixed,
missing, surplus, reordered, malformed, wrong-rollup, semantically unbound, or
oversized blob carriers MUST be rejected.

## 12. Public-input recomputation

Let `H = keccak256`. Solidity ABI rules are normative.

For every mutable entry:

```text
entryHash[i] = H(abi.encode(batch.entries[i]))
staticEntryHash[i] = H(abi.encode(batch.staticEntries[i]))
```

For the supported profile:

```text
staticEntryHashes = ordered staticEntryHash values
blobHashes        = versioned hashes selected by the canonical identity
                    blobIndices
customData        = exact Core Rollup context below
customDataHash    = H(abi.encode(uint64(expected_rollup_id), customData))
customDataHashes  = dynamic bytes32[] containing only customDataHash
boundSender       = address(0)
```

The context is the original Core Rollup pair:

```text
actual = abi.encode(uint256(inclusionTimestamp), bytes32(parentHash))
history = abi.encode(uint256(0), bytes32(blockhash(B)))
```

[`ProofContext`](../eez-protocol/src/l1_history/context.rs) mirrors the unchanged
[`Rollup`](../../eez-core-protocol/src/rollupContract/Rollup.sol). The network profile and
registered vkey use the exact preimages in
[VALIDATION_IDENTITY.md](../eez-control-rpc/VALIDATION_IDENTITY.md).
Signer startup checks the configured vkey against its independently loaded
profile, registry, proof system and signing address. No on-chain profile storage
or period-specific rule hash is required.

Each header is validated under its own rules. Historical proofs may cross known
compatible L1 transitions. Their blob count is bounded by the largest configured
allowance; L1 and followers enforce the containing block's actual allowance.
Actual-parent proofs use the exact target's blob rules. Before an incompatible
program/rule change, operators must revoke or replace the registered key/proof
system; stopping signers alone does not invalidate earlier signatures.

The shared input is:

```text
shared = H(
    abi.encode(entryHashes)
 || abi.encode(staticEntryHashes)
 || abi.encode(blobHashes)
 || H(bytes(""))                 // batch.callData is profile-pinned empty
 || abi.encode(customDataHashes)
 || packed_address_20_bytes(boundSender)
)
```

The sole proof-system accumulator is:

```text
acc = H(abi.encode(
    bytes32(0),
    uint64(expected_rollup_id),
    bytes32(configured_vkey)
))
```

The signed digest is:

```text
publicInputsHash = H(shared || acc)
```

where `shared || acc` is the 64-byte packed concatenation.

The computation MUST return exactly one hash. The Composer-supplied hash MUST
not participate.

### 12.1 Fields not bound by the digest

The full mutable and static entries and selected physical blob contents through
their KZG versioned hashes are bound as above. Empty `callData` is profile-pinned
and its empty hash remains part of the on-chain formula. The following
batch carriers are not directly included in the digest:

- the literal `expectedRootPerRollup` array (Core checks it as an unsigned
  admission assertion; signed entry roots are checked independently);
- `immediateEntryCount` and `immediateStaticEntryCount`;
- proof-system contract addresses;
- proof bytes; and
- the literal `blockNumber`, `blobIndices`, and
  `bindMsgSenderInPublicInput` carriers.

The selected mode/anchor determines the context. Accepted-root advancement alone
does not expire a signature; complete entry eligibility still applies. The signer checks the carriers against section 7
before hashing, and the manager independently supplies actual context values. The configured
proof-system address is also checked before signing. Those checks constrain
what the signer accepts, but they do not add the omitted carriers to the
signature preimage.

## 13. Attestation

Only the complete validation-and-settlement pipeline may construct an
attestable hash. A helper that merely decodes a batch or recomputes a profile
hash MUST NOT be able to invoke the production attester.

The signer signs the raw 32-byte `publicInputsHash` using secp256k1 ECDSA:

- no EIP-191 prefix;
- no EIP-712 domain;
- no additional chain, contract, or request domain separator;
- canonical low-`s`; and
- `v` normalized to `27` or `28`.

The signature is exactly 65 bytes:

```text
r[32] || s[32] || v[1]
```

The response contains the locally recomputed 32-byte hash and that signature.
It MUST NOT return the Composer-supplied hash.

## 14. Public failure behavior

The service MUST fail closed. Internal diagnostics may be detailed, but public
messages SHOULD remain stable and must not expose secrets.

| gRPC code | Principal cases |
| --- | --- |
| `InvalidArgument` | Malformed stream structure; invalid widths or bounds; noncanonical/invalid PostBatch calldata; malformed or trailing DA payload. |
| `FailedPrecondition` | Rollup identity mismatch; Stateless input rejection; unsupported batch profile; state/effect/inbound/outbound/DA/native-blob-semantic rejection. |
| `Unavailable` | Another request is active. The same complete request may succeed after the active request releases the slot. |
| `ResourceExhausted` | A decoding, block, byte, or witness-item limit was exceeded; or block-vector storage could not be reserved. |
| `DeadlineExceeded` | Stream idle timeout or absolute request deadline. |
| `Cancelled` | Cooperative stop after request cancellation. |
| `Internal` | Backend-success output violates its contract; local invariant failure; impossible public-input computation/cardinality; reconstruction failures attributable to already validated internal evidence; signing failure. |

A malformed candidate that could otherwise disappear from consideration MUST
be retained and rejected at its authorization gate.

### 14.1 Actionable failed preconditions

A `FailedPrecondition` response MAY carry one protobuf-encoded `ProveFailure`
in the gRPC status-details field when the validated execution identifies one
cross-chain candidate that the Composer can safely remove. The status code,
not the details payload, remains authoritative for retry classification.

`ProveFailure.actionable_failure` has exactly two supported variants:

- `OutboundFailure` identifies the original signed L2 user transaction by its
  zero-based index in the terminal Sync block and its canonical 32-byte
  transaction hash. When the preceding synthetic load transaction reverted,
  the failure still identifies the paired user transaction; rebuilding the
  Sync block regenerates or removes both halves together.
- `InboundFailure` identifies the claimed effect by its zero-based index in
  `PostBatch.entries` and the 32-byte keccak hash of that entry's canonical ABI
  encoding. The original signed L1 transaction is not present in the proof
  request, so the Composer MUST resolve it through the request-local
  entry-to-held-transaction mapping retained during composition.

The signer MUST attach an outbound detail only when validated terminal-block
execution safely identifies the original user transaction: a reverted
canonical synthetic load/user pair, or a positioned outbound observation
failure attributable to the user transaction. It MUST attach an inbound detail
only for a positioned inbound delivery transaction that reverted. Structural,
ordering, envelope, claim-only, missing-candidate, extra-observation, DA, and
state-chain failures MUST remain non-actionable even when their diagnostic
contains an index. A mismatch between a claimed entry's call hash and an
execution observation is claim-only in both directions and MUST remain
non-actionable.

Before changing pool state, the Composer MUST verify both fields against the
exact rejected request: index and transaction hash for outbound, or index and
canonical entry hash for inbound. Empty, malformed, unknown, wrong-width, or
mismatched details MUST be handled as an ordinary non-actionable rejection.
The Composer MUST NOT retry an unchanged request after an actionable failure.
It MAY remove the resolved held transaction and its same-sender,
same-direction nonce suffix, then rebuild and submit a smaller batch within the
remaining slot budget. This recovery does not authorize bisection or eviction
for failures that carry no valid typed detail.

The index-and-hash checks bind an actionable detail to the rejected request;
they do not independently prove that the reported execution failure occurred.
The Composer therefore trusts its configured prover not to falsely attribute a
failure. A buggy or compromised prover can cause valid held transactions and
their nonce suffixes to be evicted, requiring users to resubmit. Authenticating
the Composer-prover transport prevents response injection but does not remove
this configured-prover trust.

## 15. Conformance and change control

Changes to the ABI, selectors, call-hash formulas, rolling-hash formulas,
public-input formula, system-transaction bytes, checkpoint semantics, or
supported profile are security-sensitive.

A compatible implementation MUST test at least:

- every stream ordering, identity, and quota boundary;
- strict chain-document parsing and secret redaction;
- exact RLP identity/hash binding and backend-output association;
- checkpoint selection, returned positions, and roots;
- canonical PostBatch decoding and every profile pin;
- state-chain endpoints, continuity, effect count/order/kind, and checkpoints;
- inbound outer/inner equality, call hash, rolling hash, nested outbound
  events, value, and canonical calldata;
- outbound event provenance, canonical encoding, zero-`callGas` hash, L1
  rolling hash, ordering, source, and value;
- exact DA projection, sidecars, and mixed Sync-block reconstruction;
- actionable outbound/inbound failure attribution, reference validation, and
  non-actionable fallback;
- public-input vectors against the pinned Solidity formula; and
- raw-digest ECDSA recovery, low-`s`, and `v` encoding.

The root Kurtosis gate MUST also observe at least one successful signer
attestation and one node-side acceptance of a remote attestation while running
the inbound, outbound, and mixed settlement modes. A wave-only success is not
sufficient end-to-end proof evidence.

Current native-v1 captures and portable v2 transcripts are required for positive
settlement evidence; exact fixture provenance and executed checks are recorded in
[the current treasury/RPC audit](../../docs/audits/2026-10-24-fee-vault-rpc/README.md).

Updating either pinned external revision MUST include:

1. review of its source diff and security invariants;
2. updates to the shared Rust ABI/hash mirrors;
3. independent vectors or contract differential tests;
4. signer unit, integration, clippy, documentation, and end-to-end tests; and
5. an explicit review of this document's attestation and non-claim boundaries.

## Annex A. Current ABI surface

Field order and integer widths are part of the ABI.

```solidity
struct RootUpdate {
    uint64 rollupId;
    int192 etherDelta;
    bytes32 currentRoot;
    bytes32 newRoot;
}

struct ExpectedRootPerRollup {
    uint64 rollupId;
    bytes32 root;
}

struct L2ToL1Call {
    uint16 revertNextNCalls;
    bool isStatic;
    uint64 gas;
    address sourceAddress;
    uint64 sourceRollupId;
    address targetAddress;
    uint256 value;
    bytes data;
}

struct ExpectedL1ToL2Call {
    bytes32 expectedL1toL2Hash;
    L2ToL1Call[] l2ToL1Calls;
    bytes32 revertedOrStaticRollingHash;
    bool success;
    bytes returnData;
}

struct ExecutionEntry {
    RootUpdate[] rootUpdates;
    bytes32 proxyEntryHash;
    L2ToL1Call[] l2ToL1Calls;
    ExpectedL1ToL2Call[] expectedL1ToL2Calls;
    bytes32 rollingHash;
    uint64 destinationRollupId;
    bool success;
    bytes returnData;
}

struct StaticExecutionEntry {
    ExpectedRootPerRollup[] expectedRoots;
    bytes32 proxyEntryHash;
    L2ToL1Call[] l2ToL1Calls;
    bytes32 rollingHash;
    uint64 destinationRollupId;
    bool success;
    bytes returnData;
}

struct RollupIdWithProofSystems {
    uint64 rollupId;
    uint64[] proofSystemIndexes;
}

struct ProofSystemBatchPerVerificationEntries {
    ExpectedRootPerRollup[] expectedRootPerRollup;
    ExecutionEntry[] entries;
    StaticExecutionEntry[] staticEntries;
    uint256 immediateEntryCount;
    uint256 immediateStaticEntryCount;
    address[] proofSystems;
    RollupIdWithProofSystems[] rollupIdsWithProofSystems;
    uint256[] blobIndices;
    bytes callData;
    bytes[] proofs;
    uint64 blockNumber;
    bool bindMsgSenderInPublicInput;
}
```

The L2 inbound envelope uses the separate L2 ABI family:

```solidity
struct CrossChainCall {
    uint16 revertNextNCalls;
    bool isStatic;
    uint64 gas;
    address sourceAddress;
    uint64 sourceRollupId;
    address targetAddress;
    uint256 value;
    bytes data;
}

struct ExpectedOutgoingCrossChainCall {
    bytes32 expectedOutgoingHash;
    CrossChainCall[] incomingCalls;
    bytes32 revertedOrStaticRollingHash;
    bool success;
    bytes returnData;
}

struct L2ExecutionEntry {
    bytes32 proxyEntryHash;
    CrossChainCall[] incomingCalls;
    ExpectedOutgoingCrossChainCall[] expectedOutgoingCalls;
    bytes32 rollingHash;
    bool success;
    bytes returnData;
}

struct L2StaticExecutionEntry {
    uint256 expectedEntryIndex;
    bytes32 proxyEntryHash;
    CrossChainCall[] incomingCalls;
    bytes32 rollingHash;
    bool success;
    bytes returnData;
}

function loadExecutionTable(
    L2ExecutionEntry[] _entries,
    L2StaticExecutionEntry[] _staticEntries
) payable;

function executeIncomingCrossChainCall(
    L2ExecutionEntry[] _entries,
    L2StaticExecutionEntry[] _staticEntries
) payable returns (bytes);

event CrossChainCallExecuted(
    bytes32 indexed crossChainCallHash,
    address indexed proxy,
    address sourceAddress,
    bytes callData,
    uint256 value,
    uint64 callGas
);
```

Current selector locks are:

| Function | Selector |
| --- | --- |
| `postAndVerifyBatch` | `0xe4a480e4` |
| `executeL2Txs` | `0xdc6d11fa` |
| `staticCrossChainCall` | `0x31344ade` |
| `loadExecutionTable` | `0xbf2eebd3` |
| `executeIncomingCrossChainCall` | `0xc3fb5f3d` |

## Annex B. Hash formulas used by the supported profile

Let `H = keccak256`. `abi.encode` below is standard Solidity ABI encoding;
`packed` means the exact byte concatenation shown.

### B.1 Cross-chain call hash

```text
H(abi.encode(
    bool isStatic,
    address sourceAddress,
    uint64 sourceRollupId,
    address targetAddress,
    uint64 targetRollupId,
    uint256 value,
    uint64 callGas,
    bytes data
))
```

All supported call paths use `callGas == 0`.

### B.2 Mutable L2 outbound event hash

```text
H(abi.encode(
    false,
    address sourceAddress,
    uint64 sourceRollupId,
    address targetAddress,
    uint64 targetRollupId,
    uint256 value,
    uint64 callGas,
    bytes data
))
```

This is B.1 with `isStatic == false` and the `callGas` observed in the event.
The supported deployment requires `callGas == 0`, so the event hash is also
the identity folded into the corresponding L1 entry rolling hash.

### B.3 Entry rolling hashes

For L1:

```text
states[0]   = bytes32(0)
states[i+1] = H(states[i] || uint64_be(update[i].rollupId)
                          || update[i].currentRoot)
l1_seed     = H(states[n] || proxyEntryHash)
```

For L2:

```text
l2_seed = H(bytes32(0) || proxyEntryHash)
```

Supported event folds are:

```text
CALL_BEGIN(prev, callHash) = H(prev || 0x01 || callHash)
CALL_END(prev, success, returnData)
                           = H(prev || 0x02 || bool_byte(success)
                                    || raw_return_data)
```

`uint64_be` is exactly eight big-endian bytes, and the success flag is exactly
one byte (`0x00` or `0x01`).

## Annex C. Source anchors

The principal sources for this specification are:

- `src/config.rs`, `src/service.rs`, and `src/service/` for configuration,
  request lifetime, deadlines, and error mapping;
- `src/window.rs` and `../eez-control-rpc/proto/prove.proto` for wire admission;
- `src/validate.rs`, `src/validate/stateless.rs`, and
  `src/validate/stateless/chain_config.rs` for replay evidence;
- `src/settlement/` for canonical decoding, profile, state, effect, inbound,
  outbound, DA, and system-transaction gates;
- `src/attest.rs` and `../eez-protocol/src/signer.rs` for attestation;
- `../eez-protocol/src/abi.rs`, `action.rs`, `rolling_hash.rs`,
  `public_inputs.rs`, and `system_tx.rs` for shared protocol mirrors; and
- `../../eez-core-protocol/src/interfaces/IEEZ.sol`, `EEZ.sol`,
  `src/interfaces/IEEZL2.sol`, `src/L2/EEZL2.sol`, and
  `src/rollupContract/Rollup.sol` for pinned protocol behavior; and
- `../../contracts/src/ECDSAProofSystem.sol` for the deployed ECDSA verifier.
