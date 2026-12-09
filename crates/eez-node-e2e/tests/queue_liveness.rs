//! Queue liveness with actual execution, native blobs, ECDSA, and follower replay.

use std::{collections::HashSet, sync::Mutex, time::Duration};

use alloy_primitives::U256;
use alloy_provider::{Provider, ProviderBuilder};
use alloy_sol_types::SolCall;
use eez_testkit::{
    ANVIL_KEY_2, ANVIL_KEY_3, ANVIL_KEY_4, IValue, NativeL1Profile, NodeBinary, NodeConfig,
    NodeHandle, l2_balance, onchain_nonce, setup_cross_chain_with_profile, sign_and_send, wait_for,
    wait_for_receipt_or_failure, wait_for_safe_prefix_convergence, wait_for_with_failure,
};

const TIMEOUT: Duration = Duration::from_mins(3);

async fn escrow_recovery(profile: NativeL1Profile, limit: &str, withdrawal_count: u64) {
    let env = [
        ("EEZ_SETTLEMENT_PURE_L2_MODE", "interval".into()),
        ("EEZ_SETTLEMENT_PURE_L2_INTERVAL_MS", "900000".into()),
        ("EEZ_SETTLEMENT_MAX_UNSETTLED_L2_BLOCKS", "10000".into()),
        ("EEZ_MAX_SPECULATIVE_DEPTH", "0".into()),
        ("EEZ_MAX_USER_TXS_PER_BUNDLE", limit.into()),
        ("EEZ_L1_POSTBATCH_MAX_FEE_PER_GAS", "500000000000".into()),
        (
            "EEZ_L1_POSTBATCH_MAX_FEE_PER_BLOB_GAS",
            "100000000000".into(),
        ),
        ("EEZ_L1_POSTBATCH_MIN_PRIORITY_FEE", "1000000001".into()),
        ("RUST_LOG", "info".into()),
    ];
    let world = setup_cross_chain_with_profile(profile, &env).await.unwrap();
    let follower = NodeHandle::start(
        "queue-follower",
        &NodeConfig {
            binary: NodeBinary::Follower,
            genesis_path: Some(&world.cfg.l2_genesis.0),
        },
        &world.partial_follower_env(),
    )
    .await
    .unwrap();
    let l1 = ProviderBuilder::new().connect_http(world.l1_rpc().parse().unwrap());
    let l2 = ProviderBuilder::new().connect_http(world.l2_rpc().parse().unwrap());
    let composer = ProviderBuilder::new().connect_http(world.l2_xchain().parse().unwrap());
    let amount = U256::from(100_000_000_000_000_000u64);
    let recipient_before = l2_balance(&world.l1_rpc(), world.withdrawal_recipient)
        .await
        .unwrap();
    let nonce = onchain_nonce(&world.l2_rpc(), ANVIL_KEY_4).await.unwrap();
    let mut withdrawals = Vec::new();
    for offset in 0..withdrawal_count {
        withdrawals.push(
            sign_and_send(
                &world.l2_xchain(),
                ANVIL_KEY_4,
                world.l2_chain_id,
                nonce + offset,
                Some(world.withdrawal_proxy),
                amount,
                Vec::new(),
                600_000,
            )
            .await
            .unwrap(),
        );
    }
    let withdrawal = withdrawals[0];
    wait_for(TIMEOUT, || async {
        let queue: serde_json::Value = composer
            .client()
            .request("eez_getCrossChainQueueStatus", ())
            .await?;
        Ok((queue["blockedReasons"]["escrow"].as_u64().unwrap_or(0) > 0).then_some(()))
    })
    .await
    .unwrap_or_else(|e| {
        panic!(
            "withdrawal was not retained: {e:#}{}",
            world.settlement_diagnostics()
        )
    });

    let independent_nonce = onchain_nonce(&world.l2_rpc(), ANVIL_KEY_3).await.unwrap();
    let independent = sign_and_send(
        &world.l2_xchain(),
        ANVIL_KEY_3,
        world.l2_chain_id,
        independent_nonce,
        Some(world.outbound_proxy),
        U256::ZERO,
        IValue::setValueCall { v: U256::from(73) }.abi_encode(),
        400_000,
    )
    .await
    .unwrap();
    assert!(
        wait_for_receipt_or_failure(&world.node, &world.l2_rpc(), independent, TIMEOUT)
            .await
            .unwrap()
    );
    assert!(
        l2.get_transaction_receipt(withdrawal)
            .await
            .unwrap()
            .is_none()
    );

    // Observe actual repeated escrow evaluations, not merely elapsed blocks
    // or repeated reads of one cached status. Funding must remain recoverable
    // beyond upstream #139's three-attempt eviction threshold.
    let evaluated = Mutex::new(HashSet::new());
    wait_for_with_failure(
        TIMEOUT,
        || world.node.progress_failure(),
        || async {
            let status: serde_json::Value = composer
                .client()
                .request("eez_getCrossChainTransaction", (withdrawal,))
                .await?;
            let blocking = &status["blocking"];
            if blocking["current"] == true
                && blocking["condition"]["reason"] == "escrow"
                && let Some(hash) = blocking["sourceState"]["l1"]["hash"].as_str()
            {
                let mut evaluated = evaluated.lock().unwrap();
                evaluated.insert(hash.to_owned());
                return Ok((evaluated.len() >= 4).then_some(()));
            }
            Ok(None)
        },
    )
    .await
    .unwrap_or_else(|e| {
        panic!(
            "withdrawal did not survive four funding evaluations: {e:#}{}",
            world.settlement_diagnostics()
        )
    });

    let deposit_nonce = onchain_nonce(&world.l1_rpc(), ANVIL_KEY_2).await.unwrap();
    let deposit = sign_and_send(
        &world.l1_xchain(),
        ANVIL_KEY_2,
        l1.get_chain_id().await.unwrap(),
        deposit_nonce,
        Some(world.deposit_proxy),
        amount * U256::from(withdrawal_count),
        Vec::new(),
        600_000,
    )
    .await
    .unwrap();
    assert!(
        wait_for_receipt_or_failure(&world.node, &world.l1_rpc(), deposit, TIMEOUT)
            .await
            .unwrap()
    );
    for &hash in &withdrawals {
        assert!(
            wait_for_receipt_or_failure(&world.node, &world.l2_rpc(), hash, TIMEOUT)
                .await
                .unwrap_or_else(|e| panic!(
                    "funded withdrawal {hash} did not resume: {e:#}{}",
                    world.settlement_diagnostics()
                ))
        );
    }
    let last_withdrawal = *withdrawals.last().unwrap();
    let receipt = wait_for(TIMEOUT, || async {
        Ok(l2.get_transaction_receipt(last_withdrawal).await?)
    })
    .await
    .unwrap_or_else(|e| {
        panic!(
            "funded withdrawal did not resume: {e:#}{}",
            world.settlement_diagnostics()
        )
    });
    assert!(receipt.status());
    wait_for_safe_prefix_convergence(
        &[&world.node, &follower],
        receipt.block_number.unwrap(),
        TIMEOUT,
    )
    .await
    .unwrap();
    assert_eq!(
        l2_balance(&world.l1_rpc(), world.withdrawal_recipient)
            .await
            .unwrap(),
        recipient_before + amount * U256::from(withdrawal_count)
    );
    assert_eq!(
        onchain_nonce(&world.l2_rpc(), ANVIL_KEY_4).await.unwrap(),
        nonce + withdrawal_count
    );
    assert_eq!(
        world.node.log_count_matching(&["source blocked"]).unwrap(),
        0,
        "expected source waits must not flood the error log"
    );
    assert_eq!(
        world
            .node
            .signals_since(0)
            .unwrap()
            .iter()
            .filter(|event| event.name == "eez.held_pool.source_blocked"
                && event.fields["tx_hash"] == withdrawal.to_string())
            .count(),
        1,
        "an unchanged source condition is reported only once"
    );
    let events = world.node.signals_since(0).unwrap();
    let dispatches: Vec<_> = events
        .iter()
        .filter(|e| e.name == "eez.composer.bundle.dispatched")
        .collect();
    assert!(
        !dispatches.is_empty(),
        "attempt checks require actual dispatch events"
    );
    for event in dispatches {
        let attempts: Vec<u32> =
            serde_json::from_str(event.fields["attempt_counts"].as_str().unwrap()).unwrap();
        assert!(
            !attempts.is_empty(),
            "cross-chain dispatch must identify user attempts"
        );
        assert!(attempts.iter().all(|n| *n == 0));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn independent_sender_settles_while_an_included_inbound_waits_for_its_receipt() {
    use alloy_consensus::{SignableTransaction, TxEip1559, TxEnvelope};
    use alloy_eips::Encodable2718;
    use alloy_network::TxSignerSync;
    use eez_testkit::{DEV_CHAIN_ID, setup_cross_chain_with_target_rpc_faults};

    let world = setup_cross_chain_with_target_rpc_faults(&[
        ("EEZ_MAX_SPECULATIVE_DEPTH", "0".into()),
        ("EEZ_L1_POSTBATCH_MIN_PRIORITY_FEE", "1000000001".into()),
    ])
    .await
    .unwrap();
    let signer: alloy_signer_local::PrivateKeySigner = ANVIL_KEY_2.parse().unwrap();
    let mut tx = TxEip1559 {
        chain_id: DEV_CHAIN_ID,
        nonce: onchain_nonce(&world.l1_rpc(), ANVIL_KEY_2).await.unwrap(),
        to: world.setter_proxy.into(),
        gas_limit: 600_000,
        max_fee_per_gas: 100_000_000_000,
        max_priority_fee_per_gas: 1_000_000_000,
        input: IValue::setValueCall { v: U256::from(71) }
            .abi_encode()
            .into(),
        ..Default::default()
    };
    let signature = signer.sign_transaction_sync(&mut tx).unwrap();
    let envelope = TxEnvelope::from(tx.into_signed(signature));
    let source = *envelope.tx_hash();
    world.delay_source_receipt(Some(source)).unwrap();
    let ingress = ProviderBuilder::new().connect_http(world.l1_xchain().parse().unwrap());
    let accepted = ingress
        .send_raw_transaction(&envelope.encoded_2718())
        .await
        .unwrap();
    assert_eq!(*accepted.tx_hash(), source);
    assert!(
        wait_for_receipt_or_failure(&world.node, &world.l1_rpc(), source, TIMEOUT)
            .await
            .unwrap()
    );
    let composer = ProviderBuilder::new().connect_http(world.l2_xchain().parse().unwrap());
    let independent = sign_and_send(
        &world.l2_xchain(),
        ANVIL_KEY_3,
        world.l2_chain_id,
        onchain_nonce(&world.l2_rpc(), ANVIL_KEY_3).await.unwrap(),
        Some(world.outbound_proxy),
        U256::ZERO,
        IValue::setValueCall { v: U256::from(73) }.abi_encode(),
        400_000,
    )
    .await
    .unwrap();
    wait_for_with_failure(
        TIMEOUT,
        || world.node.progress_failure(),
        || async {
            let settled: serde_json::Value = composer
                .client()
                .request("eez_getCrossChainTransaction", (independent,))
                .await?;
            let original: serde_json::Value = composer
                .client()
                .request("eez_getCrossChainTransaction", (source,))
                .await?;
            let queue: serde_json::Value = composer
                .client()
                .request("eez_getCrossChainQueueStatus", ())
                .await?;
            let waiting = queue["inFlightItems"].as_array().is_some_and(|items| {
                items.iter().any(|item| {
                    item["hash"] == serde_json::json!(source)
                        && item["direction"] == "inbound"
                        && item["state"] == "awaiting_evidence"
                })
            });
            Ok((settled["ownership"]["reason"] == "Committed"
                && settled["ownership"]["canonical"]["hash"].is_string()
                && original["ownership"]["state"] == "awaiting_evidence"
                && waiting
                && queue.get("blockingAttempt") == Some(&serde_json::Value::Null))
            .then_some(()))
        },
    )
    .await
    .unwrap_or_else(|e| {
        panic!(
            "independent sender failed to settle during receipt lag: {e:#}{}",
            world.settlement_diagnostics()
        )
    });
    world.delay_source_receipt(None).unwrap();
    wait_for_with_failure(
        TIMEOUT,
        || world.node.progress_failure(),
        || async {
            let original: serde_json::Value = composer
                .client()
                .request("eez_getCrossChainTransaction", (source,))
                .await?;
            Ok((original["ownership"]["reason"] == "Committed"
                && original["ownership"]["canonical"]["hash"].is_string())
            .then_some(()))
        },
    )
    .await
    .unwrap_or_else(|e| {
        panic!(
            "source failed to reconcile after receipt returned: {e:#}{}",
            world.settlement_diagnostics()
        )
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn held_admission_detects_an_ordinary_transaction_behind_a_nonce_gap() {
    let world = setup_cross_chain_with_profile(NativeL1Profile::EthereumOsaka, &[])
        .await
        .unwrap();
    let nonce = onchain_nonce(&world.l2_rpc(), ANVIL_KEY_4).await.unwrap();
    let future = nonce + 1;
    let ordinary = sign_and_send(
        &world.l2_rpc(),
        ANVIL_KEY_4,
        world.l2_chain_id,
        future,
        Some(world.withdrawal_recipient),
        U256::ZERO,
        Vec::new(),
        21_000,
    )
    .await
    .unwrap();
    let l2 = ProviderBuilder::new().connect_http(world.l2_rpc().parse().unwrap());
    assert!(
        l2.get_transaction_by_hash(ordinary)
            .await
            .unwrap()
            .is_some()
    );
    let held = |nonce| {
        let front = world.l2_xchain();
        let chain = world.l2_chain_id;
        let proxy = world.withdrawal_proxy;
        async move {
            sign_and_send(
                &front,
                ANVIL_KEY_4,
                chain,
                nonce,
                Some(proxy),
                U256::from(100_000_000_000_000_000u64),
                Vec::new(),
                600_000,
            )
            .await
        }
    };
    // Empty escrow keeps the predecessor held, so the ordinary transaction
    // remains pooled behind the gap while the second source reaches admission.
    held(nonce).await.unwrap();
    let rejection = held(future).await.unwrap_err();
    assert!(
        format!("{rejection:#}").contains("source nonce already occupied in the ordinary L2 pool"),
        "{rejection:#}"
    );
    assert!(
        l2.get_transaction_receipt(ordinary)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ethereum_delayed_escrow_funding_with_normal_bundle_limit() {
    escrow_recovery(NativeL1Profile::EthereumOsaka, "12", 12).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ethereum_escrow_wait_allows_independent_senders_and_later_inbound_funding() {
    escrow_recovery(NativeL1Profile::EthereumOsaka, "1", 1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn gnosis_escrow_wait_allows_independent_senders_and_later_inbound_funding() {
    escrow_recovery(NativeL1Profile::GnosisPrague, "auto", 1).await;
}

/// Keep the dropped post's target unreadable until both the independent sender
/// and the retried source settle after a non-charging exclusion.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn outbound_prevention_rejects_reserved_cancel_and_settles_both_senders() {
    let world = eez_testkit::setup_cross_chain_with_target_rpc_faults(&[
        ("EEZ_MAX_SPECULATIVE_DEPTH", "0".into()),
        ("EEZ_L1_OBSERVATION_DEPTH_BLOCKS", "1".into()),
        ("EEZ_L1_POSTBATCH_MIN_PRIORITY_FEE", "1000000001".into()),
        ("EEZ_SETTLEMENT_PURE_L2_MODE", "interval".into()),
        ("EEZ_SETTLEMENT_PURE_L2_INTERVAL_MS", "900000".into()),
        ("EEZ_SETTLEMENT_MAX_UNSETTLED_L2_BLOCKS", "10000".into()),
    ])
    .await
    .unwrap();
    let front = ProviderBuilder::new().connect_http(world.l2_xchain().parse().unwrap());
    let l2 = ProviderBuilder::new().connect_http(world.l2_rpc().parse().unwrap());
    let nonce = onchain_nonce(&world.l2_rpc(), ANVIL_KEY_4).await.unwrap();
    let front_url = world.l2_xchain();
    let submit = |key, nonce, value: u64| {
        sign_and_send(
            &front_url,
            key,
            world.l2_chain_id,
            nonce,
            Some(world.outbound_proxy),
            U256::ZERO,
            IValue::setValueCall {
                v: U256::from(value),
            }
            .abi_encode(),
            600_000,
        )
    };
    world.drop_bundle_with_unreadable_target().unwrap();
    let source = submit(ANVIL_KEY_4, nonce, 200).await.unwrap();
    let dropped = wait_for(TIMEOUT, || async { world.dropped_bundle() })
        .await
        .unwrap();
    let raw: alloy_primitives::Bytes =
        serde_json::from_value(dropped["params"][0]["txs"][0].clone()).unwrap();
    let held_post = eez_blob_codec::pooled_blob_transaction_hash(&raw).unwrap();
    let owner: serde_json::Value = front
        .client()
        .request("eez_getCrossChainTransaction", (source,))
        .await
        .unwrap();
    let post = owner["transactions"]["postBatch"]["hash"].as_str().unwrap();
    assert!(
        world
            .node
            .signals_since(0)
            .unwrap()
            .iter()
            .any(|e| e.name == "eez.submitter.bundle.dispatch" && e.fields["tx_hash"] == post)
    );
    assert_eq!(held_post.to_string(), post);
    let rejected = sign_and_send(
        &world.l2_rpc(),
        ANVIL_KEY_4,
        world.l2_chain_id,
        nonce,
        Some(world.withdrawal_recipient),
        U256::ZERO,
        vec![],
        21_000,
    )
    .await
    .unwrap_err();
    assert!(
        format!("{rejected:#}").contains("nonce is reserved"),
        "{rejected:#}"
    );
    let peer = submit(
        ANVIL_KEY_3,
        onchain_nonce(&world.l2_rpc(), ANVIL_KEY_3).await.unwrap(),
        201,
    )
    .await
    .unwrap();
    wait_for_with_failure(
        TIMEOUT,
        || world.node.progress_failure(),
        || async {
            let events = world.node.signals_since(0)?;
            let overdue = events.iter().find(|e| {
                e.name == "eez.composer.settlement.observer_overdue"
                    && e.fields["post_batch"] == post
            });
            let uncharged = events.iter().any(|e| {
                e.name == "eez.composer.settlement.reconciled"
                    && e.fields["post_batch_hash"] == post
                    && e.fields["attempt_charge"] == "None"
                    && e.fields["outcomes"]
                        .as_str()
                        .is_some_and(|s| s.contains("Retryable"))
            });
            Ok(overdue
                .filter(|e| {
                    e.fields["scanned_through"].as_u64().unwrap()
                        > e.fields["target_block"].as_u64().unwrap()
                        && uncharged
                })
                .map(|_| ()))
        },
    )
    .await
    .unwrap_or_else(|e| {
        panic!(
            "no uncharged depth exclusion for {post}: {e:#}{}",
            world.settlement_diagnostics()
        )
    });
    let l1 = ProviderBuilder::new().connect_http(world.l1_rpc().parse().unwrap());
    assert!(
        l1.get_transaction_receipt(held_post)
            .await
            .unwrap()
            .is_none()
    );
    for hash in [peer, source] {
        wait_for_with_failure(
            TIMEOUT,
            || world.node.progress_failure(),
            || async {
                let status: serde_json::Value = front
                    .client()
                    .request("eez_getCrossChainTransaction", (hash,))
                    .await?;
                Ok((status["ownership"]["reason"] == "Committed"
                    && status["ownership"]["canonical"]["hash"].is_string())
                .then_some(()))
            },
        )
        .await
        .unwrap_or_else(|e| {
            panic!(
                "outbound {hash} did not settle: {e:#}{}",
                world.settlement_diagnostics()
            )
        });
        assert!(
            l2.get_transaction_receipt(hash)
                .await
                .unwrap()
                .unwrap()
                .status()
        );
    }
    world.restore_target_reads().unwrap();
    assert_eq!(
        onchain_nonce(&world.l2_rpc(), ANVIL_KEY_4).await.unwrap(),
        nonce + 1
    );
}
