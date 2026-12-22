//! Per-block execution-witness generation for the proving feed (Phase 0a).
//!
//! Replicates reth's `debug_executionWitness` path as a standalone
//! function so the block committer can call it once per canonical block:
//!   1. re-execute the block on its parent state → exact access set,
//!   2. record it (`ExecutionWitnessRecord`, cheap cache walk, no trie),
//!   3. one batched trie pass + hash-linked ancestor headers.
//!
//! Mirrors `reth_engine_tree`'s invalid-block witness hook
//! (`re_execute_block`) and `DebugApi::debug_execution_witness_for_block`.
//! The node's prover feed defaults to `ExecutionWitnessMode::Legacy`
//! (ZisK's `native-validate` needs it for outbound/cross-chain blocks);
//! `Canonical` selects Reth's minimal base witness. Both modes retain the local
//! removal closure, omit empty bytecode and sort state/code/key bytes after
//! augmentation. Headers remain in ancestry order; no other items are removed.
//!
//! Why re-execute instead of capturing during the build: the witness must
//! be **exact** (the prover requires a minimal witness), and only an
//! execution of the *final* tx list yields that. The Normal build path
//! (mempool fill) warms a superset; `newPayload` validation would be exact
//! but lives in reth's engine tree (a deep fork). Re-executing the
//! canonical block here is `debug_executionWitness`'s own approach and is
//! cheap for small L2 blocks.

use alloy_consensus::{BlockHeader, Header};
use alloy_primitives::{B256, Bytes, U256, keccak256};
use alloy_rpc_types_debug::ExecutionWitness;
use eez_evm::EezEvmConfig;
use eez_primitives::{Block, EezPrimitives};
use eez_prover::BlockWitness;
use evm2::evm::{CacheDB, Db, DynDatabase};
use reth_evm::{BundleState, ConfigureEvm, execute::Executor};
use reth_evm::{database::StateProviderDatabase, witness::ExecutionWitnessRecord};
use reth_primitives_traits::RecoveredBlock;
use reth_storage_api::{
    EvmStateProviderAdapter, HashedPostStateProvider, HeaderProvider, StateProviderFactory,
};
use reth_trie::{HashedPostState, HashedStorage};
use std::collections::HashSet;
use tracing::{debug, trace};

use crate::observation::{BlockObservation, ObservedOutcome, replay_block_with_observations};
// Re-exported so the prover-feed binary can pick a mode without depending on reth-trie.
pub use reth_trie::ExecutionWitnessMode;

/// Re-execute `block` on its parent state and produce its execution witness
/// (trie nodes + contract codes + key preimages + ancestor headers).
///
/// The endpoint witness is augmented with a removals-first closure over every
/// touched storage slot. EEZ's prover recomputes intermediate per-transaction
/// state roots, not only the final block root. A parent->final witness can be
/// sufficient for whole-block stateless execution while still missing sibling
/// nodes needed to collapse a storage trie after an intermediate deletion. The
/// extra closure supplies those content-addressed nodes without changing the
/// consumer: validators still compute roots independently and reject corrupted
/// or unrelated nodes by hash mismatch.
///
/// `provider` must expose the block's parent state. When the parent is an
/// in-memory (not-yet-persisted) block, the memory-overlay provider folds
/// the parent's `TrieInput` in internally — no manual `TrieInput` needed.
///
/// The block's txs are executed exactly as committed, so the recorded
/// access set is exact; the removal-closure augmentation is intentionally a
/// proof superset for intermediate roots.
/// Build the full [`BlockWitness`] for an already-recovered block: its consensus
/// RLP plus the augmented execution witness the prover's re-execution needs.
///
/// The caller supplies the block — freshly built (the composer's Sync block, not
/// yet committed) or fetched from the provider (the node's commit-time capture) —
/// and this re-executes it on its parent's state to record the witness. Single
/// source of truth for turning a block into prover input.
///
/// # Errors
///
/// Propagates re-execution / witness-augmentation failures. Missing ancestors
/// or a header whose number/hash does not match the block's ancestry fail before
/// a witness can be persisted or sent to the signer.
pub fn block_witness<P>(
    provider: &P,
    evm_config: &EezEvmConfig,
    block: &RecoveredBlock<Block>,
    mode: ExecutionWitnessMode,
) -> eyre::Result<BlockWitness>
where
    P: StateProviderFactory + HeaderProvider<Header = Header>,
{
    let (evm_config, l1_headers_rlp) = capture_history(provider, evm_config, block)?;
    let witness = block_execution_witness(provider, &evm_config, block, mode)?;
    Ok(BlockWitness {
        l1_headers_rlp,
        number: block.header().number(),
        hash: block.hash(),
        parent_hash: block.header().parent_hash(),
        rlp: alloy_rlp::encode(block.clone().into_sealed_block().into_block()).into(),
        witness,
    })
}

