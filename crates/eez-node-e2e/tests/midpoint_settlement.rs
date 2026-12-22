//! Private process gate shared by full, partial and missed midpoint settlement.
macro_rules! midpoint_tests {
    ($($name:ident => $scenario:expr,)+) => {
        $(
            #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
            #[ignore = "private midpoint network, requires local role binaries and contracts"]
            async fn $name() -> Result<()> {
                Box::pin($scenario).await
            }
        )+
    };
}

mod miss_reversal;
mod signer_timing;

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use alloy_consensus::{SignableTransaction, TxEip1559, TxEnvelope};
use alloy_eips::Encodable2718;
use alloy_network::TxSignerSync;
use alloy_primitives::{Address, B256, Bytes, U256};
use alloy_provider::{Provider, ProviderBuilder};
use alloy_rpc_types_eth::{Block, BlockNumberOrTag};
use anyhow::{Context, Result, ensure};
use eez_testkit::{
    ANVIL_ADDR_3, ANVIL_KEY, ANVIL_KEY_1, ANVIL_KEY_2, ANVIL_KEY_3, ANVIL_KEY_4, DEV_CHAIN_ID,
    NativeWorld, onchain_nonce, setup_midpoint_e2e, sign_and_send, wait_for,
};
use serde_json::{Value, json};

const FOLLOWER_NAME: &str = "midpoint-l1-only-follower";

async fn send(rpc: &str, key: &str, chain_id: u64, to: Address, data: &[u8]) -> Result<B256> {
    let nonce = onchain_nonce(rpc, key).await?;
    sign_and_send(
        rpc,
        key,
        chain_id,
        nonce,
        Some(to),
        U256::ZERO,
        data.to_vec(),
        500_000,
    )
    .await
}

midpoint_tests! {
    full => run(Some(2)),
    g1_only => run(Some(1)),
    confirmed_miss => run(None),
    registration_only => run(Some(0)),
    ordinary_only_post_admits_on_all_three_ticks => minimal_post(false),
    rejected_only_post_admits_on_all_three_ticks => minimal_post(true),
}

async fn next_window(
    l1: &impl Provider,
    genesis: u64,
    timeout: Duration,
) -> Result<(alloy_rpc_types_eth::Header, u64)> {
    let initial = l1.get_block_number().await?;
    let anchor = wait_for(timeout, || async {
        Ok(l1
            .get_block_by_number(BlockNumberOrTag::Latest)
            .await?
            .filter(|b| b.header.number > initial))
    })
    .await?
    .header;
    let height = (anchor.timestamp + 6 - genesis) / 2;
    ensure!(height > 0 && height.is_multiple_of(6) && genesis + 2 * height == anchor.timestamp + 6);
    Ok((anchor, height))
}

// Keep the two source nonce chains independent and submit G1 first.
async fn send_groups(world: &NativeWorld, proxy: Address) -> Result<[B256; 2]> {
    let rpc = world.l1_xchain();
    let g1 = send(&rpc, ANVIL_KEY_2, DEV_CHAIN_ID, proxy, &[1]).await?;
    let g2 = send(&rpc, ANVIL_KEY_4, DEV_CHAIN_ID, proxy, &[2]).await?;
    Ok([g1, g2])
}

fn signed_body(block: &Block) -> Result<Vec<Bytes>> {
    Ok(block
        .transactions
        .as_transactions()
        .context("expected full signed transactions")?
        .iter()
        .map(|tx| Bytes::from(tx.inner.encoded_2718()))
        .collect())
}

fn bundle_txs<'a>(
    bundle: &'a mut Value,
    target: u64,
    sources: &[B256],
) -> Result<&'a mut Vec<Value>> {
    ensure!(bundle["minTimestamp"].as_u64() == Some(target));
    let txs = bundle["txs"]
        .as_array_mut()
        .context("missing bundle body")?;
    ensure!(txs.len() == 1 + sources.len());
    for (raw, expected) in txs[1..].iter().zip(sources) {
        ensure!(
            alloy_primitives::keccak256(serde_json::from_value::<Bytes>(raw.clone())?) == *expected
        );
    }
    Ok(txs)
}

