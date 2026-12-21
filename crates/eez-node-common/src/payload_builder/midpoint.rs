//! Advance each possible Sync state through the bodies already published in this window.
use super::*;
use alloy_primitives::B256;
use eez_primitives::{Block, engine::MidpointAdmission};
use evm2::block::BundleState;
use reth_primitives_traits::{Block as _, SealedHeader};
use reth_storage_api::{EvmStateProviderAdapter, StateProviderBox};

// Database and handler failures can also be wrapped as validation errors.
pub(super) fn can_hold(error: &BlockExecutionError) -> bool {
    matches!(
        error.as_validation(),
        Some(
            BlockValidationError::InvalidTx { .. }
                | BlockValidationError::TransactionGasLimitMoreThanAvailableBlockGas { .. }
        )
    )
}

// Rebuild the cache from the merged bundle, so wipes in earlier blocks still
// mask the base provider and later wipes discard older speculative slots.
fn branch_db(
    base: StateProviderBox,
    bundle: &BundleState,
    hashes: &[(u64, B256)],
) -> impl evm2::evm::Database + use<> {
    let db = StateProviderDatabase::new(EvmStateProviderAdapter(base));
    let mut overlay = evm2::evm::CacheDB::new(evm2::evm::Db::new(db));
    overlay.cache.contracts.clone_from(&bundle.contracts);
    for (addr, account) in &bundle.state {
        overlay.cache.accounts.insert(*addr, account.info.clone());
        let storage = overlay.cache.storage.entry(*addr).or_default();
        storage.wiped = account.status.is_storage_known();
        storage.slots.extend(
            account
                .storage
                .iter()
                .map(|(key, slot)| (*key, slot.present_value)),
        );
    }
    for (number, hash) in hashes {
        overlay.insert_block_hash(&U256::from(*number), hash);
    }
    overlay
}