/// Build a terminal block witness augmented with every state read needed to
/// replay lookup/static observations.
///
/// The synthetic calls are executed at their exact transaction prefixes and
/// never committed. Their reads become part of the authenticated witness while
/// the block's canonical post-state remains unchanged. The independently
/// replayed outcomes are returned alongside the witness so the caller can
/// reject claims that already disagree locally.
pub fn block_witness_with_observations<P>(
    provider: &P,
    evm_config: &EezEvmConfig,
    block: &RecoveredBlock<Block>,
    mode: ExecutionWitnessMode,
    observations: &[BlockObservation],
) -> eyre::Result<(BlockWitness, Vec<ObservedOutcome>)>
where
    P: StateProviderFactory + HeaderProvider<Header = Header>,
{
    let (evm_config, l1_headers_rlp) = capture_history(provider, evm_config, block)?;
    let (witness, outcomes) = block_execution_witness_with_observations(
        provider,
        &evm_config,
        block,
        mode,
        observations,
    )?;
    Ok((
        BlockWitness {
            l1_headers_rlp,
            number: block.header().number(),
            hash: block.hash(),
            parent_hash: block.header().parent_hash(),
            rlp: alloy_rlp::encode(block.clone().into_sealed_block().into_block()).into(),
            witness,
        },
        outcomes,
    ))
}

/// Persist only the immutable range needed by this block. The final candidate
/// adds its anchor bridge later; capture does not duplicate four days of future
/// headers in every block. Freeze the same checked snapshot for re-execution.
fn capture_history<P: StateProviderFactory>(
    provider: &P,
    config: &EezEvmConfig,
    block: &RecoveredBlock<Block>,
) -> eyre::Result<(EezEvmConfig, Vec<Bytes>)> {
    let header = block.header();
    let state = provider.state_by_block_hash(header.parent_hash)?;
    let mut db = Db::new(StateProviderDatabase::new(EvmStateProviderAdapter(
        state.as_ref(),
    )));
    let first = config.history_state(&mut db)?.endpoint;
    let last = match block.body().transactions.first() {
        Some(eez_primitives::EezTxEnvelope::History(tx)) => {
            tx.validate()?;
            tx.blocks
                .last()
                .ok_or_else(|| eyre::eyre!("empty history import"))?
                .number
        }
        _ => first,
    };
    let chain = config.l1_headers(header.timestamp)?;
    let range = std::sync::Arc::new(chain.range(first, last)?);
    let raw = range.raw_headers().collect();
    let config = config
        .clone()
        .with_l1_history(std::sync::Arc::new(eez_evm::history::WitnessHistory(range)))?;
    Ok((config, raw))
}

/// Replay a terminal block and its observations without constructing a trie
/// witness. Mock-prover configurations use this path so Composer still checks
/// source-claimed outcomes locally.
///
/// # Errors
///
/// Propagates parent-state lookup, block execution, and observation failures.
pub fn block_observation_outcomes<P>(
    provider: &P,
    evm_config: &EezEvmConfig,
    block: &RecoveredBlock<Block>,
    observations: &[BlockObservation],
) -> eyre::Result<Vec<ObservedOutcome>>
where
    P: StateProviderFactory + HeaderProvider<Header = Header>,
{
    let parent_hash = block.header().parent_hash();
    let mut state = CacheDB::new(Db::new(StateProviderDatabase::new(
        EvmStateProviderAdapter(provider.state_by_block_hash(parent_hash)?),
    )));
    replay_block_with_observations(&mut state, evm_config, block, observations)
        .map(|(_, outcomes)| outcomes)
}

pub fn block_execution_witness<P, E>(
    provider: &P,
    evm_config: &E,
    block: &RecoveredBlock<Block>,
    mode: ExecutionWitnessMode,
) -> eyre::Result<ExecutionWitness>
where
    P: StateProviderFactory + HeaderProvider<Header = Header>,
    E: ConfigureEvm<Primitives = EezPrimitives>,
{
    let parent_hash = block.header().parent_hash();
    let block_number = block.header().number();
    trace!(
        target: "eez::witness",
        block_number,
        %parent_hash,
        "block_execution_witness: re-executing block on parent state",
    );

    // Reads warm the parent cache; only accepted block writes enter witness state.
    let mut state = CacheDB::new(Db::new(StateProviderDatabase::new(
        EvmStateProviderAdapter(provider.state_by_block_hash(parent_hash)?),
    )));
    let output = evm_config.executor(&mut state).execute(block)?;
    let codes = ExecutionWitnessRecord::commit_execution(&mut state, &output.state);
    execution_witness_from_state(provider, block, mode, &state, &output.state, codes)
}

fn block_execution_witness_with_observations<P>(
    provider: &P,
    evm_config: &EezEvmConfig,
    block: &RecoveredBlock<Block>,
    mode: ExecutionWitnessMode,
    observations: &[BlockObservation],
) -> eyre::Result<(ExecutionWitness, Vec<ObservedOutcome>)>
where
    P: StateProviderFactory + HeaderProvider<Header = Header>,
{
    let parent_hash = block.header().parent_hash();
    let mut state = CacheDB::new(Db::new(StateProviderDatabase::new(
        EvmStateProviderAdapter(provider.state_by_block_hash(parent_hash)?),
    )));
    let (output, outcomes) =
        replay_block_with_observations(&mut state, evm_config, block, observations)?;
    let codes = ExecutionWitnessRecord::commit_execution(&mut state, &output.state);
    let witness =
        execution_witness_from_state(provider, block, mode, &state, &output.state, codes)?;
    Ok((witness, outcomes))
}