fn post_hash(txs: &[Value]) -> Result<B256> {
    Ok(eez_blob_codec::pooled_blob_transaction_hash(
        &serde_json::from_value::<Bytes>(txs[0].clone())?,
    )?)
}

async fn block_at(rpc: &impl Provider, height: u64) -> Result<Block> {
    rpc.get_block_by_number(height.into())
        .await?
        .with_context(|| format!("missing block at {height}"))
}

async fn full_block(rpc: &impl Provider, height: u64) -> Result<Block> {
    rpc.get_block_by_number(height.into())
        .full()
        .await?
        .with_context(|| format!("missing full block at {height}"))
}

async fn wait_block(rpc: &impl Provider, height: u64, seconds: u64) -> Result<Block> {
    wait_for(Duration::from_secs(seconds), || async {
        Ok(rpc.get_block_by_number(height.into()).await?)
    })
    .await
    .with_context(|| format!("waiting for block at {height}"))
}

async fn wait_full_block(rpc: &impl Provider, height: u64, seconds: u64) -> Result<Block> {
    wait_for(Duration::from_secs(seconds), || async {
        Ok(rpc.get_block_by_number(height.into()).full().await?)
    })
    .await
    .with_context(|| format!("waiting for full block at {height}"))
}

async fn slot_zero(
    rpc: &impl Provider,
    probe: Address,
    at: impl Into<alloy_eips::BlockId>,
) -> Result<U256> {
    Ok(rpc
        .get_storage_at(probe, U256::ZERO)
        .block_id(at.into())
        .await?)
}

async fn wait_safe_transfer(reader: &impl Provider, tx: B256) -> Result<u64> {
    wait_for(Duration::from_secs(90), || async {
        let Some(r) = reader.get_transaction_receipt(tx).await? else {
            return Ok(None);
        };
        let safe = reader.get_block_by_number(BlockNumberOrTag::Safe).await?;
        Ok(r.block_number
            .filter(|&n| r.status() && n > 0 && safe.is_some_and(|s| n <= s.header.number)))
    })
    .await
}

fn same_block(from: &Block, to: &Block) -> bool {
    from.header.hash == to.header.hash && from.header.state_root == to.header.state_root
}

async fn check_receipt(
    rpc: &impl Provider,
    tx: B256,
    block: &Block,
    index: usize,
    success: bool,
) -> Result<()> {
    let r = rpc
        .get_transaction_receipt(tx)
        .await?
        .with_context(|| format!("missing receipt for {tx}"))?;
    ensure!(
        r.status() == success
            && r.block_hash == Some(block.header.hash)
            && r.transaction_index == Some(index as u64)
            && block.transactions.hashes().nth(index) == Some(tx),
        "wrong receipt for {tx} at index {index} of {}",
        block.header.hash
    );
    if !success {
        // Each reverting probe has its own fresh L2 sender.
        ensure!(r.gas_used > 0 && r.effective_gas_price > 0);
        ensure!(
            rpc.get_transaction_count(r.from)
                .block_id(block.header.parent_hash.into())
                .await?
                == 0
        );
        ensure!(
            rpc.get_transaction_count(r.from)
                .block_id(block.header.hash.into())
                .await?
                == 1
        );
    }
    Ok(())
}

async fn wait_until(timestamp: u64) {
    tokio::time::sleep(
        (UNIX_EPOCH + Duration::from_secs(timestamp))
            .duration_since(SystemTime::now())
            .unwrap_or_default(),
    )
    .await;
}

// A reorg can remove the original body from RPC before the observer runs.
// Validate the first commit at this height, even if a later record looks valid.
fn first_commit(log: &str, height: u64, timestamp: u64) -> Result<Value> {
    const EVENT: &str = "eez.sequencer.block.produced";
    for line in log.split_inclusive('\n') {
        if !line.ends_with('\n') || !line.contains(EVENT) {
            continue;
        }
        let mut record: Value = serde_json::from_str(line).context("invalid sequencer record")?;
        let fields = record["fields"].take();
        if fields["event_name"] != EVENT || fields["block.number"] != height {
            continue;
        }
        let ms = fields["block.committed_ms"]
            .as_u64()
            .context("missing commit time")?;
        ensure!(
            fields["slot.kind"] == "live" && fields["block.timestamp"] == timestamp,
            "wrong first block at {height}: {fields}"
        );
        ensure!(
            (timestamp * 1000..(timestamp + 2) * 1000).contains(&ms),
            "first commit outside its tick at {height}: {ms} ms for {timestamp}"
        );
        return Ok(fields);
    }
    anyhow::bail!("missing first commit at {height}")
}

