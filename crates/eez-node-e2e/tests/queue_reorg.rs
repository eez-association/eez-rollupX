//! A real L1 fork while later cross-chain generations are still unresolved.
use alloy_primitives::U256;
use alloy_provider::{Provider, ProviderBuilder};
use alloy_rpc_types_eth::BlockNumberOrTag;
use alloy_sol_types::SolCall;
use eez_testkit::{
    ANVIL_KEY_4, CrossChainWorld, ExternalFollower, IValue, NodeBinary, NodeConfig, NodeHandle,
    l2_value, onchain_nonce, setup_cross_chain_with_l1_reorg, sign_and_send, wait_for,
    wait_for_safe_prefix_convergence,
};
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_mins(4);

/// Send an outbound action and wait until the native node settles its block.
/// An idle chain in these tests does not settle again within [`TIMEOUT`].
async fn settle_outbound_action(world: &CrossChainWorld, value: u64) -> anyhow::Result<u64> {
    let l2 = ProviderBuilder::new().connect_http(world.l2_rpc().parse()?);
    let trigger = sign_and_send(
        &world.l2_xchain(),
        ANVIL_KEY_4,
        world.l2_chain_id,
        onchain_nonce(&world.l2_rpc(), ANVIL_KEY_4).await?,
        Some(world.outbound_proxy),
        U256::ZERO,
        IValue::setValueCall {
            v: U256::from(value),
        }
        .abi_encode(),
        400_000,
    )
    .await?;
    let receipt = wait_for(TIMEOUT, || async {
        let Some(receipt) = l2.get_transaction_receipt(trigger).await? else {
            return Ok(None);
        };
        let Some(block) = receipt.block_number else {
            return Ok(None);
        };
        let safe = l2.get_block_by_number(BlockNumberOrTag::Safe).await?;
        Ok(safe
            .filter(|safe| safe.header.number >= block)
            .map(|_| receipt))
    })
    .await
    .map_err(|error| {
        anyhow::anyhow!(
            "settlement trigger {trigger} was not settled: {error:#}{}",
            world.settlement_diagnostics()
        )
    })?;
    anyhow::ensure!(receipt.status(), "settlement trigger {trigger} reverted");
    receipt
        .block_number
        .ok_or_else(|| anyhow::anyhow!("settlement trigger {trigger} has no block"))
}