fn execution_witness_from_state<P, DB>(
    provider: &P,
    block: &RecoveredBlock<Block>,
    mode: ExecutionWitnessMode,
    state: &CacheDB<DB>,
    bundle: &BundleState,
    codes: Vec<Bytes>,
) -> eyre::Result<ExecutionWitness>
where
    DB: DynDatabase,
    P: StateProviderFactory + HeaderProvider<Header = Header>,
{
    let parent_hash = block.header().parent_hash();
    let block_number = block.header().number();

    // Record the access set (cheap: cache walk, no trie).
    let record = ExecutionWitnessRecord::new(state).with_canonical_codes(codes);

    // One batched trie pass against the parent → trie nodes + headers.
    //    Re-open the parent provider (the first was consumed by the executor).
    let state_provider = provider.state_by_block_hash(parent_hash)?;
    let accesses = witness_access_state(state, bundle, state_provider.as_ref())?;
    let (account_removal_state, removal_accounts) = touched_account_removal_state(&accesses);
    let (storage_removal_state, removal_slots) = touched_storage_removal_state(&accesses)?;
    let oldest = state
        .cache
        .block_hashes
        .keys()
        .map(U256::saturating_to::<u64>)
        .min()
        .unwrap_or_else(|| block_number.saturating_sub(1));
    eyre::ensure!(
        oldest < block_number && block_number - oldest <= 256,
        "invalid witness ancestor window {oldest}..{block_number}"
    );
    let mut witness =
        record.into_execution_witness_without_headers(state_provider.as_ref(), mode)?;
    // Canonical height lookups can change or become empty while a replacement
    // unwinds this block. Follow its exact ancestry instead; a missing ancestor
    // must reach capture's retry/unwound handling, not become a malformed witness.
    let mut ancestor_hash = parent_hash;
    for number in (oldest..block_number).rev() {
        let header = provider
            .header(ancestor_hash)?
            .ok_or_else(|| eyre::eyre!("missing witness ancestor {number} ({ancestor_hash})"))?;
        eyre::ensure!(
            header.number == number && header.hash_slow() == ancestor_hash,
            "witness ancestor identity mismatch at {number} ({ancestor_hash})"
        );
        ancestor_hash = header.parent_hash;
        witness.headers.push(alloy_rlp::encode(header).into());
    }
    witness.headers.reverse();
    let endpoint_state_nodes = witness.state.len();

    // EEZ-specific augmentation: two removals-first witness passes emit the
    //    trie collapse siblings the prover's sparse trie needs but the final
    //    post-state witness omits.
    //    (a) account-collapse: an account deleted mid-block and re-funded before
    //        block end (EIP-6780 CREATE2+SELFDESTRUCT+refund) shows a present
    //        end-state that masks the deletion, so stage every touched account as
    //        a removal to force the sibling.
    //    (b) storage-collapse: a slot cleared mid-block needs its branch sibling.
    //    Separate passes: staging an account as removed discards its storage
    //    trie, which would suppress (b). Both are content-addressed → superset-safe.
    let mut extra_state_nodes = 0usize;
    if removal_accounts > 0 {
        let extra = state_provider.as_ref().witness(
            Default::default(),
            account_removal_state,
            ExecutionWitnessMode::Legacy,
        )?;
        extra_state_nodes += extend_unique_by_hash(&mut witness.state, extra);
    }
    if removal_slots > 0 {
        let extra = state_provider.as_ref().witness(
            Default::default(),
            storage_removal_state,
            ExecutionWitnessMode::Legacy,
        )?;
        extra_state_nodes += extend_unique_by_hash(&mut witness.state, extra);
    }

    // Fix the producer representation after augmentation: maps do not define order,
    // and empty code needs no witness lookup. Keep multiplicities and ancestry intact.
    witness.codes.retain(|code| !code.is_empty());
    witness.state.sort_unstable();
    witness.codes.sort_unstable();
    witness.keys.sort_unstable();

    debug!(
        target: "eez::witness",
        block_number,
        state_nodes = witness.state.len(),
        endpoint_state_nodes,
        removal_accounts,
        removal_slots,
        extra_state_nodes,
        codes = witness.codes.len(),
        keys = witness.keys.len(),
        headers = witness.headers.len(),
        "block_execution_witness: generated augmented witness",
    );
    Ok(witness)
}

/// Every touched account staged as a removal (`None`), so reth fetches the
/// account-trie collapse siblings even for accounts whose end-state is present
/// (deleted mid-block then re-funded). Returns the state and the account count.
fn touched_account_removal_state(accesses: &HashedPostState) -> (HashedPostState, usize) {
    let mut state = HashedPostState::default();
    for &hashed_address in accesses.accounts.keys() {
        state.accounts.insert(hashed_address, None);
    }
    let count = state.accounts.len();
    (state, count)
}