#[test]
fn first_commit_rejects_late_or_invalid_original_even_after_replay() {
    let line = |kind: &str, ms: u64| {
        format!(
            "{}\n",
            json!({"fields":{
                "event_name":"eez.sequencer.block.produced", "block.number":15, "block.timestamp":12,
                "slot.kind":kind, "block.committed_ms":ms
            }})
        )
    };
    let good = line("live", 12000);
    let late = line("live", 14000);
    assert_eq!(
        first_commit(&(good.clone() + &late), 15, 12).unwrap()["block.committed_ms"],
        12000
    );
    for ms in [11999, 14000, 14001] {
        assert!(
            first_commit(&(line("live", ms) + &good), 15, 12)
                .unwrap_err()
                .to_string()
                .contains("outside its tick")
        );
    }
    assert!(first_commit(&(line("sync", 12000) + &good), 15, 12).is_err());
    assert!(first_commit(good.trim_end(), 15, 12).is_err());
    assert!(first_commit(&format!("eez.sequencer.block.produced\n{good}"), 15, 12).is_err());
}

async fn minimal_post(reject_source: bool) -> Result<()> {
    let mut world = setup_midpoint_e2e().await?;
    let (proxy, follower) = if reject_source {
        let (_, proxy, follower) = world.start_midpoint_observers(FOLLOWER_NAME).await?;
        (Some(proxy), follower)
    } else {
        (None, world.start_midpoint_follower(FOLLOWER_NAME).await?)
    };
    let l1 = ProviderBuilder::new().connect_http(world.l1_rpc().parse()?);
    let producer = ProviderBuilder::new().connect_http(world.l2_rpc().parse()?);
    let reader = ProviderBuilder::new().connect_http(follower.l2_rpc_url().parse()?);
    let genesis = block_at(&producer, 0).await?;
    let (anchor, n) = next_window(&l1, genesis.header.timestamp, Duration::from_secs(36)).await?;
    let h = anchor.timestamp;
    world.hold_next_bundle()?;
    // Make ordinary data due for posting at this boundary, as in the loaded network.
    let front = world.l2_xchain();
    let chain = world.l2_chain_id;
    let seed = send(&front, ANVIL_KEY_1, chain, ANVIL_ADDR_3, &[]).await?;
    // Empty calldata requires G2. The front accepts the source, then composition rejects it.
    let rejected = if let Some(proxy) = proxy {
        Some(send(&world.l1_xchain(), ANVIL_KEY_2, DEV_CHAIN_ID, proxy, &[]).await?)
    } else {
        None
    };
    let mut request = wait_for(Duration::from_secs(7), || async { world.held_bundle() }).await?;
    if let Some(hash) = rejected {
        let status: Value = ProviderBuilder::new()
            .connect_http(world.l1_xchain().parse()?)
            .client()
            .request("eez_getCrossChainTransaction", (hash,))
            .await?;
        ensure!(
            status["lifecycle"] == "terminal"
                && status["ownership"]["reason"] == "SimulationFailed",
            "{status}"
        );
    }
    let post = post_hash(bundle_txs(&mut request["params"][0], h + 12, &[])?)?;
    let seed_receipt = producer
        .get_transaction_receipt(seed)
        .await?
        .context("missing ordinary prefix")?;
    ensure!(seed_receipt.status() && seed_receipt.block_number.is_some_and(|height| height < n));
    wait_until(h + 7).await;
    let marker = send(&front, ANVIL_KEY_3, chain, ANVIL_ADDR_3, &[]).await?;
    ensure!(
        SystemTime::now() < UNIX_EPOCH + Duration::from_secs(h + 8),
        "late marker"
    );
    let child = wait_block(&producer, n + 1, 3).await?;
    ensure!(child.header.timestamp == h + 8 && l1.get_block_number().await? == anchor.number);
    ensure!(
        child.transactions.hashes().eq([marker]),
        "acknowledged +7 transfer missing from +8 during minimal posting"
    );
    let receipt = producer
        .get_transaction_receipt(marker)
        .await?
        .context("missing provisional receipt")?;
    ensure!(receipt.status() && receipt.block_hash == Some(child.header.hash));
    world.release_bundle(&request)?;
    let mut later = Vec::new();
    for (offset, tick) in [(2, 10), (3, 12)] {
        wait_until(h + tick - 1).await;
        let tx = send(&front, ANVIL_KEY_3, chain, ANVIL_ADDR_3, &[]).await?;
        ensure!(SystemTime::now() < UNIX_EPOCH + Duration::from_secs(h + tick));
        later.push((offset, tick, tx));
    }
    let settled = wait_for(Duration::from_secs(24), || async {
        Ok(l1.get_transaction_receipt(post).await?)
    })
    .await?;
    ensure!(settled.status() && settled.block_number == Some(anchor.number + 1));
    let replayed = wait_block(&reader, n + 1, 48).await?;
    ensure!(same_block(&child, &replayed));
    ensure!(reader.get_transaction_receipt(marker).await? == Some(receipt));
    let log = tokio::fs::read_to_string(&world.node.log_path).await?;
    ensure!(first_commit(&log, n + 1, h + 8)?["block.hash"] == json!(child.header.hash));
    for (offset, tick, tx) in later {
        let first = first_commit(&log, n + offset, h + tick)?;
        let built = wait_block(&producer, n + offset, 24).await?;
        let block = wait_block(&reader, n + offset, 48).await?;
        ensure!(
            first["block.hash"] == json!(built.header.hash)
                && built.header.timestamp == h + tick
                && built.transactions.hashes().eq([tx])
                && same_block(&built, &block)
                && block.transactions.hashes().eq([tx]),
            "minimal post held or replaced +{tick}"
        );
    }
    world.midpoint_succeeded();
    Ok(())
}