pub(super) fn parents<E, C>(
    inputs: &MidpointAdmission,
    selected: &SealedHeader,
    evm: &E,
    client: &C,
) -> Result<Vec<(SealedHeader, impl evm2::evm::Database)>, PayloadBuilderError>
where
    E: ConfigureEvm<Primitives = EezPrimitives, NextBlockEnvCtx = NextBlockEnvAttributes>,
    C: StateProviderFactory,
{
    use reth_evm::execute::Executor;
    use reth_primitives_traits::SealedBlock;
    if inputs.published_children.len() > 2 {
        return Err(invalid("midpoint child depth exceeds target"));
    }
    let children = inputs
        .published_children
        .iter()
        .map(|raw| {
            alloy_rlp::decode_exact::<Block>(raw)
                .map(SealedBlock::seal_slow)
                .map_err(PayloadBuilderError::other)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut expected = selected.hash();
    for child in children.iter().rev() {
        if child.hash() != expected {
            return Err(invalid("midpoint child lineage mismatch"));
        }
        expected = child.header().parent_hash;
    }

    let mut parents = Vec::with_capacity(inputs.parents.len());
    for raw in &inputs.parents {
        let prefix = SealedBlock::seal_slow(
            alloy_rlp::decode_exact::<Block>(raw).map_err(PayloadBuilderError::other)?,
        );
        let mut parent = prefix.sealed_header().clone();
        let base_hash = parent.parent_hash;
        if parent.number.checked_add(children.len() as u64) != Some(selected.number)
            || inputs.common_parent != Some(base_hash)
            || (children.is_empty() && base_hash != selected.parent_hash)
        {
            return Err(invalid("invalid midpoint Sync height or parent"));
        }
        let base = client.state_by_block_hash(base_hash)?;
        let db = StateProviderDatabase::new(EvmStateProviderAdapter(base.as_ref()));
        let block = prefix
            .clone_block()
            .try_into_recovered()
            .map_err(PayloadBuilderError::other)?;
        let mut state = evm
            .executor(db)
            .execute(&block)
            .map_err(PayloadBuilderError::other)?
            .state;
        if base.state_root(base.hashed_post_state(&state)?)? != parent.state_root {
            return Err(invalid("invalid midpoint Sync root"));
        }
        let mut hashes = vec![(parent.number, parent.hash())];
        for child in &children {
            let header = child.header();
            let body = child.body();
            let has_history = body
                .transactions
                .first()
                .is_some_and(EezTxEnvelope::is_history);
            let env = NextBlockEnvAttributes {
                timestamp: header.timestamp,
                suggested_fee_recipient: header.beneficiary,
                prev_randao: if has_history {
                    header.mix_hash
                } else {
                    parent.mix_hash
                },
                gas_limit: header.gas_limit,
                parent_beacon_block_root: header.parent_beacon_block_root,
                withdrawals: body.withdrawals.clone(),
                extra_data: header.extra_data.clone(),
                slot_number: header.slot_number(),
            };
            let db = branch_db(client.state_by_block_hash(base_hash)?, &state, &hashes);
            let mut builder = evm
                .builder_for_next_block(db, &parent, env)
                .map_err(PayloadBuilderError::other)?;
            builder.apply_pre_execution_changes()?;
            for tx in &body.transactions {
                let recovered = tx
                    .clone()
                    .try_into_recovered()
                    .map_err(|_| invalid("invalid published signature"))?;
                if builder
                    .execute_transaction_with_commit_condition(recovered, |result, _| {
                        if result.is_success() {
                            reth_evm::CommitChanges::Yes
                        } else {
                            reth_evm::CommitChanges::No
                        }
                    })?
                    .is_none()
                {
                    return Err(invalid(
                        "published transaction fails on viable midpoint branch",
                    ));
                }
            }
            // finish computes the block hash with the cumulative root on the common
            // base. The following tick can now observe this exact hash via BLOCKHASH.
            let outcome = builder.finish_with_state_root(base.as_ref(), |output| {
                state.extend(output.state.clone());
                let hashed = base
                    .hashed_post_state(&state)
                    .map_err(BlockExecutionError::other)?;
                let root = base
                    .state_root(hashed)
                    .map_err(BlockExecutionError::other)?;
                Ok(Some((root, Default::default())))
            })?;
            parent = outcome.block.sealed_header().clone();
            hashes.push((parent.number, parent.hash()));
        }
        parents.push((parent, branch_db(base, &state, &hashes)));
    }
    Ok(parents)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::Address;
    use evm2::block::bundle_state::{AccountStatus, BundleAccount, StorageSlot};
    use evm2::evm::Database;
    use reth_provider::test_utils::{ExtendedAccount, MockEthProvider};

    #[test]
    fn only_transaction_rejections_can_be_held() {
        assert!(can_hold(
            &BlockValidationError::TransactionGasLimitMoreThanAvailableBlockGas {
                transaction_gas_limit: 21_000,
                block_available_gas: 20_999,
            }
            .into()
        ));
        assert!(!can_hold(&BlockExecutionError::msg("state unavailable")));
        assert!(!can_hold(
            &BlockValidationError::IncrementBalanceFailed.into()
        ));
    }

    #[test]
    fn later_wipe_masks_both_earlier_child_and_base_storage() {
        let address = Address::with_last_byte(1);
        let backing = MockEthProvider::default();
        backing.add_account(
            address,
            ExtendedAccount::new(1, U256::ZERO).extend_storage([(B256::ZERO, U256::from(9))]),
        );
        let writes = |key: u64, value: u64, status| {
            let storage = [(
                U256::from(key),
                StorageSlot::new_changed(U256::ZERO, U256::from(value)),
            )]
            .into_iter()
            .collect();
            let account = BundleAccount::new(
                Some(Default::default()),
                Some(Default::default()),
                storage,
                status,
            );
            let mut state = BundleState::default();
            state.extend_state([(address, account)].into_iter().collect());
            state
        };
        let mut state = writes(1, 7, AccountStatus::Changed);
        state.extend(writes(2, 5, AccountStatus::DestroyedChanged));
        let mut db = branch_db(Box::new(backing), &state, &[]);
        for (key, value) in [(0, 0), (1, 0), (2, 5)] {
            assert_eq!(
                db.get_storage(&address, &U256::from(key)).unwrap(),
                U256::from(value)
            );
        }
    }
}