/// Every touched storage slot staged as removed, account kept present, so reth
/// fetches the storage-trie collapse siblings. Returns the state and slot count.
fn touched_storage_removal_state(
    accesses: &HashedPostState,
) -> eyre::Result<(HashedPostState, usize)> {
    let mut state = HashedPostState::with_capacity(accesses.storages.len());
    let mut slot_count = 0usize;

    for (&hashed_address, storage) in &accesses.storages {
        if storage.storage.is_empty() {
            continue;
        }

        let account = accesses
            .accounts
            .get(&hashed_address)
            .copied()
            .ok_or_else(|| {
                eyre::eyre!(
                    "execution witness record has storage changes for {hashed_address} \
                     but no matching account entry"
                )
            })?;
        state.accounts.insert(hashed_address, account);

        let mut removals = HashedStorage::default();
        for &hashed_slot in storage.storage.keys() {
            removals.storage.insert(hashed_slot, U256::ZERO);
            slot_count += 1;
        }
        state.storages.insert(hashed_address, removals);
    }

    Ok((state, slot_count))
}

/// Mirror Reth's private witness access collection for EEZ's prefix-root closure.
/// Include read-only cached slots as well as the provider's expanded storage
/// resets; final bundle values take precedence over the execution cache.
fn witness_access_state<DB>(
    state: &CacheDB<DB>,
    bundle: &BundleState,
    provider: &(impl HashedPostStateProvider + ?Sized),
) -> eyre::Result<HashedPostState> {
    let mut accesses = HashedPostState::default();
    for (address, account) in &state.cache.accounts {
        let hashed_address = keccak256(address);
        accesses.accounts.insert(
            hashed_address,
            account.as_ref().map(reth_primitives_traits::Account::from),
        );
        let storage = accesses.storages.entry(hashed_address).or_default();
        if let Some(account_storage) = state.cache.storage.get(address) {
            for (slot, value) in &account_storage.slots {
                storage.storage.insert(keccak256(B256::from(*slot)), *value);
            }
        }
    }
    accesses.extend(provider.hashed_post_state(bundle)?);
    Ok(accesses)
}

fn extend_unique_by_hash(target: &mut Vec<Bytes>, extra: impl IntoIterator<Item = Bytes>) -> usize {
    let mut seen: HashSet<B256> = target.iter().map(keccak256).collect();
    let mut added = 0usize;

    for node in extra {
        if seen.insert(keccak256(&node)) {
            target.push(node);
            added += 1;
        }
    }

    added
}

#[cfg(test)]
mod tests {
    use super::{
        B256, Block, Bytes, ExecutionWitnessMode, HashedPostState, HashedStorage, Header, U256,
        block_execution_witness, block_execution_witness_with_observations, extend_unique_by_hash,
        touched_account_removal_state, touched_storage_removal_state,
    };
    use crate::observation::BlockObservation;
    use alloy_primitives::{Address, address};
    use eez_evm::EezEvmConfig;
    use eez_protocol::settlement::FifoObservationClaim;
    use eez_protocol::{CallMode, RollupId};
    use reth_primitives_traits::RecoveredBlock;
    use reth_provider::test_utils::{ExtendedAccount, MockEthProvider};
    use reth_storage_api::HeaderProvider;
    use std::sync::Arc;

    const MANAGER: Address = address!("4B2760F84B83d6b3829E30A7573B0172B6d6402C");
    const TARGET: Address = address!("0000000000000000000000000000000000001234");

    #[test]
    fn removal_closure_keeps_read_only_slots_and_expanded_storage_resets() {
        use evm2::evm::{AccountInfo, InMemoryDB};
        use reth_evm::BundleState;
        use reth_storage_api::{HashedPostStateProvider, errors::provider::ProviderResult};

        struct ExpandedState(HashedPostState);
        impl HashedPostStateProvider for ExpandedState {
            fn hashed_post_state(&self, _: &BundleState) -> ProviderResult<HashedPostState> {
                Ok(self.0.clone())
            }
        }

        let read_address = Address::with_last_byte(1);
        let destroyed_address = Address::with_last_byte(2);
        let read_slot = U256::from(3);
        let destroyed_slot = alloy_primitives::keccak256(B256::from(U256::from(4)));
        let read_hash = alloy_primitives::keccak256(read_address);
        let destroyed_hash = alloy_primitives::keccak256(destroyed_address);
        let mut executed = InMemoryDB::default();
        executed.insert_account_info(&read_address, AccountInfo::default());
        executed.insert_account_storage(&read_address, &read_slot, &U256::from(7));
        // A destroyed account's old slot is absent from the execution cache;
        // the parent provider expands it into an explicit zero write.
        let provider = ExpandedState(
            HashedPostState::default()
                .with_accounts([(destroyed_hash, None)])
                .with_storages([(
                    destroyed_hash,
                    HashedStorage::from_iter([(destroyed_slot, U256::ZERO)]),
                )]),
        );
        let accesses =
            super::witness_access_state(&executed, &BundleState::default(), &provider).unwrap();
        let (accounts, count) = touched_account_removal_state(&accesses);
        assert_eq!(count, 2);
        assert_eq!(accounts.accounts.get(&read_hash), Some(&None));
        assert_eq!(accounts.accounts.get(&destroyed_hash), Some(&None));
        let (storage, count) = touched_storage_removal_state(&accesses).unwrap();
        assert_eq!(count, 2);
        assert_eq!(
            storage.storages[&read_hash].storage
                [&alloy_primitives::keccak256(B256::from(read_slot))],
            U256::ZERO,
        );
        assert_eq!(
            storage.storages[&destroyed_hash].storage[&destroyed_slot],
            U256::ZERO
        );
    }