async fn run(settled: Option<usize>) -> Result<()> {
    let groups = settled.unwrap_or(0);
    let mut world = setup_midpoint_e2e().await?;
    let (probe, proxy, follower) = world.start_midpoint_observers(FOLLOWER_NAME).await?;
    let l1 = ProviderBuilder::new().connect_http(world.l1_rpc().parse()?);
    let producer = ProviderBuilder::new().connect_http(world.l2_rpc().parse()?);
    let reader = ProviderBuilder::new().connect_http(follower.l2_rpc_url().parse()?);
    let genesis = block_at(&producer, 0).await?;
    let reference = world.cfg.genesis_time;
    ensure!(
        genesis.header.timestamp == reference + 18,
        "expected fresh midpoint genesis"
    );
    let (anchor, sync_height) =
        next_window(&l1, genesis.header.timestamp, Duration::from_secs(36)).await?;
    let h = anchor.timestamp;
    if settled.is_none() {
        world.drop_next_bundle()?;
    } else {
        world.hold_next_bundle()?;
    }
    let [g1, g2] = send_groups(&world, proxy).await?;
    println!(
        "MIDPOINT_GROUPS {}",
        json!({"parent":anchor.hash,"l1_parent_timestamp":h,
        "expected_sync_height":sync_height,"expected_sync_timestamp":h+6,"target_timestamp":h+12,
        "G1":g1,"G2":g2})
    );
    let mut request = wait_for(Duration::from_secs(8), || async {
        if settled.is_none() {
            world.dropped_bundle()
        } else {
            world.held_bundle()
        }
    })
    .await
    .context("expected a signed live submission before +8")?;
    let bundle = &mut request["params"][0];
    let target: alloy_primitives::U64 = serde_json::from_value(bundle["blockNumber"].clone())?;
    ensure!(target.to::<u64>() == anchor.number + 1);
    let txs = bundle_txs(bundle, h + 12, &[g1, g2])?;
    let post = post_hash(txs)?;
    if settled.is_some() {
        txs.truncate(1 + groups);
        world.release_bundle(&request)?;
    }
    wait_until(h + 7).await;
    let hash_probe = Address::with_last_byte(0x91);
    let [a, d, b, b2] = send_wave_to(&world, probe, hash_probe).await?;
    let child = wait_full_block(&producer, sync_height + 1, 24).await?;
    let sync = block_at(&producer, sync_height).await?;
    let delivered = slot_zero(&producer, probe, BlockNumberOrTag::Number(sync_height)).await?;
    let provisional_bytes = signed_body(&child)?;
    ensure!(
        child.transactions.hashes().eq([b, b2]),
        "unexpected provisional +8 body"
    );
    wait_until(h + 9).await;
    let c = send_competitor(&world).await?;
    let c_arrival_ms =
        SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis() - u128::from(h) * 1000;
    ensure!(
        (9000..10000).contains(&c_arrival_ms),
        "C missed the +9 wave: {c_arrival_ms} ms"
    );
    let rpc = world.l2_rpc();
    let chain = world.l2_chain_id;
    let third = send(&rpc, ANVIL_KEY, chain, hash_probe, &[]).await?;
    ensure!(
        SystemTime::now() < UNIX_EPOCH + Duration::from_secs(h + 10),
        "late third nonce"
    );
    let ten = wait_block(&producer, sync_height + 2, 3).await?;
    ensure!(
        ten.transactions.hashes().eq([c, third]),
        "wrong first +10 body"
    );
    wait_until(h + 11).await;
    let branch_only = send(
        &rpc,
        ANVIL_KEY_1,
        chain,
        hash_probe,
        ten.header.hash.as_slice(),
    )
    .await?;
    let fourth = send(&rpc, ANVIL_KEY, chain, hash_probe, &[]).await?;
    ensure!(
        SystemTime::now() < UNIX_EPOCH + Duration::from_secs(h + 12),
        "late fourth nonce"
    );
    let landed = wait_block(&l1, anchor.number + 1, 30).await?;
    let observed: Vec<_> = landed.transactions.hashes().collect();
    ensure!(landed.header.parent_hash == anchor.hash && landed.header.timestamp == h + 12);
    ensure!(
        observed.contains(&post) == settled.is_some()
            && observed.contains(&g1) == (groups > 0)
            && observed.contains(&g2) == (groups == 2),
        "unexpected canonical L1 inclusion"
    );
    for hash in [post, g1, g2].into_iter().filter(|h| observed.contains(h)) {
        let receipt = l1
            .get_transaction_receipt(hash)
            .await?
            .context("missing target receipt")?;
        ensure!(
            receipt.status() && receipt.block_hash == Some(landed.header.hash),
            "failed L1 execution"
        );
    }
    let provisional_b = child.transactions.hashes().any(|t| t == b);
    println!(
        "MIDPOINT_PROVISIONAL {}",
        json!({"groups":groups,"post":post,"height":sync_height,
        "l1_target":landed.header.hash,"l1_parent":landed.header.parent_hash,"l1_time":landed.header.timestamp,
        "tx_a":a,"tx_b":b,"B2":b2,"D":d,"C":c,"c_arrival_ms":c_arrival_ms,"original_bytes":provisional_bytes,"groups_in_slot":[observed.contains(&g1),observed.contains(&g2)],
        "post_in_slot":observed.contains(&post),"sync":sync.header.hash,"probe":delivered,"child":child.header.hash,
        "child_root":child.header.state_root,"A":child.transactions.hashes().any(|t| t==a),"B":provisional_b})
    );
    let next = wait_block(&producer, sync_height + 4, 30).await?;
    let a_first = producer.get_transaction_receipt(a).await?;
    println!(
        "MIDPOINT_FIRST {}",
        json!({"groups":groups,"tick":next.header.timestamp-h,
        "A":a_first.as_ref().map(|r| (r.block_number,r.status())),
        "B":producer.get_transaction_receipt(b).await?.map(|r| (r.block_number,r.status())),
        "follower_tip":reader.get_block_number().await?})
    );
    let end = wait_for(Duration::from_secs(90), || async {
        let mut end = sync_height + 4;
        for id in [a, d, branch_only] {
            let Some(r) = producer.get_transaction_receipt(id).await? else {
                return Ok(None);
            };
            let n = r.block_number.context("unmined probe")?;
            ensure!(n >= sync_height + 4, "probe entered a covered child");
            end = end.max(n);
        }
        Ok(Some(end))
    })
    .await
    .context("a held probe never reached a new ordinary block")?;
    let c_receipt = wait_for(Duration::from_secs(36), || async {
        Ok(producer.get_transaction_receipt(c).await?)
    })
    .await
    .context("late C remained pending")?;
    let c_height = c_receipt.block_number.context("unmined C")?;
    ensure!(
        c_receipt.status() && c_height == sync_height + 2,
        "late C missed its first eligible height: {c_height}"
    );
    let (blocks, agree) = wait_for(Duration::from_secs(130), || async {
        if reader.get_block_by_number(BlockNumberOrTag::Safe).await?.is_none_or(|b| b.header.number < end) {
            return Ok(None);
        }
        let mut rows = Vec::new();
        let mut agree = true;
        for n in sync_height..=end {
            let from = block_at(&producer, n).await?;
            let to = block_at(&reader, n).await?;
            agree &= same_block(&from, &to);
            rows.push(json!({
                "height":n, "tick":to.header.timestamp-h, "producer_hash":from.header.hash,
                "producer_root":from.header.state_root, "follower_hash":to.header.hash, "follower_root":to.header.state_root,
                "A":to.transactions.hashes().any(|t|t==a), "B":to.transactions.hashes().any(|t|t==b),"D":to.transactions.hashes().any(|t|t==d),"C":to.transactions.hashes().any(|t|t==c)
            }));
        }
        Ok(Some((rows, agree)))
    }).await.context("L1-only follower did not derive the published descendants")?;
    println!(
        "MIDPOINT_CANONICAL {}",
        json!({"groups":groups,"rows":blocks})
    );
    let b_rx = producer
        .get_transaction_receipt(b)
        .await?
        .context("missing replay of B")?;
    ensure!(
        delivered == U256::from(2)
            && sync.header.timestamp == h + 6
            && child.header.timestamp == h + 8
            && child.header.parent_hash == sync.header.hash
    );
    ensure!(
        provisional_b && !child.transactions.hashes().any(|t| t == a),
        "provisional all-branch admission"
    );
    ensure!(agree, "follower disagreement");
    ensure!(blocks[1]["B"] == true && b_rx.status() && b_rx.block_number == Some(sync_height + 1));
    ensure!((b_rx.block_hash == Some(child.header.hash)) == (groups == 2));
    let log = tokio::fs::read_to_string(&world.node.log_path).await?;
    for (offset, original) in [(1, &child), (2, &ten)] {
        let first = first_commit(&log, sync_height + offset, h + 6 + offset * 2)?;
        ensure!(
            first["block.hash"] == json!(original.header.hash),
            "observer saw a replacement at {}",
            sync_height + offset
        );
    }
    let twelve = first_commit(&log, sync_height + 3, h + 12)?;
    ensure!(
        twelve["block.parent_hash"] == json!(ten.header.hash),
        "first +12 did not extend the observed +10"
    );
    for (offset, expected) in [(1, vec![b, b2]), (2, vec![c, third]), (3, vec![fourth])] {
        let n = sync_height + offset;
        let block = full_block(&reader, n).await?;
        ensure!(block.transactions.hashes().eq(expected.iter().copied()));
        if offset == 3 {
            let txs = block
                .transactions
                .as_transactions()
                .context("missing +12 body")?;
            let [tx] = txs else {
                anyhow::bail!("expected exactly one +12 transfer")
            };
            let root = alloy_consensus::proofs::calculate_transaction_root(std::slice::from_ref(
                &tx.inner,
            ));
            ensure!(
                root == block.header.transactions_root
                    && twelve["block.transactions_root"] == json!(root),
                "first +12 body differed from replay or admitted selected-only BLOCKHASH"
            );
        }
        let stored = slot_zero(&reader, hash_probe, block.header.hash).await?;
        ensure!(
            stored == U256::from_be_bytes(block.header.parent_hash.0),
            "wrong branch-local BLOCKHASH"
        );
        for (index, tx) in expected.iter().enumerate() {
            check_receipt(&reader, *tx, &block, index, true).await?;
        }
    }
    for id in [a, d, branch_only] {
        let r = reader
            .get_transaction_receipt(id)
            .await?
            .context("missing canonical probe")?;
        let n = r.block_number.context("missing probe height")?;
        ensure!((sync_height + 4..=end).contains(&n));
        let block = block_at(&reader, n).await?;
        let state = slot_zero(&reader, probe, block.header.hash).await?;
        let success = if id == a {
            state == U256::from(2)
        } else if id == d {
            state != U256::from(1)
        } else {
            // The input names the original +10, which cannot parent a later block.
            block.header.parent_hash == ten.header.hash
        };
        let index = r.transaction_index.context("unindexed probe")? as usize;
        for rpc in [&producer, &reader] {
            check_receipt(rpc, id, &block, index, success).await?;
        }
    }
    let marker = slot_zero(&reader, probe, BlockNumberOrTag::Number(sync_height)).await?;
    ensure!(
        marker == U256::from(groups),
        "wrong canonical effect prefix"
    );
    let canonical_child = full_block(&reader, sync_height + 1).await?;
    let canonical_bytes = signed_body(&canonical_child)?;
    ensure!(
        canonical_bytes == provisional_bytes,
        "covered +8 changed signed bytes or order"
    );
    for (i, hash) in [b, b2].into_iter().enumerate() {
        check_receipt(&producer, hash, &canonical_child, i, true).await?;
    }
    let call = alloy_rpc_types_eth::TransactionRequest::default()
        .to(probe)
        .input(Bytes::from_static(&[0xff]).into());
    let result = reader.call(call).block(sync_height.into()).await;
    if groups == 1 {
        ensure!(
            result
                .unwrap_err()
                .as_error_resp()
                .is_some_and(|e| e.message.contains("revert")),
            "expected G1 revert"
        );
    } else {
        result.context("D must succeed on this canonical +6")?;
    }
    for name in ["A", "D"] {
        ensure!(blocks.iter().filter(|row| row[name] == true).count() == 1);
    }
    println!(
        "MIDPOINT_ORDER {}",
        json!({"settled_groups":settled,"original_bytes":provisional_bytes,
        "canonical_bytes":canonical_bytes,"original_hash":child.header.hash,"canonical_hash":canonical_child.header.hash,
        "d_succeeds_at_sync":groups!=1,"c_tick":(c_height-sync_height)*2+6,"c_arrival_ms":c_arrival_ms})
    );
    world.midpoint_succeeded();
    Ok(())
}

