//! L2 payload execution adapted from the pinned Reth builder (MIT/Apache-2.0).
//!
//! <https://github.com/paradigmxyz/reth/blob/444e867155c2a7a4c028e479ca7201b0b6871579/crates/ethereum/payload/src/lib.rs>
//!
//! Reth fixes its public builder to Ethereum primitives. This adapter selects
//! native-capable EEZ storage/receipts, prepends the recorded history transaction,
//! rejects blobs and native transactions from the pool, and retains the current state-provider and state-root task APIs.
//! The caller retains the fork's DA sizing, ownership and cancellation policy.

mod midpoint;

use alloy_consensus::{BlockHeader, Transaction, Typed2718, transaction::TxHashRef};
use alloy_eips::Decodable2718 as _;
use alloy_primitives::U256;
use alloy_rlp::Encodable;
use eez_primitives::engine::EezPayloadAttributes as EthPayloadAttributes;
use eez_primitives::{EezPrimitives, EezTxEnvelope, engine::EezBuiltPayload};
use reth_basic_payload_builder::{BuildArguments, BuildOutcome, PayloadConfig, is_better_payload};
use reth_chainspec::{ChainSpecProvider, EthereumHardforks};
use reth_consensus_common::validation::MAX_RLP_BLOCK_SIZE;
use reth_errors::{BlockExecutionError, BlockValidationError, ConsensusError};
use reth_ethereum_payload_builder::EthereumBuilderConfig;
use reth_evm::database::StateProviderDatabase;
use reth_evm::{
    BlockExecutor, BlockTransactionResult, ConfigureEvm, EvmEnv, NextBlockEnvAttributes,
    OnStateHook,
    execute::{BlockBuilder, BlockBuilderOutcome},
};
use reth_execution_cache::{CachedStateMetrics, CachedStateMetricsSource, CachedStateProvider};
use reth_payload_primitives::{PayloadAttributes, PayloadBuilderError};
use reth_primitives_traits::SignedTransaction as _;
use reth_primitives_traits::transaction::error::InvalidTransactionError;
use reth_storage_api::{EvmStateProvider, StateProvider, StateProviderFactory};
use reth_transaction_pool::{
    BestTransactions, BestTransactionsAttributes, PoolTransaction, ValidPoolTransaction,
    error::InvalidPoolTransactionError,
};
use std::sync::Arc;
use tracing::{debug, trace, warn};

type BestTransactionsIter<Tx> = Box<dyn BestTransactions<Item = Arc<ValidPoolTransaction<Tx>>>>;

/// Build-local exclusion. The next payload starts with a fresh pool iterator.
#[derive(Debug, thiserror::Error)]
#[error("ordinary transaction is held until it succeeds on all viable parents")]
pub(crate) struct MidpointHold;