    /// Every touched account is staged as a removal (`None`) — including one whose
    /// end-state is present (the delete-then-refund case) — so reth fetches the
    /// account-collapse siblings.
    #[test]
    fn account_removal_stages_all_as_none() {
        let present = B256::repeat_byte(0x11); // present end-state (masks mid-block delete)
        let destroyed = B256::repeat_byte(0x22); // destroyed end-state
        let mut hashed_state = HashedPostState::default();
        hashed_state
            .accounts
            .insert(present, Some(Default::default()));
        hashed_state.accounts.insert(destroyed, None);
        let (state, count) = touched_account_removal_state(&hashed_state);
        assert_eq!(count, 2);
        assert!(matches!(state.accounts.get(&present), Some(None)));
        assert!(matches!(state.accounts.get(&destroyed), Some(None)));
    }

    /// Storage removals keep the account present (so reth processes its storage
    /// trie) and stage each touched slot as zero.
    #[test]
    fn storage_removal_stages_slots_zero_account_present() {
        let addr = B256::repeat_byte(0x11);
        let (s1, s2) = (B256::repeat_byte(0xaa), B256::repeat_byte(0xbb));
        let mut hashed_state = HashedPostState::default();
        hashed_state.accounts.insert(addr, Some(Default::default()));
        let mut storage = HashedStorage::default();
        storage.storage.insert(s1, U256::from(5));
        storage.storage.insert(s2, U256::from(7));
        hashed_state.storages.insert(addr, storage);
        let (state, slots) = touched_storage_removal_state(&hashed_state).unwrap();
        assert_eq!(slots, 2);
        assert!(matches!(state.accounts.get(&addr), Some(Some(_)))); // account kept present
        let st = state.storages.get(&addr).unwrap();
        assert_eq!(st.storage.get(&s1), Some(&U256::ZERO));
        assert_eq!(st.storage.get(&s2), Some(&U256::ZERO));
    }

    /// The removal-closure augmentation dedups by node hash: only genuinely new
    /// nodes are appended, and the reported count matches.
    #[test]
    fn extend_unique_by_hash_dedups() {
        let mut target = vec![Bytes::from_static(b"a"), Bytes::from_static(b"b")];
        let added = extend_unique_by_hash(
            &mut target,
            [
                Bytes::from_static(b"b"), // dup of existing
                Bytes::from_static(b"c"), // new
                Bytes::from_static(b"c"), // dup within extra
            ],
        );
        assert_eq!(added, 1, "only 'c' is new");
        assert_eq!(target.len(), 3);
        assert_eq!(target[2], Bytes::from_static(b"c"));
    }