/// A fork can invalidate imported history without removing any settlement.
/// Recovered ordinary transactions must retain local pool capacity and execute
/// once on the replacement history, without client resubmission.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn imported_history_reorg_recovers_twenty_ordinary_transactions_without_settlement() {
    use alloy_primitives::Bytes;
    use alloy_rpc_types_eth::TransactionRequest;
    use eez_protocol::l1_history::{HISTORY_ADDRESS, IL1BlockhashContract};
    use eez_testkit::{ANVIL_ADDR_3, ANVIL_KEY_1};

    let mut world = setup_cross_chain_with_l1_reorg(&[
        ("EEZ_SETTLEMENT_PURE_L2_MODE", "interval".into()),
        ("EEZ_SETTLEMENT_PURE_L2_INTERVAL_MS", "900000".into()),
        ("EEZ_SETTLEMENT_MAX_UNSETTLED_L2_BLOCKS", "10000".into()),
        ("EEZ_MAX_SPECULATIVE_DEPTH", "0".into()),
    ])
    .await
    .unwrap();
    let l1 = ProviderBuilder::new().connect_http(world.l1_rpc().parse().unwrap());
    let external = ExternalFollower::start(&world, "history-reorg")
        .await
        .unwrap();
    let l2 = ProviderBuilder::new().connect_http(world.l2_rpc().parse().unwrap());
    let setup_tip = l1.get_block_number().await.unwrap();
    let current = TransactionRequest::default().to(HISTORY_ADDRESS).input(
        Bytes::from(IL1BlockhashContract::getLatestImportedL1BlockCall {}.abi_encode()).into(),
    );
    // Fork only history produced after every fixture contract was installed.
    wait_for(TIMEOUT, || async {
        let source = l2.call(current.clone()).latest().await?;
        let source =
            IL1BlockhashContract::getLatestImportedL1BlockCall::abi_decode_returns(&source)?;
        Ok((source.number > setup_tip).then_some(()))
    })
    .await
    .unwrap();
    let before_chain = world.chain().snapshot().await.unwrap();
    assert_eq!(
        before_chain.batches_posted, 0,
        "fixture must have no accepted batch to remove"
    );
    assert_eq!(before_chain.state_root, world.cfg.initial_state);
    let balance = l2.get_balance(ANVIL_ADDR_3).await.unwrap();
    let nonce = onchain_nonce(&world.l2_rpc(), ANVIL_KEY_1).await.unwrap();
    let mut hashes = Vec::new();
    // Twenty exceeds Reth's external per-sender capacity of sixteen. Losing
    // local origin during rollback would drop a suffix of this nonce chain.
    for offset in 0..20 {
        hashes.push(
            sign_and_send(
                &world.l2_rpc(),
                ANVIL_KEY_1,
                world.l2_chain_id,
                nonce + offset,
                Some(ANVIL_ADDR_3),
                U256::from(9),
                vec![],
                21_000,
            )
            .await
            .unwrap(),
        );
    }
    let mut before = Vec::new();
    for hash in &hashes {
        let receipt = wait_for(TIMEOUT, || async {
            Ok(l2.get_transaction_receipt(*hash).await?)
        })
        .await
        .unwrap();
        assert!(receipt.status());
        before.push(receipt);
    }
    let original_origin = l2
        .call(TransactionRequest::default().to(HISTORY_ADDRESS).input(
            Bytes::from(IL1BlockhashContract::getLatestImportedL1BlockCall {}.abi_encode()).into(),
        ))
        .block(before[0].block_hash.unwrap().into())
        .await
        .unwrap();
    let original_origin =
        IL1BlockhashContract::getLatestImportedL1BlockCall::abi_decode_returns(&original_origin)
            .unwrap();
    assert!(
        original_origin.number > 1,
        "must fork an imported non-bootstrap source"
    );
    let old_source = l1
        .get_block_by_number(original_origin.number.into())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(old_source.header.hash, original_origin.hash);
    let ancestor = l1
        .get_block_by_number((original_origin.number - 1).into())
        .await
        .unwrap()
        .unwrap()
        .header;
    assert!(ancestor.number >= setup_tip);
    let replacement = world
        .l1_reorg_control
        .as_mut()
        .unwrap()
        .reorg_to(ancestor.number, ancestor.hash)
        .await
        .unwrap();
    assert_ne!(
        replacement["replacement"]["hash"],
        original_origin.hash.to_string()
    );
    world.node.wait_for_reorg_seen(TIMEOUT).await.unwrap();

    let mut repaired = Vec::new();
    for (hash, old) in hashes.iter().zip(&before) {
        let receipt = wait_for(TIMEOUT, || async {
            Ok(l2.get_transaction_receipt(*hash).await?
                .filter(|receipt| receipt.block_hash != old.block_hash))
        }).await.unwrap_or_else(|error| panic!(
            "ordinary source {hash} was not recovered after imported-history reorg: {error:#}{}",
            world.settlement_diagnostics()));
        assert!(receipt.status());
        repaired.push(receipt);
    }
    assert_eq!(
        onchain_nonce(&world.l2_rpc(), ANVIL_KEY_1).await.unwrap(),
        nonce + 20
    );
    assert_eq!(
        l2.get_balance(ANVIL_ADDR_3).await.unwrap(),
        balance + U256::from(180)
    );
    let after_chain = world.chain().snapshot().await.unwrap();
    assert_eq!(after_chain.batches_posted, 0);
    assert_eq!(after_chain.state_root, before_chain.state_root);

    let replaced = l1
        .get_block_by_number(original_origin.number.into())
        .await
        .unwrap()
        .unwrap()
        .header;
    assert_ne!(replaced.hash, original_origin.hash);
    let lookup = TransactionRequest::default().to(HISTORY_ADDRESS).input(
        Bytes::from(
            IL1BlockhashContract::getL1BlockHashCall {
                number: original_origin.number,
            }
            .abi_encode(),
        )
        .into(),
    );
    let history = l2.call(lookup.clone()).latest().await.unwrap();
    assert_eq!(
        IL1BlockhashContract::getL1BlockHashCall::abi_decode_returns(&history).unwrap(),
        replaced.hash
    );

    // A live outbound action makes the repaired ordinary prefix due. A fresh
    // follower has no access to the abandoned blocks or the producer's pool.
    let trigger = sign_and_send(
        &world.l2_xchain(),
        ANVIL_KEY_4,
        world.l2_chain_id,
        onchain_nonce(&world.l2_rpc(), ANVIL_KEY_4).await.unwrap(),
        Some(world.outbound_proxy),
        U256::ZERO,
        IValue::setValueCall { v: U256::from(73) }.abi_encode(),
        400_000,
    )
    .await
    .unwrap();
    let settled = wait_for(TIMEOUT, || async {
        let Some(receipt) = l2.get_transaction_receipt(trigger).await? else {
            return Ok(None);
        };
        let safe = l2.get_block_by_number(BlockNumberOrTag::Safe).await?;
        Ok(safe
            .filter(|safe| safe.header.number >= receipt.block_number.unwrap())
            .map(|_| receipt))
    })
    .await
    .unwrap_or_else(|error| {
        panic!(
            "repaired ordinary prefix was not settled: {error:#}{}",
            world.settlement_diagnostics()
        )
    });
    assert!(settled.status());
    if let Some(external) = &external {
        external
            .restart_and_check(settled.block_number.unwrap(), || {
                settle_outbound_action(&world, 74)
            })
            .await
            .unwrap();
    }
    let follower = NodeHandle::start(
        "history-reorg-ordinary-follower",
        &NodeConfig {
            binary: NodeBinary::Follower,
            genesis_path: Some(&world.cfg.l2_genesis.0),
        },
        &world.partial_follower_env(),
    )
    .await
    .unwrap();
    wait_for_safe_prefix_convergence(
        &[&world.node, &follower],
        settled.block_number.unwrap(),
        TIMEOUT,
    )
    .await
    .unwrap();
    let replay = ProviderBuilder::new().connect_http(follower.l2_rpc_url().parse().unwrap());
    for (hash, receipt) in hashes.iter().zip(&repaired) {
        let replayed = replay
            .get_transaction_receipt(*hash)
            .await
            .unwrap()
            .unwrap();
        assert!(replayed.status());
        assert_eq!(replayed.block_hash, receipt.block_hash);
    }
    assert_eq!(
        replay.get_balance(ANVIL_ADDR_3).await.unwrap(),
        balance + U256::from(180)
    );
    let replayed_history = replay.call(lookup).latest().await.unwrap();
    assert_eq!(
        IL1BlockhashContract::getL1BlockHashCall::abi_decode_returns(&replayed_history).unwrap(),
        replaced.hash
    );
    if let Some(external) = external {
        external.stop().await.unwrap();
    }
    world.node.assert_no_divergence_failure_logs();
    follower.assert_no_divergence_failure_logs();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn native_l1_reorg_recovers_confirmed_and_unresolved_source_generations_in_nonce_order() {
    use alloy_rpc_types_eth::BlockNumberOrTag::Finalized;
    use eez_testkit::block_number_and_hash_at;

    let env = [
        ("EEZ_SETTLEMENT_PURE_L2_MODE", "always".into()),
        ("EEZ_SETTLEMENT_MAX_UNSETTLED_L2_BLOCKS", "1800".into()),
        ("EEZ_MAX_SPECULATIVE_DEPTH", "0".into()),
        ("EEZ_MAX_USER_TXS_PER_BUNDLE", "1".into()),
        ("EEZ_L1_POSTBATCH_MAX_FEE_PER_GAS", "500000000000".into()),
        (
            "EEZ_L1_POSTBATCH_MAX_FEE_PER_BLOB_GAS",
            "100000000000".into(),
        ),
        ("EEZ_L1_POSTBATCH_MIN_PRIORITY_FEE", "1000000001".into()),
    ];
    let mut world = setup_cross_chain_with_l1_reorg(&env).await.unwrap();
    let follower = NodeHandle::start(
        "l1-reorg-follower",
        &NodeConfig {
            binary: NodeBinary::Follower,
            genesis_path: Some(&world.cfg.l2_genesis.0),
        },
        &world.partial_follower_env(),
    )
    .await
    .unwrap();
    let l1 = ProviderBuilder::new().connect_http(world.l1_rpc().parse().unwrap());
    let external = ExternalFollower::start(&world, "l1-reorg").await.unwrap();
    let l2 = ProviderBuilder::new().connect_http(world.l2_rpc().parse().unwrap());
    let composer = ProviderBuilder::new().connect_http(world.l2_xchain().parse().unwrap());
    let nonce = onchain_nonce(&world.l2_rpc(), ANVIL_KEY_4).await.unwrap();
    let mut sources = Vec::new();
    let send = |offset: u64| {
        let rpc = world.l2_xchain();
        let chain_id = world.l2_chain_id;
        let target = world.outbound_proxy;
        async move {
            sign_and_send(
                &rpc,
                ANVIL_KEY_4,
                chain_id,
                nonce + offset,
                Some(target),
                U256::ZERO,
                IValue::setValueCall {
                    v: U256::from(31 + offset),
                }
                .abi_encode(),
                400_000,
            )
            .await
        }
    };
    sources.push(send(0).await.unwrap());
    let original = wait_for(TIMEOUT, || async {
        let status: serde_json::Value = composer
            .client()
            .request("eez_getCrossChainTransaction", (sources[0],))
            .await?;
        if status["ownership"]["state"] != "terminal"
            || status["ownership"]["reason"] != "Committed"
        {
            return Ok(None);
        }
        Ok(l2.get_transaction_receipt(sources[0]).await?)
    })
    .await
    .unwrap_or_else(|e| {
        panic!(
            "first source did not settle: {e:#}{}",
            world.settlement_diagnostics()
        )
    });
    assert!(original.status());
    wait_for_safe_prefix_convergence(
        &[&world.node, &follower],
        original.block_number.unwrap(),
        TIMEOUT,
    )
    .await
    .unwrap();
    if let Some(external) = &external {
        external
            .wait_for_prefix(BlockNumberOrTag::Safe, original.block_number.unwrap())
            .await
            .unwrap();
    }
    // Exact-target retries can use a different post hash from the initial
    // dispatch. The reconciled owner identifies the actual canonical L1 block.
    let owner: serde_json::Value = composer
        .client()
        .request("eez_getCrossChainTransaction", (sources[0],))
        .await
        .unwrap();
    let first_height = owner["ownership"]["canonical"]["number"].as_u64().unwrap();
    let original_l1_hash = owner["ownership"]["canonical"]["hash"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        l1.get_block_by_number(first_height.into())
            .await
            .unwrap()
            .unwrap()
            .header
            .hash
            .to_string(),
        original_l1_hash
    );
    let ancestor = l1
        .get_block_by_number((first_height - 1).into())
        .await
        .unwrap()
        .unwrap();
    world.hold_next_bundle().unwrap();
    sources.push(send(1).await.unwrap());
    let mut held = wait_for(TIMEOUT, || async { world.held_bundle() })
        .await
        .unwrap();
    wait_for(TIMEOUT, || async {
        Ok(l2.get_transaction_receipt(sources[1]).await?)
    })
    .await
    .unwrap();
    sources.push(send(2).await.unwrap());
    let replacement = world
        .l1_reorg_control
        .as_mut()
        .unwrap()
        .reorg_to(ancestor.header.number, ancestor.header.hash)
        .await
        .unwrap();
    assert_eq!(
        replacement["replacement"]["number"],
        format!("0x{first_height:x}")
    );
    assert_ne!(replacement["replacement"]["hash"], original_l1_hash);
    // Release the obsolete later proof as an explicit exclusion only after
    // the confirmed predecessor's L1 ancestry has actually been replaced.
    held["params"][0]["txs"] = serde_json::json!([]);
    world.release_bundle(&held).unwrap();
    world.node.wait_for_reorg_seen(TIMEOUT).await.unwrap();
    follower.wait_for_reorg_seen(TIMEOUT).await.unwrap();
    let mut blocks = Vec::new();
    for (index, hash) in sources.iter().enumerate() {
        let repaired = wait_for(TIMEOUT, || async {
            let Some(receipt) = l2.get_transaction_receipt(*hash).await? else {
                return Ok(None);
            };
            let safe = l2
                .get_block_by_number(alloy_rpc_types_eth::BlockNumberOrTag::Safe)
                .await?;
            let owner: serde_json::Value = composer
                .client()
                .request("eez_getCrossChainTransaction", (*hash,))
                .await?;
            // The orphaned post may itself be re-included, legitimately
            // restoring the same L2 block. Require fresh canonical L1 evidence
            // instead of assuming a reorg must change the L2 execution hash.
            Ok(safe
                .filter(|safe| safe.header.number >= receipt.block_number.unwrap())
                .filter(|_| owner["ownership"]["reason"] == "Committed")
                .filter(|_| {
                    index != 0 || owner["ownership"]["canonical"]["hash"] != original_l1_hash
                })
                .map(|_| receipt))
        })
        .await
        .unwrap_or_else(|e| {
            panic!(
                "source generation {index} not recovered: {e:#}{}",
                world.settlement_diagnostics()
            )
        });
        assert!(repaired.status());
        blocks.push((repaired.block_number.unwrap(), repaired.block_hash.unwrap()));
    }
    assert!(
        blocks.windows(2).all(|pair| pair[0].0 < pair[1].0),
        "limit-one sources must execute in nonce order"
    );
    let &(covered, repaired_hash) = blocks.last().unwrap();
    wait_for_safe_prefix_convergence(&[&world.node, &follower], covered, TIMEOUT)
        .await
        .unwrap();
    assert_eq!(
        onchain_nonce(&world.l2_rpc(), ANVIL_KEY_4).await.unwrap(),
        nonce + 3
    );
    assert_eq!(
        l2_value(&world.l1_rpc(), world.outbound_value)
            .await
            .unwrap(),
        U256::from(33)
    );
    // After the checks above: the restart check settles one more action.
    if let Some(external) = &external {
        external
            .restart_and_check(covered, || settle_outbound_action(&world, 34))
            .await
            .unwrap();
    }
    // Finalize the replacement branch only after the three sources settled.
    // Both consumers must move the repaired prefix from safe to finalized.
    let first_repaired_height = blocks[0].0;
    let readers = [world.l2_rpc(), follower.l2_rpc_url()];
    for rpc in &readers {
        let (height, _) = block_number_and_hash_at(rpc, Finalized)
            .await
            .unwrap()
            .expect("fixture must expose its initial finalized L2 head");
        assert!(
            height < first_repaired_height,
            "{rpc} finalized {height} before L1 finalized the first repaired source at L2 height {first_repaired_height}"
        );
    }
    world
        .l1_reorg_control
        .as_mut()
        .unwrap()
        .finalize_head()
        .await
        .unwrap();
    eez_testkit::wait_for_tag_prefix_convergence(
        &[&world.node, &follower],
        Finalized,
        covered,
        TIMEOUT,
    )
    .await
    .unwrap();
    if let Some(external) = external {
        external.wait_for_prefix(Finalized, covered).await.unwrap();
        external.stop().await.unwrap();
    }
    if let Some(fresh) = ExternalFollower::start_fresh(&world, "l1-reorg-fresh")
        .await
        .unwrap()
    {
        fresh.wait_for_prefix(Finalized, covered).await.unwrap();
        fresh.stop().await.unwrap();
    }
    for rpc in &readers {
        assert_eq!(
            block_number_and_hash_at(rpc, covered.into()).await.unwrap(),
            Some((covered, repaired_hash)),
        );
    }
    for hash in sources {
        wait_for(TIMEOUT, || async {
            let status: serde_json::Value = composer
                .client()
                .request("eez_getCrossChainTransaction", (hash,))
                .await?;
            Ok((status["ownership"]["reason"] == "Committed").then_some(()))
        })
        .await
        .unwrap();
    }
}