async fn send_wave_to(
    world: &NativeWorld,
    probe: Address,
    second_destination: Address,
) -> Result<[B256; 4]> {
    let rpc = world.l2_rpc();
    let chain = world.l2_chain_id;
    let a = send(&rpc, ANVIL_KEY_3, chain, probe, &[]).await?;
    let d = send(&rpc, ANVIL_KEY_2, chain, probe, &[0xff]).await?;
    let nonce = onchain_nonce(&rpc, ANVIL_KEY).await?;
    // B2 spends the next nonce after B1, so their order matters on every parent.
    let transfer = |nonce, to| {
        sign_and_send(
            &rpc,
            ANVIL_KEY,
            chain,
            nonce,
            Some(to),
            U256::ZERO,
            vec![],
            500_000,
        )
    };
    let b = transfer(nonce, ANVIL_ADDR_3).await?;
    let b2 = transfer(nonce + 1, second_destination).await?;
    Ok([a, d, b, b2])
}

async fn send_competitor(world: &NativeWorld) -> Result<B256> {
    let producer = ProviderBuilder::new().connect_http(world.l2_rpc().parse()?);
    let signer: alloy_signer_local::PrivateKeySigner = ANVIL_KEY_4.parse()?;
    let mut competitor = TxEip1559 {
        chain_id: world.l2_chain_id,
        nonce: onchain_nonce(&world.l2_rpc(), ANVIL_KEY_4).await?,
        to: ANVIL_ADDR_3.into(),
        gas_limit: 500_000,
        max_fee_per_gas: 100_000_000_000,
        max_priority_fee_per_gas: 9_000_000_000,
        ..Default::default()
    };
    let signature = signer.sign_transaction_sync(&mut competitor)?;
    let c = *producer
        .send_raw_transaction(&TxEnvelope::from(competitor.into_signed(signature)).encoded_2718())
        .await?
        .tx_hash();
    Ok(c)
}