    /// A history-only block 2 over a mock provider, whose parent is the pin
    /// for observations scheduled before its first transaction.
    fn observation_fixture() -> (MockEthProvider, EezEvmConfig, RecoveredBlock<Block>, B256) {
        use eez_protocol::l1_history::{
            HISTORY_ADDRESS, HeaderChain, HeaderRules, WitnessHistory, genesis_storage,
        };
        let reference = Header {
            timestamp: 964,
            ..Default::default()
        };
        let imported = Header {
            number: 1,
            parent_hash: reference.hash_slow(),
            timestamp: 976,
            ..Default::default()
        };
        let endpoint = Header {
            number: 2,
            parent_hash: imported.hash_slow(),
            timestamp: 2_000,
            ..Default::default()
        };
        let mut genesis: serde_json::Value =
            serde_json::from_slice(include_bytes!("../../../genesis.json")).unwrap();
        genesis["timestamp"] = serde_json::json!("0x3dc");
        genesis["mixHash"] = serde_json::json!(reference.mix_hash);
        // A private L1: mainnet references require the 2-second, six-position schedule.
        genesis["config"]["rollupX"]["l1Reference"]["chainId"] = serde_json::json!(1337);
        genesis["config"]["rollupX"]["blockIntervalSeconds"] = serde_json::json!(12);
        genesis["config"]["rollupX"]["syncIntervalBlocks"] = serde_json::json!(2);
        genesis["config"]["rollupX"]["historyUpdateOffset"] = serde_json::json!(1);
        genesis["config"]["rollupX"]["l1Reference"]["timestamp"] = serde_json::json!(964);
        genesis["config"]["rollupX"]["l1Reference"]["hash"] =
            serde_json::json!(reference.hash_slow());
        genesis["config"]["rollupX"]["l1Reference"]["prevRandao"] =
            serde_json::json!(reference.mix_hash);
        genesis["alloc"][format!("{HISTORY_ADDRESS:#x}")]["storage"] =
            serde_json::to_value(genesis_storage()).unwrap();
        let chain_spec = Arc::new(
            eez_evm::profile::chain_spec(serde_json::from_value(genesis).unwrap()).unwrap(),
        );
        let mut chain = HeaderChain::default();
        chain
            .append(
                &[
                    alloy_rlp::encode(reference).into(),
                    alloy_rlp::encode(imported).into(),
                    alloy_rlp::encode(endpoint).into(),
                ],
                &HeaderRules {
                    london_block: None,
                    shanghai_time: None,
                    cancun_time: None,
                    prague_time: None,
                    hoodi: None,
                    unsupported_time: None,
                },
                3,
            )
            .unwrap();
        let evm_config = EezEvmConfig::new(Arc::clone(&chain_spec))
            .with_l1_history(Arc::new(WitnessHistory(Arc::new(chain))))
            .unwrap();
        let provider: MockEthProvider = MockEthProvider::new();
        for address in [
            eez_protocol::l1_history::HISTORY_ADDRESS,
            eez_protocol::l1_history::HISTORY_IMPLEMENTATION_ADDRESS,
            eez_protocol::l1_history::HISTORY_ADMIN_ADDRESS,
        ] {
            let account = &chain_spec.genesis.alloc[&address];
            provider.add_account(
                address,
                ExtendedAccount::new(account.nonce.unwrap(), U256::ZERO)
                    .with_bytecode(account.code.clone().unwrap())
                    .extend_storage(
                        account
                            .storage
                            .iter()
                            .flatten()
                            .map(|(key, value)| (*key, U256::from_be_bytes(value.0))),
                    ),
            );
        }
        let parent = Header {
            number: 1,
            timestamp: 1_000,
            gas_limit: 30_000_000,
            base_fee_per_gas: Some(0),
            withdrawals_root: Some(alloy_consensus::EMPTY_ROOT_HASH),
            parent_beacon_block_root: Some(B256::ZERO),
            requests_hash: Some(alloy_eips::eip7685::EMPTY_REQUESTS_HASH),
            blob_gas_used: Some(0),
            excess_blob_gas: Some(0),
            ..Default::default()
        };
        let parent_hash = parent.hash_slow();
        provider.add_header(parent_hash, parent.clone());
        let state = reth_storage_api::StateProviderFactory::latest(&provider).unwrap();
        let mut db = super::Db::new(super::StateProviderDatabase::new(
            super::EvmStateProviderAdapter(state.as_ref()),
        ));
        let (_, transaction) = evm_config.prepare_history(&mut db, &parent, 1_012).unwrap();
        let transaction = transaction.unwrap();
        let block = RecoveredBlock::new_unhashed(
            Block::new(
                Header {
                    parent_hash,
                    number: 2,
                    timestamp: 1_012,
                    gas_limit: 30_000_000,
                    base_fee_per_gas: Some(0),
                    withdrawals_root: Some(alloy_consensus::EMPTY_ROOT_HASH),
                    parent_beacon_block_root: Some(B256::ZERO),
                    requests_hash: Some(alloy_eips::eip7685::EMPTY_REQUESTS_HASH),
                    blob_gas_used: Some(0),
                    excess_blob_gas: Some(0),
                    ..Default::default()
                },
                alloy_consensus::BlockBody {
                    transactions: vec![transaction],
                    withdrawals: Some(Default::default()),
                    ..Default::default()
                },
            ),
            vec![eez_primitives::SYSTEM_ADDRESS],
        );
        (provider, evm_config, block, parent_hash)
    }

    #[test]
    fn witness_capture_has_stable_bytes_without_empty_code() {
        let (provider, evm_config, block, _) = observation_fixture();
        for mode in [
            ExecutionWitnessMode::Legacy,
            ExecutionWitnessMode::Canonical,
        ] {
            let first = block_execution_witness(&provider, &evm_config, &block, mode).unwrap();
            assert!(first.codes.iter().all(|code| !code.is_empty()));
            for collection in [&first.state, &first.codes, &first.keys] {
                assert!(collection.windows(2).all(|pair| pair[0] <= pair[1]));
            }
            let second = block_execution_witness(&provider, &evm_config, &block, mode).unwrap();
            assert_eq!(first, second);
            let (observed, _) = block_execution_witness_with_observations(
                &provider,
                &evm_config,
                &block,
                mode,
                &[],
            )
            .unwrap();
            assert_eq!(first, observed);
        }
    }