/// A receipt index can continue to serve the old occurrence after a fork switch.
async fn canonical_receipt(
    provider: &impl Provider,
    hash: alloy_primitives::B256,
) -> anyhow::Result<Option<alloy_rpc_types_eth::TransactionReceipt>> {
    let Some(receipt) = provider.get_transaction_receipt(hash).await? else {
        return Ok(None);
    };
    let number = receipt
        .block_number
        .ok_or_else(|| anyhow::anyhow!("receipt lacks block number"))?;
    let block_hash = receipt
        .block_hash
        .ok_or_else(|| anyhow::anyhow!("receipt lacks block hash"))?;
    let canonical = provider.get_block_by_number(number.into()).await?;
    if let Some(block) = canonical.filter(|block| block.header.hash == block_hash) {
        anyhow::ensure!(
            block.transactions.hashes().any(|tx| tx == hash),
            "receipt hash missing from canonical body"
        );
        return Ok(Some(receipt));
    }
    Ok(None)
}

/// Fork away a valid withdrawal and admit a different outbound at its reopened
/// nonce. Restoring the original settlement supplies an already-spent canonical
/// nonce without admitting an ordinary transaction through a reserved nonce.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn outbound_recovery_restores_competing_spend_and_settles_successor_and_peer() {
    use alloy_consensus::{SignableTransaction, TxEip1559, TxEnvelope};
    use alloy_eips::Encodable2718;
    use alloy_network::TxSignerSync;
    use eez_testkit::{ANVIL_KEY_2, ANVIL_KEY_3};
    use serde_json::Value;

    let mut world = setup_cross_chain_with_l1_reorg(&[
        ("EEZ_MAX_SPECULATIVE_DEPTH", "0".into()),
        ("EEZ_SETTLEMENT_PURE_L2_MODE", "interval".into()),
        ("EEZ_SETTLEMENT_PURE_L2_INTERVAL_MS", "900000".into()),
        ("EEZ_SETTLEMENT_MAX_UNSETTLED_L2_BLOCKS", "10000".into()),
        ("EEZ_L1_POSTBATCH_MIN_PRIORITY_FEE", "1000000001".into()),
    ])
    .await
    .unwrap();
    let l1 = ProviderBuilder::new().connect_http(world.l1_rpc().parse().unwrap());
    let l2 = ProviderBuilder::new().connect_http(world.l2_rpc().parse().unwrap());
    let front = ProviderBuilder::new().connect_http(world.l2_xchain().parse().unwrap());
    let status = |hash| {
        front
            .client()
            .request::<_, Value>("eez_getCrossChainTransaction", (hash,))
    };
    // Setup installs the application on L2 before its first settlement.
    // Both branches must descend from a committed prefix containing that code.
    let warmup = sign_and_send(
        &world.l2_xchain(),
        ANVIL_KEY_3,
        world.l2_chain_id,
        onchain_nonce(&world.l2_rpc(), ANVIL_KEY_3).await.unwrap(),
        Some(world.outbound_proxy),
        U256::ZERO,
        IValue::setValueCall { v: U256::from(800) }.abi_encode(),
        600_000,
    )
    .await
    .unwrap();
    wait_for(TIMEOUT, || async {
        Ok((status(warmup).await?["ownership"]["reason"] == "Committed").then_some(()))
    })
    .await
    .unwrap();
    let parent = l1
        .get_block_by_number(alloy_eips::BlockNumberOrTag::Latest)
        .await
        .unwrap()
        .unwrap()
        .header;
    let amount = U256::from(100_000_000_000_000_000u64);
    let deposit = sign_and_send(
        &world.l1_xchain(),
        ANVIL_KEY_2,
        l1.get_chain_id().await.unwrap(),
        onchain_nonce(&world.l1_rpc(), ANVIL_KEY_2).await.unwrap(),
        Some(world.deposit_proxy),
        amount,
        vec![],
        600_000,
    )
    .await
    .unwrap();
    let nonce = onchain_nonce(&world.l2_rpc(), ANVIL_KEY_4).await.unwrap();
    let original = sign_and_send(
        &world.l2_xchain(),
        ANVIL_KEY_4,
        world.l2_chain_id,
        nonce,
        Some(world.withdrawal_proxy),
        amount,
        vec![],
        600_000,
    )
    .await
    .unwrap();
    let winning_block = wait_for(TIMEOUT, || async {
        let owner = status(original).await?;
        if owner["ownership"]["reason"] != "Committed" {
            return Ok(None);
        }
        let post = serde_json::from_value(owner["transactions"]["postBatch"]["hash"].clone())?;
        Ok(l1
            .get_transaction_receipt(post)
            .await?
            .and_then(|r| r.block_number.zip(r.block_hash)))
    })
    .await
    .unwrap();
    assert!(
        l1.get_transaction_receipt(deposit)
            .await
            .unwrap()
            .unwrap()
            .status()
    );
    assert!(
        canonical_receipt(&l2, original)
            .await
            .unwrap()
            .unwrap()
            .status()
    );

    world.pause_bundles_after(0).unwrap();
    world
        .l1_reorg_control
        .as_mut()
        .unwrap()
        .reorg_to(parent.number, parent.hash)
        .await
        .unwrap();
    wait_for(TIMEOUT, || async {
        let owner = status(original).await?;
        Ok((owner["lifecycle"] == "queued"
            && canonical_receipt(&l2, original).await?.is_none()
            && onchain_nonce(&world.l2_rpc(), ANVIL_KEY_4).await? == nonce)
            .then_some(()))
    })
    .await
    .unwrap_or_else(|e| {
        panic!(
            "original nonce did not reopen: {e:#}{}",
            world.settlement_diagnostics()
        )
    });

    let signer: alloy_signer_local::PrivateKeySigner = ANVIL_KEY_4.parse().unwrap();
    let mut replacement = TxEip1559 {
        chain_id: world.l2_chain_id,
        nonce,
        gas_limit: 600_000,
        max_fee_per_gas: 200_000_000_000,
        max_priority_fee_per_gas: 2_000_000_000,
        to: world.outbound_proxy.into(),
        input: IValue::setValueCall { v: U256::from(805) }
            .abi_encode()
            .into(),
        ..Default::default()
    };
    let signature = signer.sign_transaction_sync(&mut replacement).unwrap();
    let replacement = TxEnvelope::from(replacement.into_signed(signature));
    let source = *front
        .send_raw_transaction(&replacement.encoded_2718())
        .await
        .unwrap()
        .tx_hash();
    assert_ne!(source, original);
    let cursor = world.node.signal_cursor().unwrap();
    world.drop_next_bundle().unwrap();
    world.resume_bundles().unwrap();
    let post = wait_for(TIMEOUT, || async {
        let owner = status(source).await?;
        let Some(post) = owner["transactions"]["postBatch"]["hash"].as_str() else {
            return Ok(None);
        };
        Ok(world
            .node
            .signals_since(cursor)?
            .iter()
            .any(|e| e.name == "eez.submitter.bundle.dispatch" && e.fields["tx_hash"] == post)
            .then(|| post.parse::<alloy_primitives::B256>().unwrap()))
    })
    .await
    .unwrap_or_else(|e| {
        panic!(
            "replacement was never dispatched: {e:#}{}",
            world.settlement_diagnostics()
        )
    });
    world
        .l1_reorg_control
        .as_mut()
        .unwrap()
        .reorg_to(winning_block.0, winning_block.1)
        .await
        .unwrap();
    wait_for(TIMEOUT, || async {
        let owner = status(source).await?;
        Ok((owner["ownership"]["reason"] == "SourceNonceSpent"
            && owner["ownership"]["canonical"]["hash"].is_string())
        .then_some(()))
    })
    .await
    .unwrap_or_else(|e| {
        panic!(
            "replacement did not retire on restored history: {e:#}{}",
            world.settlement_diagnostics()
        )
    });
    assert!(canonical_receipt(&l1, post).await.unwrap().is_none());
    assert!(canonical_receipt(&l2, source).await.unwrap().is_none());
    assert!(
        canonical_receipt(&l2, original)
            .await
            .unwrap()
            .unwrap()
            .status()
    );
    let peer_nonce = onchain_nonce(&world.l2_rpc(), ANVIL_KEY_3).await.unwrap();
    for (key, next, value) in [
        (ANVIL_KEY_4, nonce + 1, 806),
        (ANVIL_KEY_3, peer_nonce, 807),
    ] {
        let user = sign_and_send(
            &world.l2_xchain(),
            key,
            world.l2_chain_id,
            next,
            Some(world.outbound_proxy),
            U256::ZERO,
            IValue::setValueCall {
                v: U256::from(value),
            }
            .abi_encode(),
            600_000,
        )
        .await
        .unwrap();
        wait_for(TIMEOUT, || async {
            Ok((status(user).await?["ownership"]["reason"] == "Committed").then_some(()))
        })
        .await
        .unwrap();
        assert!(
            canonical_receipt(&l2, user)
                .await
                .unwrap()
                .unwrap()
                .status()
        );
    }
    assert_eq!(
        status(source).await.unwrap()["ownership"]["reason"],
        "SourceNonceSpent"
    );
}

