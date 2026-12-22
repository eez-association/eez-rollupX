//! Execution control with an explicitly selected prefix. Canonical L1 selection belongs to the process test.
use super::*;

#[tokio::test]
#[ignore = "private settlement prefix execution control"]
async fn prescribed_settlement_prefixes() {
    let fixtures: Vec<_> = (0..3).map(sample).collect();
    let service = state(&fixtures[2]);
    let input = full_request(&fixtures, &service, None);
    let digest = recompute_window_public_inputs_for_state(&service, &input);
    let server = prototype_server(service.clone()).await;
    assert_attestation(
        &server.attest(input).await,
        digest,
        service.attester.address(),
    );

    let a = signed(&sender(0x22), 0, PROBE, Bytes::new());
    let b = signed(&sender(0x33), 0, sender(0x22).address(), Bytes::new());
    let mut child_hashes = std::collections::HashSet::new();
    for (groups, fixture) in fixtures.iter().enumerate() {
        let config = &fixture.capture_config;
        let sync: Block = alloy_rlp::decode_exact(&fixture.blocks[5].rlp).unwrap();
        let base: Block = alloy_rlp::decode_exact(&fixture.blocks[4].rlp).unwrap();
        assert_eq!(sync.header.timestamp, l1_parent().timestamp + 6);
        let mut parent = sync.header.clone();
        let mut alloc = fixture.capture_states[6].clone();
        let mut chain = vec![sync];
        let mut receipts = Vec::new();
        for tick in [8, 10, 12, 14] {
            let mut block = child_template(&parent);
            let sealed = SealedBlock::seal_slow(block.clone());
            let mut executor = config
                .executor_for_block(database(&alloc), &sealed)
                .unwrap();
            executor.apply_pre_execution_changes().unwrap();
            if tick == 8 || tick == 14 {
                let pending = executor
                    .execute_transaction_without_commit(a.clone())
                    .unwrap();
                assert_eq!(pending.result().result.is_success(), groups == 2);
                // Before resolution A fails the all-prefix rule. After resolution only
                // the selected state is relevant, and a failed call stays pending.
                if tick == 14 && groups == 2 {
                    executor.commit_transaction(pending).unwrap();
                    block.body.transactions.push(a.clone().into_inner());
                }
            }
            if tick == 8 {
                let result = executor
                    .execute_transaction_without_commit(b.clone())
                    .unwrap();
                assert!(result.result().result.is_success());
                executor.commit_transaction(result).unwrap();
                block.body.transactions.push(b.clone().into_inner());
            }
            let output = executor.finish().unwrap();
            let provider = Provider::new(&alloc, &[alloy_rlp::encode(&parent)]);
            let root = provider
                .state_root(provider.hashed_post_state(&output.state).unwrap())
                .unwrap();
            let assembled = eez_driver::derivation::reassemble_full_from_replay(
                config,
                &SealedHeader::seal_slow(parent),
                &block,
                &output,
                root,
            )
            .unwrap();
            if tick == 8 {
                assert!(child_hashes.insert(assembled.header.hash_slow()));
            }
            apply_bundle(&mut alloc, &output.state, None);
            parent = assembled.header.clone();
            receipts.push(output.result.receipts);
            chain.push(assembled);
        }
        // Decode the serialized branch and execute it from +4 without using any
        // producer child state or accepting a supplied root as the replay output.
        let mut replay_state = fixture.capture_states[5].clone();
        let mut replay_parent = base.header;
        let mut rows = Vec::new();
        for (i, published) in chain.iter().enumerate() {
            let block: Block = alloy_rlp::decode_exact(alloy_rlp::encode(published)).unwrap();
            assert_eq!(block.header.parent_hash, replay_parent.hash_slow());
            assert_eq!(witness(&replay_state).0, replay_parent.state_root);
            let mut db = database(&replay_state);
            let result = config
                .executor(&mut db)
                .execute(&block.clone().try_into_recovered().unwrap())
                .unwrap();
            if i > 0 {
                assert_eq!(result.result.receipts, receipts[i - 1]);
            }
            assert!(result.result.receipts.iter().all(TxReceipt::status));
            apply_bundle(&mut replay_state, &result.state, None);
            let root = witness(&replay_state).0;
            assert_eq!(root, block.header.state_root);
            let reconstructed = eez_driver::derivation::reassemble_full_from_replay(
                config,
                &SealedHeader::seal_slow(replay_parent),
                &block,
                &result,
                root,
            )
            .unwrap();
            let hash = reconstructed.header.hash_slow();
            assert_eq!(hash, block.header.hash_slow());
            replay_parent = reconstructed.header;
            rows.push(json!({"tick":6+2*i,"hash":hash,"state_root":root,"txs":block.body.transactions.len()}));
        }
        println!(
            "MIDPOINT_PREFIX_CONTROL {}",
            json!({"groups":groups,"B_tick":8,"A_tick":(groups==2).then_some(14),"replay":rows})
        );
    }
}