    #[test]
    fn witness_headers_follow_the_parent_hash_with_competing_branches() {
        let (provider, evm_config, block, parent_hash) = observation_fixture();
        let parent = provider.header(parent_hash).unwrap().unwrap();
        let mut replacement = parent.clone();
        replacement.extra_data = Bytes::from_static(b"replacement");
        provider.add_header(replacement.hash_slow(), replacement);
        let expected = vec![Bytes::from(alloy_rlp::encode(parent))];

        let ordinary =
            block_execution_witness(&provider, &evm_config, &block, ExecutionWitnessMode::Legacy)
                .unwrap();
        assert_eq!(ordinary.headers, expected);
        let (observed, _) = block_execution_witness_with_observations(
            &provider,
            &evm_config,
            &block,
            ExecutionWitnessMode::Legacy,
            &[],
        )
        .unwrap();
        assert_eq!(observed.headers, expected);
    }

    #[test]
    fn witness_headers_reject_missing_or_inconsistent_parents() {
        for fault in ["missing", "hash", "number"] {
            let (provider, evm_config, block, parent_hash) = observation_fixture();
            let mut parent = provider.header(parent_hash).unwrap().unwrap();
            provider.headers.lock().clear();
            if fault != "missing" {
                if fault == "hash" {
                    parent.extra_data = Bytes::from_static(b"replacement");
                } else {
                    parent.number += 1;
                }
                provider.add_header(parent_hash, parent.clone());
            }
            let error = block_execution_witness(
                &provider,
                &evm_config,
                &block,
                ExecutionWitnessMode::Legacy,
            )
            .expect_err("incomplete or mismatched ancestry must not become a stored witness");
            assert!(
                error.to_string().contains("witness ancestor"),
                "{fault}: {error:#}"
            );
        }
    }

    #[test]
    fn witness_headers_preserve_the_complete_bounded_blockhash_window() {
        let provider: MockEthProvider = MockEthProvider::new();
        let mut parent_hash = B256::ZERO;
        let mut expected = Vec::new();
        for number in 0..=256 {
            let header = Header {
                number,
                parent_hash,
                ..Default::default()
            };
            parent_hash = header.hash_slow();
            if number > 0 {
                expected.push(Bytes::from(alloy_rlp::encode(&header)));
            }
            provider.add_header(parent_hash, header);
        }
        let replacement = Header {
            number: 42,
            extra_data: Bytes::from_static(b"other branch"),
            ..Default::default()
        };
        provider.add_header(replacement.hash_slow(), replacement);
        let block = RecoveredBlock::new_unhashed(
            Block::new(
                Header {
                    number: 257,
                    parent_hash,
                    ..Default::default()
                },
                Default::default(),
            ),
            Vec::new(),
        );
        let mut state = evm2::evm::InMemoryDB::default();
        let oldest: Header = alloy_rlp::decode_exact(&expected[0]).unwrap();
        state
            .cache
            .block_hashes
            .insert(U256::from(1), oldest.hash_slow());
        let witness = super::execution_witness_from_state(
            &provider,
            &block,
            ExecutionWitnessMode::Legacy,
            &state,
            &super::BundleState::default(),
            Vec::new(),
        )
        .unwrap();
        assert_eq!(witness.headers, expected);

        state.cache.block_hashes.insert(U256::ZERO, B256::ZERO);
        let error = super::execution_witness_from_state(
            &provider,
            &block,
            ExecutionWitnessMode::Legacy,
            &state,
            &super::BundleState::default(),
            Vec::new(),
        )
        .expect_err("BLOCKHASH cannot require more than 256 ancestor headers");
        assert!(
            error.to_string().contains("witness ancestor window"),
            "{error:#}"
        );
    }

    /// Manager code that answers every call with `proxy`, standing in for
    /// `computeCrossChainProxyAddress`.
    fn manager_code_returning(proxy: Address) -> Bytes {
        let mut code = vec![0x73]; // PUSH20 proxy
        code.extend_from_slice(proxy.as_slice());
        code.extend_from_slice(&[0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xf3]);
        Bytes::from(code)
    }

    #[test]
    fn observation_witness_includes_accounts_and_code_read_only_by_the_observation() {
        let (provider, evm_config, block, parent_hash) = observation_fixture();
        let manager_code = manager_code_returning(Address::repeat_byte(0x55));
        let target_code =
            Bytes::from_static(&[0x60, 0x2a, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xf3]);
        provider.add_account(
            MANAGER,
            ExtendedAccount::new(0, U256::ZERO).with_bytecode(manager_code.clone()),
        );
        provider.add_account(
            TARGET,
            ExtendedAccount::new(0, U256::ZERO).with_bytecode(target_code.clone()),
        );

        let observation = BlockObservation {
            after_transactions: 1,
            manager_address: MANAGER,
            claim: FifoObservationClaim {
                pinned_block_hash: parent_hash,
                call_mode: CallMode::Static,
                target_address: TARGET,
                source_address: Address::repeat_byte(0x44),
                source_rollup_id: RollupId::MAINNET,
                data: Bytes::new(),
                value: U256::ZERO,
                expected_success: true,
                expected_output: U256::from(42).to_be_bytes_vec().into(),
                callbacks: Vec::new(),
                delivery: None,
                rollback_spans: Vec::new(),
            },
        };

        let ordinary =
            block_execution_witness(&provider, &evm_config, &block, ExecutionWitnessMode::Legacy)
                .unwrap();
        let (augmented, outcomes) = block_execution_witness_with_observations(
            &provider,
            &evm_config,
            &block,
            ExecutionWitnessMode::Legacy,
            &[observation],
        )
        .unwrap();

        assert!(!ordinary.codes.contains(&manager_code));
        assert!(!ordinary.codes.contains(&target_code));
        assert!(augmented.codes.contains(&manager_code));
        assert!(augmented.codes.contains(&target_code));
        assert_eq!(
            outcomes,
            vec![crate::observation::ObservedOutcome {
                success: true,
                output: U256::from(42).to_be_bytes_vec().into(),
            }]
        );
    }