/// Resolve a real target+2 exclusion, let its automatic retry settle, then
/// select the fork containing the original at its signed parent and timestamp.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn depth_excluded_original_wins_reorg_with_one_canonical_effect() -> anyhow::Result<()> {
    use alloy_consensus::Transaction as _;
    use alloy_primitives::{B256, Bytes};
    use eez_testkit::{ICounter, block_number_and_hash_at, setup_reorg_with_target_rpc_faults};
    use serde_json::Value;

    // The inbound advisory quote exposes the Composer's last completed L1 scan.
    let settings = crate::settlement_policy_cost::fee_settings(
        &crate::settlement_policy_cost::shadow_pricing_policy(),
        &[
            ("EEZ_SETTLEMENT_START_AFTER_BLOCK", "2".into()),
            ("EEZ_SUBMISSION_SLACK_MS", "1500".into()),
            ("EEZ_L1_POSTBATCH_MIN_PRIORITY_FEE", "1000000001".into()),
            ("EEZ_FEES_L1_TO_L2_ENABLED", "true".into()),
            (
                "EEZ_FEES_L1_REFUND_RECIPIENT",
                alloy_primitives::Address::repeat_byte(0x97).to_string(),
            ),
            ("EEZ_FEES_L1_REFUND_PERCENT", "90".into()),
        ],
    );
    let mut world = setup_reorg_with_target_rpc_faults(&settings).await?;
    let l1 = ProviderBuilder::new().connect_http(world.l1_rpc().parse()?);
    let l2 = ProviderBuilder::new().connect_http(world.l2_rpc().parse()?);
    let front = ProviderBuilder::new().connect_http(world.l2_xchain().parse()?);
    let nonce = onchain_nonce(&world.l2_rpc(), ANVIL_KEY_4).await?;
    let initial = l2_value(&world.l1_rpc(), world.outbound_value).await?;
    world.drop_bundle_with_unreadable_target()?;
    let source = sign_and_send(
        &world.l2_xchain(),
        ANVIL_KEY_4,
        world.l2_chain_id,
        nonce,
        Some(world.outbound_proxy),
        U256::ZERO,
        ICounter::incrementCall {}.abi_encode(),
        600_000,
    )
    .await?;
    let status = || {
        front
            .client()
            .request::<_, Value>("eez_getCrossChainTransaction", (source,))
    };
    let dropped = wait_for(TIMEOUT, || async { world.dropped_bundle() }).await?;
    let bundle = &dropped["params"][0];
    let post: Bytes = serde_json::from_value(bundle["txs"][0].clone())?;
    let original = eez_blob_codec::pooled_blob_transaction_hash(&post)?;
    let target: alloy_primitives::U64 = serde_json::from_value(bundle["blockNumber"].clone())?;
    let target = target.to::<u64>();
    let timestamp = bundle["minTimestamp"].as_u64().unwrap();
    let parent = l1
        .get_block_by_number((target - 1).into())
        .await?
        .unwrap()
        .header;
    let poster = eez_testkit::signer_address(world.cfg.poster_key)?;
    let poster_nonce = l1.get_transaction_count(poster).await?;
    world
        .l1_reorg_control
        .as_mut()
        .unwrap()
        .delay_slot(timestamp)
        .await?;
    let relay = ProviderBuilder::new().connect_http(world.fault_rpc_url().parse()?);
    let relayed: B256 = relay
        .client()
        .request("eth_sendBundle", dropped["params"].clone())
        .await?;
    assert_eq!(relayed, original);
    world.hold_next_bundle()?;
    world
        .l1_reorg_control
        .as_mut()
        .unwrap()
        .park_delayed_slot()
        .await?;

    // Consume this nonce on the empty sibling so the retry is genuinely a
    // different poster nonce. Either L1 envelope can execute at its own target.
    let competing = sign_and_send(
        &world.l1_rpc(),
        world.cfg.poster_key,
        l1.get_chain_id().await?,
        poster_nonce,
        Some(poster),
        U256::ZERO,
        vec![],
        21_000,
    )
    .await?;
    let held = wait_for(TIMEOUT, || async { world.held_bundle() }).await?;
    let retry_raw: Bytes = serde_json::from_value(held["params"][0]["txs"][0].clone())?;
    world.release_bundle(&held)?;
    let retry: B256 = wait_for(TIMEOUT, || async {
        let owner = status().await?;
        if owner["ownership"]["reason"] != "Committed" {
            return Ok(None);
        }
        let hash: B256 =
            serde_json::from_value(owner["transactions"]["postBatch"]["hash"].clone())?;
        Ok((hash != original).then_some(hash))
    })
    .await
    .unwrap_or_else(|e| {
        panic!(
            "retry did not settle: {e:#}{}",
            world.settlement_diagnostics()
        )
    });
    assert_eq!(
        eez_blob_codec::pooled_blob_transaction_hash(&retry_raw)?,
        retry
    );
    let events = world.node.signals_since(0)?;
    assert!(
        events
            .iter()
            .any(|e| e.name == "eez.composer.settlement.observer_overdue"
                && e.fields["post_batch"] == serde_json::json!(original)
                && e.fields["target_block"] == target
                && e.fields["scanned_through"].as_u64().unwrap() >= target + 2)
    );
    assert!(events.iter().any(|e| {
        e.name == "eez.composer.settlement.reconciled"
            && e.fields["post_batch_hash"] == serde_json::json!(original)
            && e.fields["attempt_charge"] == "None"
            && e.fields["outcomes"]
                .as_str()
                .is_some_and(|s| s.contains("Retryable"))
    }));
    assert!(canonical_receipt(&l1, retry).await?.unwrap().status());
    assert!(canonical_receipt(&l1, competing).await?.unwrap().status());
    assert_eq!(
        l1.get_transaction_by_hash(retry).await?.unwrap().nonce(),
        poster_nonce + 1
    );
    assert!(canonical_receipt(&l1, original).await?.is_none());
    assert_eq!(
        l2_value(&world.l1_rpc(), world.outbound_value).await?,
        initial + U256::ONE
    );

    world.restore_target_reads()?;
    world
        .l1_reorg_control
        .as_mut()
        .unwrap()
        .reorg_to(parent.number, parent.hash)
        .await?;
    let winner = wait_for(TIMEOUT, || async {
        let owner = status().await?;
        let Some(receipt) = canonical_receipt(&l1, original).await? else {
            return Ok(None);
        };
        Ok((receipt.status()
            && owner["ownership"]["reason"] == "Committed"
            && owner["transactions"]["postBatch"]["hash"] == serde_json::json!(original)
            && canonical_receipt(&l2, source)
                .await?
                .is_some_and(|r| r.status()))
        .then_some(receipt))
    })
    .await
    .unwrap_or_else(|e| {
        panic!(
            "original did not regain canonical ownership: {e:#}{}",
            world.settlement_diagnostics()
        )
    });
    assert_eq!(winner.block_number, Some(target));
    assert_eq!(
        l1.get_transaction_by_hash(original).await?.unwrap().nonce(),
        poster_nonce
    );
    // The old retry has the next usable poster nonce on this fork. Include it
    // (Reth may already have reinserted it) and check its actual EVM outcome.
    let resubmission = l1.send_raw_transaction(&retry_raw).await;
    let stale = wait_for(TIMEOUT, || canonical_receipt(&l1, retry))
        .await
        .unwrap_or_else(|e| {
            panic!("retry receipt missing after resubmission {resubmission:?}: {e:#}")
        });
    assert!(
        !stale.status(),
        "the orphaned retry executed on the winning branch"
    );
    let stale_number = stale.block_number.unwrap();
    assert!(stale_number > target);
    let scanned =
        crate::fee_quotes::wait_for_l1_quote_parent(&world, &reqwest::Client::new(), stale_number)
            .await;
    // A height shared with the orphaned branch cannot establish scan coverage.
    for (number, hash) in [
        (stale_number, stale.block_hash.unwrap()),
        (scanned.number, scanned.hash),
    ] {
        assert_eq!(
            block_number_and_hash_at(&world.l1_rpc(), number.into()).await?,
            Some((number, hash))
        );
    }
    let owner = status().await?;
    assert_eq!(owner["ownership"]["reason"], "Committed");
    assert_eq!(
        owner["transactions"]["postBatch"]["hash"],
        serde_json::json!(original)
    );
    assert_eq!(
        onchain_nonce(&world.l2_rpc(), ANVIL_KEY_4).await?,
        nonce + 1
    );
    assert_eq!(
        l2_value(&world.l1_rpc(), world.outbound_value).await?,
        initial + U256::ONE
    );
    Ok(())
}
