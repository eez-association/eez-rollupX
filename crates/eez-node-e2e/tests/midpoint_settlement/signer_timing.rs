//! Private wall-clock experiment. Every arm uses the same real signer through
//! the same loopback proxy. Boundary arms also control adoption of the signed L1 target.
use super::*;
use eez_testkit::{ProverMutation, setup_midpoint_e2e_with_proxy};

midpoint_tests! {
    normal => measure(0, false, None),
    after_eight => measure(8500, false, None),
    after_cutoff => measure(12250, false, None),
    after_eight_g1_only => measure(8500, true, None),
    evidence_before_fourteen => measure(8500, false, Some(EvidenceBoundary::Before)),
    evidence_after_fourteen => measure(8500, false, Some(EvidenceBoundary::After)),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EvidenceBoundary {
    Before,
    After,
}

fn elapsed_ms(parent_time: u64) -> u64 {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH + Duration::from_secs(parent_time))
        .unwrap();
    elapsed.as_millis().try_into().unwrap()
}

/// Record both ends of the RPC visibility interval, independently per object.
async fn first_seen<T, F: Future<Output = Result<Option<T>>>>(
    parent_time: u64,
    mut read: impl FnMut() -> F,
) -> Result<(T, [u64; 2])> {
    let mut last_negative = elapsed_ms(parent_time);
    tokio::time::timeout(Duration::from_secs(40), async {
        loop {
            let start = elapsed_ms(parent_time);
            if let Some(value) = read().await? {
                return Ok((value, [last_negative, elapsed_ms(parent_time)]));
            }
            last_negative = start;
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .context("RPC visibility timeout")?
}

/// Reproduce the 24 TPS timing workload using public Anvil accounts 5–8.
/// No sender shares a nonce chain with the named probes.
async fn boundary_traffic(
    world: &NativeWorld,
    h: u64,
    enabled: bool,
) -> Result<Vec<(u64, u64, B256)>> {
    let mut traffic = Vec::new();
    if !enabled {
        return Ok(traffic);
    }
    let keys = [
        "0x8b3a350cf5c34c9194ca85829a2df0ec3153be0318b5e2d3348e872092edffba",
        eez_testkit::ANVIL_KEY_6,
        "0x4bbbf85ce3377467afe5d46f804f221813b2bb87f24d81f60f1fcdbf7cbf4356",
        "0xdbda1821b80551c9d65939329250298aa3472ba22feea921c0cf5d620ea67b97",
    ];
    let rpc = world.l2_xchain();
    let mut nonces = [0; 4];
    for (nonce, key) in nonces.iter_mut().zip(keys) {
        *nonce = onchain_nonce(&rpc, key).await?;
    }
    for i in 0..312 {
        let at = UNIX_EPOCH
            + Duration::from_secs(h + 1)
            + Duration::from_micros((i * 1_000_000 + 250_000) / 24);
        tokio::time::sleep(at.duration_since(SystemTime::now()).unwrap_or_default()).await;
        let wallet = (i % 4) as usize;
        let sent = elapsed_ms(h);
        let hash = sign_and_send(
            &rpc,
            keys[wallet],
            world.l2_chain_id,
            nonces[wallet],
            Some(ANVIL_ADDR_3),
            U256::from(1),
            vec![],
            21_000,
        )
        .await?;
        traffic.push((sent, elapsed_ms(h), hash));
        nonces[wallet] += 1;
    }
    Ok(traffic)
}

// The sender starts at +1 at 24 TPS. Select the scheduled wave so a
// delayed send cannot silently replace a missing probe with its neighbour.
const SEVEN: std::ops::Range<usize> = 6 * 24..7 * 24;

fn check_wave(traffic: &[(u64, u64, B256)], first_body: &[B256]) -> Result<()> {
    for (i, &(sent, ack, hash)) in traffic.iter().enumerate() {
        ensure!(
            SEVEN.contains(&i) == (7000..8000).contains(&sent),
            "send {i} outside its wave: {sent} ms"
        );
        if SEVEN.contains(&i) {
            ensure!(
                first_body.contains(&hash),
                "send {i} missed +8: {hash}, sent {sent}, ack {ack}"
            );
        }
    }
    ensure!(traffic.len() == 312, "incomplete traffic run");
    Ok(())
}

#[test]
fn late_ack_does_not_mask_a_late_send_or_missing_transaction() {
    let mut traffic: Vec<_> = (0..312)
        .map(|i| (1000 + i * 1000 / 24, 8001, B256::with_last_byte(i as u8)))
        .collect();
    let body: Vec<_> = traffic[SEVEN].iter().map(|t| t.2).collect();
    check_wave(&traffic, &body).unwrap();
    assert!(
        check_wave(&traffic, &body[1..])
            .unwrap_err()
            .to_string()
            .contains("missed +8")
    );
    traffic[SEVEN.end - 1].0 = 8000;
    assert!(
        check_wave(&traffic, &body)
            .unwrap_err()
            .to_string()
            .contains("outside its wave")
    );
}

/// Order the selected safe advance against first successful publications in
/// the same Composer process. A replacement at a previously published tick
/// replays its saved body, even when it follows the safe advance.
fn first_new_after_post(world: &NativeWorld, cursor: usize, h: u64, post: B256) -> Result<u64> {
    let log = std::fs::read_to_string(&world.node.log_path)?;
    let mut published = std::collections::BTreeSet::new();
    let mut applied = false;
    for line in log.lines().skip(cursor) {
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let fields = &record["fields"];
        if fields["event_name"] == "eez.deriver.safe.advanced" && fields["tx_hash"] == json!(post) {
            applied = true;
        }
        if fields["message"] == "produced ordinary block" {
            let timestamp = fields["block.timestamp"]
                .as_u64()
                .context("missing produced timestamp")?;
            if (h + 14..=h + 16).contains(&timestamp) && published.insert(timestamp) && applied {
                return Ok(timestamp - h);
            }
        }
    }
    anyhow::bail!("no new ordinary publication after settlement of {post} through +16")
}

async fn measure(release_ms: u64, g1_only: bool, boundary: Option<EvidenceBoundary>) -> Result<()> {
    let mut world = setup_midpoint_e2e_with_proxy(Some(ProverMutation::None)).await?;
    let (probe, proxy, follower) = world.start_midpoint_observers(FOLLOWER_NAME).await?;
    let l1 = ProviderBuilder::new().connect_http(world.l1_rpc().parse()?);
    let producer = ProviderBuilder::new().connect_http(world.l2_rpc().parse()?);
    let reader = ProviderBuilder::new().connect_http(follower.l2_rpc_url().parse()?);
    let genesis = block_at(&producer, 0).await?;
    {
        // A cold first blob can delay even an uncontrolled observation beyond
        // +16. All timing arms measure the same warmed settlement path.
        let warmup = send(
            &world.l2_xchain(),
            ANVIL_KEY,
            world.l2_chain_id,
            ANVIL_ADDR_3,
            &[],
        )
        .await?;
        wait_safe_transfer(&reader, warmup)
            .await
            .context("warmup did not reach the safe follower")?;
    }
    let (anchor, n) = next_window(&l1, genesis.header.timestamp, Duration::from_secs(36)).await?;
    let h = anchor.timestamp;
    let mut consensus = world
        .l1_reorg_control
        .take()
        .context("missing controlled consensus")?;
    if boundary.is_some() {
        consensus.delay_slot(h + 12).await?;
    }
    let cursor = world.node.signal_cursor()?;
    let gate = world
        .prover_proxy
        .as_ref()
        .context("missing signer proxy")?;
    gate.set_mutation(ProverMutation::WithholdProofUntil(
        UNIX_EPOCH + Duration::from_millis(h * 1000 + release_ms),
    ));
    if g1_only {
        world.hold_next_bundle()?;
    }
    let [g1, g2] = send_groups(&world, proxy).await?;
    println!(
        "MIDPOINT_ARM {}",
        json!({"release_ms":release_ms,"h":h,"sync_height":n,"g1_only":g1_only,"G1":g1,"G2":g2})
    );
    let wave = async {
        wait_until(h + 7).await;
        let start = elapsed_ms(h);
        let [a, d, b, b2] = send_wave_to(&world, probe, ANVIL_ADDR_3).await?;
        let ingress = [start, elapsed_ms(h)];
        let (receipt, seen) = first_seen(h, || async {
            Ok(producer.get_transaction_receipt(b).await?)
        })
        .await?;
        anyhow::Ok((a, d, b, b2, ingress, receipt, seen))
    };
    let late = async {
        wait_until(h + 9).await;
        let hash = send_competitor(&world).await?;
        anyhow::Ok((hash, elapsed_ms(h)))
    };
    let child = async {
        wait_until(h + 7).await;
        let (child, seen) = first_seen(h, || async {
            Ok(producer.get_block_by_number((n + 1).into()).full().await?)
        })
        .await?;
        let parent = producer
            .get_block_by_hash(child.header.parent_hash)
            .await?
            .context("missing +8 parent")?;
        let marker = slot_zero(&producer, probe, parent.header.hash).await?;
        anyhow::Ok((child, seen, parent, marker))
    };
    let deliver = async {
        if g1_only {
            let mut request =
                wait_for(Duration::from_secs(11), || async { world.held_bundle() }).await?;
            bundle_txs(&mut request["params"][0], h + 12, &[g1, g2])?.pop();
            world.release_bundle(&request)?;
        }
        anyhow::Ok(())
    };
    // Start every observer before the L1 target exists. A replay can change the
    // hash at a published height, but cannot make that height a new build.
    let release = async {
        if let Some(side) = boundary {
            let ms = match side {
                EvidenceBoundary::Before => 13_600,
                EvidenceBoundary::After => 14_150,
            };
            let until = UNIX_EPOCH + Duration::from_millis(h * 1000 + ms);
            tokio::time::sleep(until.duration_since(SystemTime::now()).unwrap_or_default()).await;
            consensus.release_delayed_slot().await?;
        }
        anyhow::Ok(())
    };
    let evidence = first_seen(h, || async {
        if release_ms > 11900 {
            // The late proof was never admitted. The actual empty target is
            // checked below; there is no posted batch to advance the safe head.
            return Ok(l1
                .get_block_by_number((anchor.number + 1).into())
                .await?
                .map(|b| b.header.hash));
        }
        world
            .node
            .signals_since(cursor)?
            .into_iter()
            .find(|signal| {
                signal.name == "eez.deriver.safe.advanced"
                    && signal.fields["to_block"] == n
                    && signal.fields["l1_block_number"] == anchor.number + 1
            })
            .map(|signal| signal.b256("tx_hash"))
            .transpose()
    });
    let observe_build = |height: u64| {
        let rpc = &producer;
        first_seen(h, move || async move {
            Ok(rpc.get_block_by_number(height.into()).await?)
        })
    };
    let observe = async {
        tokio::try_join!(
            release,
            evidence,
            observe_build(n + 4),
            observe_build(n + 5)
        )
    };
    let (
        (a, d, b, b2, ingress, receipt, b_seen),
        (c, c_ms),
        (child, child_seen, parent, marker),
        (),
        ((), (evidence_hash, evidence_seen), (fourteen, first14), (sixteen, first16)),
        traffic,
    ) = tokio::try_join!(
        wave,
        late,
        child,
        deliver,
        observe,
        boundary_traffic(&world, h, boundary.is_some())
    )?;
    let first_body: Vec<_> = child.transactions.hashes().collect();
    println!(
        "MIDPOINT_VISIBLE {}",
        json!({"release_ms":release_ms,"ingress":ingress,"c_ms":c_ms,
        "b_seen":b_seen,"child_seen":child_seen,"parent":parent.header.hash,"parent_marker":marker,
        "parent_count":parent.transactions.len(),"child_hash":child.header.hash,"child_timestamp":child.header.timestamp,
        "A":a,"D":d,"B1":b,"B2":b2,"C":c,"first_body":first_body,
        "receipt_block":receipt.block_hash,"receipt_height":receipt.block_number,"receipt_status":receipt.status()})
    );
    let landed = wait_full_block(&l1, anchor.number + 1, 36).await?;
    ensure!(landed.header.parent_hash == anchor.hash && landed.header.timestamp == h + 12);
    let mut l1_receipts = Vec::new();
    for tx in landed.transactions.txns() {
        let hash = *tx.inner.tx_hash();
        let r = l1
            .get_transaction_receipt(hash)
            .await?
            .context("missing L1 receipt")?;
        ensure!(r.block_hash == Some(landed.header.hash));
        l1_receipts.push(json!({"hash":hash,"to":r.to,"ok":r.status()}));
    }
    // Leave the selected attempt's gate armed through the late release; subsequent
    // attempts have a past release time and are forwarded immediately.
    gate.set_mutation(ProverMutation::None);
    let mut events = Vec::new();
    for signal in world.node.signals_since(cursor)? {
        for field in ["admission_event", "posting_event"] {
            if let Some(encoded) = signal.fields.get(field).and_then(Value::as_str) {
                let v: Value = serde_json::from_str(encoded)?;
                if v["target_timestamp"] == h + 12 {
                    events.push(v);
                }
            }
        }
    }
    println!(
        "MIDPOINT_TARGET {}",
        json!({"release_ms":release_ms,"groups":[landed.transactions.hashes().any(|t|t==g1),landed.transactions.hashes().any(|t|t==g2)],
        "post_target":world.post_batch_target,"l1_receipts":l1_receipts,"events":events,"l1_target":landed.header.hash})
    );
    wait_for(Duration::from_secs(140), || async {
        Ok(reader
            .get_block_by_number(BlockNumberOrTag::Safe)
            .await?
            .filter(|s| s.header.number >= n + 5))
    })
    .await
    .context("follower did not reach published +16")?;
    ensure!(fourteen.header.timestamp == h + 14 && sixteen.header.timestamp == h + 16);
    let first_new = if release_ms > 11900 {
        // With no admitted proof, the settled-post observation does not exist.
        ensure!(
            evidence_seen[1] < 14_000 && evidence_seen[1] < first14[0],
            "empty target observation overlaps +14"
        );
        14
    } else {
        first_new_after_post(&world, cursor, h, evidence_hash)?
    };
    println!(
        "MIDPOINT_EVIDENCE {}",
        json!({"evidence":evidence_hash,"seen_ms":evidence_seen,"first14_ms":first14,"first16_ms":first16,"first_new_tick":first_new})
    );
    if let Some(side) = boundary {
        let separated = match side {
            EvidenceBoundary::Before => {
                first_new == 14 && evidence_seen[1] < 14_000 && evidence_seen[1] < first14[0]
            }
            EvidenceBoundary::After => {
                first_new == 16 && first14[1] < evidence_seen[0] && evidence_seen[1] < first16[0]
            }
        };
        ensure!(
            separated && evidence_seen[0] > 13_000 && evidence_seen[1] < 15_000,
            "missed requested evidence boundary"
        );
    }
    // Load starts at +1. Include the slot boundary and both ordinary predecessors
    // of Sync, then verify every receipt against this one contiguous safe chain.
    let start = if boundary.is_some() { n - 3 } else { n };
    let mut chain = Vec::new();
    for height in start..=n + 5 {
        let block = block_at(&reader, height).await?;
        ensure!(block.header.number == height);
        chain.push(block);
    }
    ensure!(
        chain
            .windows(2)
            .all(|p| p[0].header.hash == p[1].header.parent_hash),
        "follower changed branches during the safe block scan"
    );
    let window = &chain[(n - start) as usize..];
    let mut rows = Vec::new();
    let mut agree = true;
    for to in window {
        let from = block_at(&producer, to.header.number).await?;
        agree &= same_block(&from, to);
        rows.push(json!({"tick":to.header.timestamp-h,"producer_hash":from.header.hash,"follower_hash":to.header.hash,
            "producer_root":from.header.state_root,"follower_root":to.header.state_root,"body":to.transactions.hashes().collect::<Vec<_>>()}));
    }
    println!(
        "MIDPOINT_FOLLOWER {}",
        json!({"release_ms":release_ms,"rows":rows})
    );
    ensure!(
        parent.header.number == n
            && parent.header.timestamp == h + 6
            && child.header.timestamp == h + 8
    );
    ensure!(
        ingress[1] < 8000 && (9000..10000).contains(&c_ms),
        "arrival wave missed its window"
    );
    ensure!(agree, "follower disagreement");
    let groups = if release_ms > 11900 {
        0
    } else if g1_only {
        1
    } else {
        2
    };
    ensure!(
        landed.transactions.hashes().any(|t| t == g1) == (groups > 0)
            && landed.transactions.hashes().any(|t| t == g2) == (groups == 2)
    );
    ensure!(
        l1_receipts.iter().all(|r| r["ok"] == true)
            && l1_receipts
                .iter()
                .filter(|r| r["to"] == json!(world.post_batch_target))
                .count()
                == usize::from(groups > 0)
    );
    if groups > 0 {
        ensure!(
            l1_receipts
                .iter()
                .any(|r| r["hash"] == json!(evidence_hash)
                    && r["to"] == json!(world.post_batch_target)),
            "safe advance belongs to a different L1 post"
        );
    } else {
        ensure!(evidence_hash == landed.header.hash);
    }
    let proof = events
        .iter()
        .find(|e| e["kind"] == "proof_requested" && e["detail"]["groups"] == 2)
        .context("missing rich proof request")?;
    let verified = events
        .iter()
        .find(|e| e["kind"] == "proof_received" && e["candidate_id"] == proof["candidate_id"])
        .and_then(|e| e["timestamp_ms"].as_u64())
        .map(|ms| ms - h * 1000);
    ensure!(
        match release_ms {
            0 => verified.is_some_and(|ms| ms < 6000),
            8500 =>
                verified.is_some_and(|ms| (8500..11900).contains(&ms))
                    && child_seen[1] < 8500
                    && b_seen[1] < 8500,
            _ => verified.is_none(),
        },
        "proof and publication missed timing arm"
    );
    ensure!(marker == U256::from(if release_ms == 0 { 2 } else { 0 }));
    ensure!(
        first_body
            .iter()
            .filter(|t| [a, b, b2, c, d].contains(t))
            .copied()
            .eq([b, b2])
            && (boundary.is_some() || first_body == [b, b2]),
        "published +8 admitted the wrong named transactions or order"
    );
    ensure!(
        receipt.status()
            && receipt.block_hash == Some(child.header.hash)
            && receipt.transaction_index
                == first_body.iter().position(|t| *t == b).map(|p| p as u64)
    );
    let canonical = full_block(&reader, n + 1).await?;
    let canonical_bytes = signed_body(&canonical)?;
    ensure!(
        signed_body(&child)? == canonical_bytes,
        "replacement changed advertised signed transactions or order"
    );
    ensure!(
        (canonical.header.hash != child.header.hash) == (release_ms == 8500),
        "unexpected +8 replacement"
    );
    for hash in [b, b2] {
        let index = first_body
            .iter()
            .position(|t| *t == hash)
            .context("missing B from first body")?;
        check_receipt(&reader, hash, &canonical, index, true).await?;
    }
    if first_new > 14 {
        ensure!(
            window[4]
                .transactions
                .hashes()
                .eq(fourteen.transactions.hashes()),
            "replay repacked the published +14 block"
        );
    }
    if boundary.is_some() {
        // A successful HTTP response may reach the client after the block
        // already includes the transaction. Report latency independently.
        let seven = traffic.get(SEVEN).context("missing scheduled wave")?;
        println!(
            "MIDPOINT_WAVE {}",
            json!({"sent_ack_hash":seven,
            "acks_after_cutoff":seven.iter().filter(|t| t.1 >= 8000).count()})
        );
        check_wave(&traffic, &first_body)?;
        for (i, (_, _, hash)) in traffic.iter().enumerate() {
            let tx = reader
                .get_transaction_receipt(*hash)
                .await?
                .context("missing follower transfer")?;
            let block = chain
                .iter()
                .find(|b| Some(b.header.number) == tx.block_number)
                .context("unmined transfer or height outside the measured slot")?;
            let index = tx
                .transaction_index
                .context("unindexed follower transfer")? as usize;
            ensure!(
                tx.status()
                    && (!SEVEN.contains(&i) || tx.block_number == Some(n + 1))
                    && tx.block_hash == Some(block.header.hash)
                    && block.transactions.hashes().nth(index) == Some(*hash),
                "transfer index differs from canonical body"
            );
        }
        let safe = reader.get_block_by_number(BlockNumberOrTag::Safe).await?;
        ensure!(
            safe.is_some_and(|b| b.header.number >= n + 5)
                && same_block(&block_at(&reader, n + 5).await?, &window[5]),
            "safe +16 endpoint changed during receipt verification"
        );
        println!(
            "MIDPOINT_LOAD {}",
            json!({"accepted":traffic.len(),"canonical_plus7":seven.len(),"body":first_body.len(),"unique_blocks":chain.len()})
        );
    }
    let settled_marker = slot_zero(&reader, probe, BlockNumberOrTag::Number(n)).await?;
    ensure!(settled_marker == U256::from(groups));
    for (hash, expected) in [(a, groups == 2), (d, groups != 1), (c, true)] {
        let heights: Vec<_> = window
            .iter()
            .filter(|b| b.transactions.hashes().any(|id| id == hash))
            .map(|b| b.header.timestamp - h)
            .collect();
        let tick = if hash == c { 10 } else { first_new };
        ensure!(
            heights == [tick],
            "wrong canonical placement for {hash}: {heights:?}"
        );
        let block = &window[((tick - 6) / 2) as usize];
        let index = block
            .transactions
            .hashes()
            .position(|v| v == hash)
            .context("missing canonical probe")?;
        for rpc in [&producer, &reader] {
            check_receipt(rpc, hash, block, index, expected).await?;
        }
    }
    println!(
        "MIDPOINT_REPLAY {}",
        json!({"g1_only":g1_only,"release_ms":release_ms,"verified_ms":verified,"groups":groups,
        "provisional":child.header.hash,"canonical":canonical.header.hash,"signed_bytes":canonical_bytes})
    );
    world.midpoint_succeeded();
    Ok(())
}