    /// Replay answers a static observation's claimed callback through an
    /// authorized proxy, and rejects every other dispatch.
    #[test]
    fn static_observation_answers_only_its_claimed_callbacks() {
        use eez_protocol::settlement::FifoObservationCallback;
        use eez_protocol::{EEZL2_AUTHORIZED_PROXIES_SLOT, proxy_mapping_key};

        let (provider, evm_config, block, parent_hash) = observation_fixture();
        // L2's proxy for `COUNTER` on L1.
        const PROXY: Address = address!("0000000000000000000000000000000000005555");
        const COUNTER: Address = address!("00000000000000000000000000000000000c0c0c");
        let mut registration = [0u8; 32];
        registration[11..31].copy_from_slice(COUNTER.as_slice());
        registration[31] = 1; // isProxy; original rollup 0 is L1.
        provider.add_account(
            MANAGER,
            ExtendedAccount::new(0, U256::ZERO)
                .with_bytecode(manager_code_returning(Address::repeat_byte(0x55)))
                .extend_storage([(
                    proxy_mapping_key(PROXY, EEZL2_AUTHORIZED_PROXIES_SLOT),
                    U256::from_be_bytes(registration),
                )]),
        );
        // Return both the callback's 32-byte output and the EVM success word.
        // Catching a revert must preserve its bytes while leaving success zero.
        let mut target_code = vec![0x60, 0x20, 0x60, 0x00, 0x60, 0x00, 0x60, 0x00, 0x73];
        target_code.extend_from_slice(PROXY.as_slice());
        target_code
            .extend_from_slice(&[0x5a, 0xfa, 0x60, 0x20, 0x52, 0x60, 0x40, 0x60, 0x00, 0xf3]);
        provider.add_account(
            TARGET,
            ExtendedAccount::new(0, U256::ZERO).with_bytecode(Bytes::from(target_code)),
        );

        let answer = Bytes::from(U256::from(7).to_be_bytes_vec());
        let mut caught_success = answer.to_vec();
        caught_success.extend_from_slice(&U256::from(1).to_be_bytes::<32>());
        let mut caught_failure = answer.to_vec();
        caught_failure.extend_from_slice(&[0; 32]);
        let callback = FifoObservationCallback {
            source_address: TARGET,
            target_address: COUNTER,
            data: Bytes::new(),
            success: true,
            output: answer.clone(),
        };
        let replay = |callbacks: Vec<FifoObservationCallback>| {
            block_execution_witness_with_observations(
                &provider,
                &evm_config,
                &block,
                ExecutionWitnessMode::Legacy,
                &[BlockObservation {
                    after_transactions: 1,
                    manager_address: MANAGER,
                    claim: FifoObservationClaim {
                        pinned_block_hash: parent_hash,
                        call_mode: CallMode::Static,
                        target_address: TARGET,
                        source_address: Address::repeat_byte(0x44),
                        source_rollup_id: RollupId::MAINNET,
                        data: Bytes::new(),
                        value: U256::ZERO,
                        expected_success: true,
                        expected_output: caught_success.clone().into(),
                        callbacks,
                        delivery: None,
                        rollback_spans: Vec::new(),
                    },
                }],
            )
            .map(|(_, outcomes)| outcomes)
        };

        let outcomes = replay(vec![callback.clone()]).expect("claimed callback is answered");
        assert_eq!(
            outcomes,
            vec![crate::observation::ObservedOutcome {
                success: true,
                output: caught_success.clone().into(),
            }]
        );
        let mut failed = callback.clone();
        failed.success = false;
        assert_eq!(
            replay(vec![failed]).expect("claimed revert is faithfully answered"),
            vec![crate::observation::ObservedOutcome {
                success: true,
                output: caught_failure.into(),
            }]
        );

        let rejected = |callbacks: Vec<FifoObservationCallback>, reason: &str| {
            let error = replay(callbacks).expect_err("observation must be rejected");
            assert!(format!("{error:#}").contains(reason), "{reason}: {error:#}");
        };
        rejected(Vec::new(), "unsupported nested cross-chain call");
        let mut other_caller = callback.clone();
        other_caller.source_address = Address::repeat_byte(0x66);
        rejected(vec![other_caller], "unsupported nested cross-chain call");
        let mut other_data = callback.clone();
        other_data.data = Bytes::from_static(b"other");
        rejected(vec![other_data], "unsupported nested cross-chain call");
        rejected(
            vec![callback.clone(), callback],
            "observation made 1 of 2 claimed static callbacks",
        );
    }
}
