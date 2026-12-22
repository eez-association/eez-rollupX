use super::*;
use crate::testkit::{
    capture_provider::Provider,
    history_observations::{apply_bundle, database, witness},
};
use alloy_consensus::{TxReceipt, transaction::Recovered};
use eez_primitives::EezTxEnvelope;
use reth_evm::{BlockExecutor, BlockTransactionResult, ConfigureEvm, execute::Executor as _};
use reth_primitives_traits::{Block as _, SealedBlock, SealedHeader};
use reth_storage_api::{HashedPostStateProvider, StateRootProvider};
use serde_json::json;

const PER_WAVE: usize = 336;

fn signed(
    key: &PrivateKeySigner,
    nonce: u64,
    to: Address,
    input: Bytes,
) -> Recovered<EezTxEnvelope> {
    let tx = TxLegacy {
        chain_id: Some(1),
        nonce,
        gas_price: 10_000_000_000,
        gas_limit: 90_000,
        to: TxKind::Call(to),
        input,
        ..Default::default()
    };
    let signature = Signature::from(
        key.credential()
            .sign_prehash_recoverable(tx.signature_hash().as_slice())
            .unwrap(),
    );
    let envelope: EezTxEnvelope = tx.into_signed(signature).into();
    let signer = envelope.recover_signer().unwrap();
    assert_eq!(signer, key.address());
    Recovered::new_unchecked(envelope, signer)
}

fn child_template(parent: &Header) -> Block {
    Block::new(
        Header {
            parent_hash: parent.hash_slow(),
            number: parent.number + 1,
            timestamp: parent.timestamp + 2,
            gas_used: 0,
            base_fee_per_gas: parent.next_block_base_fee(eez_protocol::l2::BASE_FEE_PARAMS),
            ..parent.clone()
        },
        alloy_consensus::BlockBody {
            withdrawals: Some(Default::default()),
            ..Default::default()
        },
    )
}

/// On every +8 parent the complete ordered B wave fits. A needs both deliveries.
#[test]
#[ignore = "explicit private offline eligibility oracle"]
fn offline_midpoint_eligible_set() {
    for groups in 0..=2 {
        let fixture = sample(groups);
        let parent: Block = alloy_rlp::decode_exact(&fixture.blocks[5].rlp).unwrap();
        let template = SealedBlock::seal_slow(child_template(&parent.header));
        let b = sender(0x33);
        for stride in [0u64, 8192] {
            let db = database(&fixture.capture_states[6]);
            let mut executor = fixture
                .capture_config
                .executor_for_block(db, &template)
                .unwrap();
            executor.apply_pre_execution_changes().unwrap();
            let a = signed(&sender(0x22), 0, PROBE, Bytes::new());
            let pending = executor.execute_transaction_without_commit(a).unwrap();
            assert_eq!(pending.result().result.is_success(), groups == 2);
            // Leave A uncommitted even where it succeeds. Only B passes every branch.
            for nonce in 0..PER_WAVE {
                let input = [
                    U256::from(nonce * 8).to_be_bytes::<32>(),
                    U256::from(stride).to_be_bytes::<32>(),
                ]
                .concat()
                .into();
                let tx = signed(&b, nonce as u64, READER, input);
                let result = executor.execute_transaction_without_commit(tx).unwrap();
                assert!(result.result().result.is_success());
                executor.commit_transaction(result).unwrap();
            }
            assert_eq!(executor.finish().unwrap().result.receipts.len(), PER_WAVE);
        }
    }
}

mod outcomes;