impl reth_transaction_pool::error::PoolTransactionError for MidpointHold {
    fn is_bad_transaction(&self) -> bool {
        false
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

fn invalid(reason: &'static str) -> PayloadBuilderError {
    PayloadBuilderError::other(std::io::Error::other(reason))
}

pub fn build_payload<EvmConfig, Client, Tx, F>(
    evm_config: EvmConfig,
    client: Client,
    builder_config: EthereumBuilderConfig,
    args: BuildArguments<EthPayloadAttributes, EezBuiltPayload>,
    best_txs: F,
) -> Result<BuildOutcome<EezBuiltPayload>, PayloadBuilderError>
where
    EvmConfig: ConfigureEvm<Primitives = EezPrimitives, NextBlockEnvCtx = NextBlockEnvAttributes>,
    Client: StateProviderFactory + ChainSpecProvider<ChainSpec: EthereumHardforks>,
    Tx: PoolTransaction<Consensus = EezTxEnvelope>,
    F: FnOnce(BestTransactionsAttributes) -> BestTransactionsIter<Tx>,
{
    let BuildArguments {
        mut cached_reads,
        execution_cache,
        mut state_root_handle,
        config,
        cancel,
        best_payload,
    } = args;
    let PayloadConfig {
        parent_header,
        attributes,
        payload_id,
        ..
    } = config;
    let skip_state_root = builder_config.skip_state_root;

    let state_provider = client.state_by_block_hash(parent_header.hash())?;
    let evm_state_provider = (&state_provider).into_evm_state_provider();
    let cached_state_provider = execution_cache.map(|execution_cache| {
        CachedStateProvider::new(
            &evm_state_provider,
            execution_cache.cache().clone(),
            // It's ok to recreate the cache every time, because it's cheap to do so for a vanilla
            // Ethereum builder every 12s.
            Some(CachedStateMetrics::zeroed(
                CachedStateMetricsSource::Builder,
            )),
        )
    });
    let state = StateProviderDatabase::new(
        cached_state_provider
            .as_ref()
            .map(|provider| provider as &dyn EvmStateProvider)
            .unwrap_or(&evm_state_provider),
    );
    let chain_spec = client.chain_spec();
    let is_amsterdam = chain_spec.is_amsterdam_active_at_timestamp(attributes.timestamp());
    let db = cached_reads.as_db_mut(state);

    let evm_config = evm_config.with_jit_support();
    let next_attributes = NextBlockEnvAttributes {
        timestamp: attributes.timestamp(),
        suggested_fee_recipient: attributes.suggested_fee_recipient,
        prev_randao: attributes.prev_randao,
        gas_limit: builder_config
            .gas_limit_with_target(parent_header.gas_limit, attributes.target_gas_limit()),
        parent_beacon_block_root: attributes.parent_beacon_block_root(),
        withdrawals: attributes.withdrawals.clone().map(Into::into),
        extra_data: builder_config.extra_data.clone(),
        slot_number: attributes.slot_number(),
    };
    let mut builder = evm_config
        .builder_for_next_block(db, &parent_header, next_attributes.clone())
        .map_err(PayloadBuilderError::other)?;

    debug!(target: "payload_builder", id=%payload_id, parent_header = ?parent_header.hash(), parent_number = parent_header.number, "building new payload");
    let mut cumulative_tx_gas_used = 0;
    let mut block_regular_gas_used = 0;
    let mut block_state_gas_used = 0;
    if is_amsterdam {
        builder.executor_mut().enable_block_access_list_builder();
    }
    let block_gas_limit = builder
        .evm_env()
        .block_env()
        .gas_limit
        .saturating_to::<u64>();
    let tx_gas_limit_cap = builder.evm_env().regular_gas_limit_cap();
    let base_fee = builder.evm_env().block_base_fee();

    let mut best_txs = best_txs(BestTransactionsAttributes::new(base_fee, None));
    best_txs.skip_blobs();
    let mut total_fees = U256::ZERO;

    // Stream the executor's accepted state, including block-finalization cleanup.
    let use_state_root_task =
        if let Some(task) = state_root_handle.as_mut().filter(|_| !skip_state_root) {
            let mut hook = task.take_state_hook();
            builder.set_state_hook(move |state| hook.on_state(state))
        } else {
            false
        };

    builder.apply_pre_execution_changes().map_err(|err| {
        warn!(target: "payload_builder", %err, "failed to apply pre-execution changes");
        PayloadBuilderError::Internal(err.into())
    })?;

    let mut hold_pool = attributes.no_tx_pool;
    let branch_parents = if let Some(inputs) = attributes.midpoint.as_deref() {
        match midpoint::parents(inputs, &parent_header, &evm_config, &client) {
            Ok(parents) => parents,
            Err(error) => {
                warn!(%error, "holding ordinary pool without complete midpoint lineage");
                hold_pool = true;
                Vec::new()
            }
        }
    } else {
        Vec::new()
    };
    let (headers, databases): (Vec<_>, Vec<_>) = branch_parents.into_iter().unzip();
    let mut block_transactions_rlp_length = 0;
    let history = if let Some(raw) = &attributes.history_transaction {
        let tx = EezTxEnvelope::decode_2718_exact(raw).map_err(PayloadBuilderError::other)?;
        if !tx.is_history() {
            return Err(invalid("invalid history payload input"));
        }
        block_transactions_rlp_length = tx.length();
        Some(
            tx.try_into_recovered()
                .map_err(|_| invalid("history signer recovery failed"))?,
        )
    } else {
        None
    };
    let mut alternatives = Vec::with_capacity(headers.len());
    for (header, db) in headers.iter().zip(databases) {
        let mut env = next_attributes.clone();
        if history.is_none() {
            env.prev_randao = header.mix_hash;
        }
        let branch = (|| -> Result<_, PayloadBuilderError> {
            let mut alt = evm_config
                .builder_for_next_block(db, header, env)
                .map_err(PayloadBuilderError::other)?;
            alt.apply_pre_execution_changes()?;
            if let Some(tx) = &history {
                alt.execute_transaction(tx.clone())?;
            }
            Ok(alt)
        })();
        match branch {
            Ok(alt) => alternatives.push(alt),
            Err(error) => {
                warn!(%error, "holding ordinary pool without a viable midpoint execution environment");
                hold_pool = true;
                break;
            }
        }
    }

    if let Some(tx) = history {
        let gas = builder
            .execute_transaction(tx)
            .map_err(PayloadBuilderError::other)?;
        cumulative_tx_gas_used = gas.tx_gas_used();
        block_regular_gas_used = cumulative_tx_gas_used;
    }

    if let Some(recorded) = attributes.midpoint.as_ref().and_then(|m| m.replay.as_ref()) {
        if !attributes.no_tx_pool {
            return Err(invalid("invalid midpoint replay attributes"));
        }
        for raw in recorded {
            let tx = EezTxEnvelope::decode_2718_exact(raw).map_err(PayloadBuilderError::other)?;
            if !matches!(tx, EezTxEnvelope::Ethereum(_)) {
                return Err(invalid("invalid ordinary replay transaction"));
            }
            let tx = tx
                .try_into_recovered()
                .map_err(|_| invalid("invalid replay signature"))?;
            let gas = builder
                .execute_transaction_with_commit_condition(tx, |out, _| {
                    if out.is_success() {
                        evm2::block::CommitChanges::Yes
                    } else {
                        evm2::block::CommitChanges::No
                    }
                })
                .map_err(PayloadBuilderError::other)?;
            if gas.is_none() {
                return Err(invalid("recorded transaction reverted on replay"));
            }
        }
    }

    let is_osaka = chain_spec.is_osaka_active_at_timestamp(attributes.timestamp);

    let withdrawals_rlp_length = attributes
        .withdrawals
        .as_ref()
        .map(alloy_rlp::Encodable::length)
        .unwrap_or(0);

    if !hold_pool {
        'pool: while let Some(pool_tx) = best_txs.next() {
            // ensure we still have capacity for this transaction
            let exceeds_gas_limit = if is_amsterdam {
                let regular_available_gas = block_gas_limit.saturating_sub(block_regular_gas_used);
                let state_available_gas = block_gas_limit.saturating_sub(block_state_gas_used);
                let regular_tx_gas_limit = pool_tx.gas_limit().min(tx_gas_limit_cap);

                if regular_tx_gas_limit > regular_available_gas {
                    Some((regular_tx_gas_limit, regular_available_gas))
                } else if pool_tx.gas_limit() > state_available_gas {
                    Some((pool_tx.gas_limit(), state_available_gas))
                } else {
                    None
                }
            } else {
                let block_available_gas = block_gas_limit.saturating_sub(cumulative_tx_gas_used);
                (pool_tx.gas_limit() > block_available_gas)
                    .then_some((pool_tx.gas_limit(), block_available_gas))
            };

            if let Some((transaction_gas_limit, block_available_gas)) = exceeds_gas_limit {
                // we can't fit this transaction into the block, so we need to mark it as invalid
                // which also removes all dependent transaction from the iterator before we can
                // continue
                best_txs.mark_invalid(
                    &pool_tx,
                    InvalidPoolTransactionError::ExceedsGasLimit(
                        transaction_gas_limit,
                        block_available_gas,
                    ),
                );
                continue;
            }

            // check if the job was cancelled, if so we can exit early
            if cancel.is_cancelled() {
                return Ok(BuildOutcome::Cancelled);
            }

            // convert tx to a signed transaction
            let tx = pool_tx.to_consensus();
            // The pool contributes only user Ethereum transactions. Guard even a
            // custom pool/iterator that bypassed the public admission validator.
            if tx.is_eip4844() || !matches!(tx.inner(), EezTxEnvelope::Ethereum(_)) {
                best_txs.mark_invalid(
                    &pool_tx,
                    InvalidPoolTransactionError::Consensus(
                        InvalidTransactionError::TxTypeNotSupported,
                    ),
                );
                continue;
            }

            let tx_rlp_len = tx.inner().length();

            let estimated_block_size_with_tx =
                block_transactions_rlp_length + tx_rlp_len + withdrawals_rlp_length + 1024; // 1Kb of overhead for the block header

            if is_osaka && estimated_block_size_with_tx > MAX_RLP_BLOCK_SIZE {
                best_txs.mark_invalid(
                    &pool_tx,
                    InvalidPoolTransactionError::OversizedData {
                        size: estimated_block_size_with_tx,
                        limit: MAX_RLP_BLOCK_SIZE,
                    },
                );
                continue;
            }

            let miner_fee = tx.effective_tip_per_gas(base_fee);
            let tx_hash = *tx.tx_hash();

            // Keep each successful alternate result detached until the selected
            // branch also commits. A later branch may still reject this transaction.
            let mut branch_results = Vec::with_capacity(alternatives.len());
            for branch in &mut alternatives {
                match branch
                    .executor_mut()
                    .execute_transaction_without_commit(tx.clone())
                {
                    Ok(result) if result.result().result.is_success() => {
                        branch_results.push(result)
                    }
                    Err(error) if !midpoint::can_hold(&error) => {
                        return Err(PayloadBuilderError::evm(error));
                    }
                    Ok(_) | Err(_) => {
                        best_txs.mark_invalid(
                            &pool_tx,
                            InvalidPoolTransactionError::other(MidpointHold),
                        );
                        continue 'pool;
                    }
                }
            }
            let midpoint = attributes.midpoint.is_some();
            let gas_output = match builder.execute_transaction_with_commit_condition(
                tx,
                |out, _| {
                    if midpoint && !out.is_success() {
                        reth_evm::CommitChanges::No
                    } else {
                        reth_evm::CommitChanges::Yes
                    }
                },
            ) {
                Ok(Some(gas_output)) => gas_output,
                Err(BlockExecutionError::Validation(BlockValidationError::InvalidTx {
                    error,
                    ..
                })) if !midpoint => {
                    if error.is_nonce_too_low() {
                        // if the nonce is too low, we can skip this transaction
                        trace!(target: "payload_builder", %error, ?tx_hash, "skipping nonce too low transaction");
                    } else {
                        // if the transaction is invalid, we can skip it and all of its
                        // descendants
                        trace!(target: "payload_builder", %error, ?tx_hash, "skipping invalid transaction and its descendants");
                        best_txs.mark_invalid(
                            &pool_tx,
                            InvalidPoolTransactionError::Consensus(
                                InvalidTransactionError::TxTypeNotSupported,
                            ),
                        );
                    }
                    continue;
                }
                // The executor is the source of truth for block gas availability. Keep this
                // non-fatal in case local builder accounting diverges from executor rules.
                Err(BlockExecutionError::Validation(
                    BlockValidationError::TransactionGasLimitMoreThanAvailableBlockGas {
                        transaction_gas_limit,
                        block_available_gas,
                    },
                )) if !midpoint => {
                    trace!(target: "payload_builder", %transaction_gas_limit, %block_available_gas, ?tx_hash, "skipping transaction exceeding block gas limit");
                    best_txs.mark_invalid(
                        &pool_tx,
                        InvalidPoolTransactionError::ExceedsGasLimit(
                            transaction_gas_limit,
                            block_available_gas,
                        ),
                    );
                    continue;
                }
                Err(error) if !midpoint || !midpoint::can_hold(&error) => {
                    return Err(PayloadBuilderError::evm(error));
                }
                Ok(None) | Err(_) => {
                    // Invalidate only this build's nonce chain and refund its DA reservation.
                    best_txs
                        .mark_invalid(&pool_tx, InvalidPoolTransactionError::other(MidpointHold));
                    continue;
                }
            };

            block_transactions_rlp_length += tx_rlp_len;

            // update and add to total fees
            let gas_used = gas_output.tx_gas_used();
            let miner_fee = miner_fee.expect("fee is always valid; execution succeeded");
            total_fees += U256::from(miner_fee) * U256::from(gas_used);
            for (branch, result) in alternatives.iter_mut().zip(branch_results) {
                branch
                    .executor_mut()
                    .commit_transaction(result)
                    .map_err(PayloadBuilderError::other)?;
            }
            cumulative_tx_gas_used += gas_used;
            block_regular_gas_used += gas_output.regular_gas_used();
            block_state_gas_used += gas_output.state_gas_used();
        }
    }

    // check if we have a better block
    if !is_better_payload(best_payload.as_ref(), total_fees) {
        // Release db
        drop(builder);
        // can skip building the block
        return Ok(BuildOutcome::Aborted {
            fees: total_fees,
            cached_reads,
        });
    }

    let BlockBuilderOutcome {
        execution_result,
        block,
        block_access_list,
        ..
    } = if skip_state_root {
        debug!(
            target: "payload_builder",
            id = %payload_id,
            state_root = ?parent_header.state_root(),
            "skipping payload state-root computation"
        );
        builder.finish(
            state_provider.as_ref(),
            Some((parent_header.state_root(), Default::default())),
        )?
    } else if use_state_root_task {
        let mut task =
            state_root_handle.expect("state-root task exists when its hook was installed");
        // Finish execution before waiting: final cleanup is part of the streamed root.
        builder.finish_with_state_root(state_provider.as_ref(), |_| match task.state_root() {
            Ok(outcome) => Ok(Some((outcome.state_root, Arc::unwrap_or_clone(outcome.trie_updates)))),
            Err(err) => {
                warn!(target: "payload_builder", id=%payload_id, %err, "state-root job failed, falling back to sync state root");
                Ok(None)
            }
        })?
    } else {
        builder.finish(state_provider.as_ref(), None)?
    };

    let requests = chain_spec
        .is_prague_active_at_timestamp(attributes.timestamp)
        .then_some(execution_result.requests);

    debug!(target: "payload_builder", id=%payload_id, sealed_block_header = ?block.sealed_header(), "sealed built block");

    if is_osaka && block.rlp_length() > MAX_RLP_BLOCK_SIZE {
        return Err(PayloadBuilderError::other(ConsensusError::BlockTooLarge {
            rlp_length: block.rlp_length(),
            max_rlp_length: MAX_RLP_BLOCK_SIZE,
        }));
    }

    let block_access_list = block_access_list.map(|bal| bal.split().1);
    let payload = EezBuiltPayload::new(Arc::new(block), total_fees, requests, block_access_list);

    Ok(BuildOutcome::Better {
        payload,
        cached_reads,
    })
}

#[cfg(test)]
mod tests;
