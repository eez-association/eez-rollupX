//! Reverse a reconciled miss into the original signed submission at the same L1 slot.
use super::*;

midpoint_tests! {
    original_full_after_miss => reverse_miss(2, Retry::Unsettled, false),
    original_g1_after_miss => reverse_miss(1, Retry::Unsettled, false),
    original_full_after_settled_retry => reverse_miss(2, Retry::Private, false),
    original_g1_after_settled_retry => reverse_miss(1, Retry::Private, false),
    anchored_full_after_settled_retry => reverse_miss(2, Retry::Private, true),
    g1_after_public_retry_is_remined => reverse_miss(1, Retry::Public, false),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Retry {
    Unsettled,
    Private,
    Public,
}

async fn reverse_miss(groups: usize, retry: Retry, warm_anchor: bool) -> Result<()> {
    let settle_retry = retry != Retry::Unsettled;
    let mut world = setup_midpoint_e2e().await?;
    let (probe, proxy, follower) = world.start_midpoint_observers(FOLLOWER_NAME).await?;
    let l1 = ProviderBuilder::new().connect_http(world.l1_rpc().parse()?);
    let producer = ProviderBuilder::new().connect_http(world.l2_rpc().parse()?);
    let reader = ProviderBuilder::new().connect_http(follower.l2_rpc_url().parse()?);
    let timeout = Duration::from_secs(90);
    let genesis = block_at(&producer, 0).await?;
    if warm_anchor {
        // The fork must retain this accepted ordinary transaction and its endpoint.
        let warm = send(
            &world.l2_rpc(),
            ANVIL_KEY_4,
            world.l2_chain_id,
            ANVIL_ADDR_3,
            &[],
        )
        .await?;
        let height = wait_safe_transfer(&reader, warm)
            .await
            .context("non-genesis anchor not established")?;
        println!("ANCHOR {}", json!({"hash":warm,"height":height}));
    }
    let (parent, n) = next_window(&l1, genesis.header.timestamp, timeout).await?;
    let h = parent.timestamp;
    let target = parent.number + 1;
    let cursor = world.node.signal_cursor()?;
    world
        .l1_reorg_control
        .as_mut()
        .context("missing local consensus control")?
        .delay_slot(h + 12)
        .await?;
    world.hold_next_bundle()?;
    let [g1, g2] = send_groups(&world, proxy).await?;
    let mut request = wait_for(Duration::from_secs(8), || async { world.held_bundle() }).await?;
    let bundle = &mut request["params"][0];
    ensure!(bundle["blockNumber"] == format!("{target:#x}"));
    let txs = bundle_txs(bundle, h + 12, &[g1, g2])?;
    let post = post_hash(txs)?;
    txs.truncate(1 + groups);
    world.release_bundle(&request)?;
    wait_until(h + 7).await;
    let [a, d, b, b2] = send_wave_to(&world, probe, ANVIL_ADDR_3).await?;
    let first = wait_full_block(&producer, n + 1, 4).await?;
    ensure!(first.header.timestamp == h + 8 && first.transactions.hashes().eq([b, b2]));
    let original = signed_body(&first)?;
    world
        .l1_reorg_control
        .as_mut()
        .unwrap()
        .park_delayed_slot()
        .await?;
    let miss = block_at(&l1, target).await?;
    ensure!(
        miss.header.parent_hash == parent.hash
            && miss.header.timestamp == h + 12
            && miss.transactions.is_empty()
    );
    // Exercise replacement of the first new post-evidence block. An earlier
    // competitor is already eligible at +10 and belongs to frozen replay.
    wait_until(h + 13).await;
    let c = send_competitor(&world).await?;
    let miss_receipt = wait_for(Duration::from_secs(10), || async {
        Ok(producer.get_transaction_receipt(d).await?)
    })
    .await
    .context("D never received a miss-branch receipt")?;
    let c_miss = producer
        .get_transaction_receipt(c)
        .await?
        .context("C missing on miss branch")?;
    ensure!(
        miss_receipt.status() && c_miss.status() && miss_receipt.block_hash == c_miss.block_hash
    );
    let c_raw = producer
        .get_transaction_by_hash(c)
        .await?
        .context("C envelope missing before rollback")?
        .inner
        .encoded_2718();
    let miss_block = producer
        .get_block_by_hash(miss_receipt.block_hash.unwrap())
        .await?
        .unwrap();
    let miss_sync = block_at(&producer, n).await?;
    let miss_child = full_block(&producer, n + 1).await?;
    ensure!(
        signed_body(&miss_child)? == original
            && slot_zero(&producer, probe, miss_sync.header.hash).await? == U256::ZERO
    );
    let failed = producer
        .get_transaction_receipt(a)
        .await?
        .context("missing miss-branch A")?;
    check_receipt(
        &producer,
        a,
        &miss_block,
        failed.transaction_index.context("unindexed A")? as usize,
        false,
    )
    .await?;
    let before = producer
        .get_balance(failed.from)
        .block_id(miss_block.header.parent_hash.into())
        .await?;
    let after = producer
        .get_balance(failed.from)
        .block_id(miss_block.header.hash.into())
        .await?;
    ensure!(
        before == after + U256::from(failed.gas_used) * U256::from(failed.effective_gas_price),
        "incorrect gas charge for A"
    );

    ensure!(world.node.signals_since(cursor)?.iter().any(|e| {
        e.name == "eez.composer.settlement.reconciled"
            && e.fields["post_batch_hash"] == json!(post)
            && e.fields["outcomes"]
                .as_str()
                .is_some_and(|s| s.matches("Retryable").count() == 2)
    }));
    println!(
        "MISSED {}",
        json!({"groups":groups,"h":h,"n":n,"target":target,"parent":parent.hash,"post":post,"g1":g1,"g2":g2,"a":a,"b":b,"b2":b2,"c":c,"d":d,"sibling":miss.header.hash,"first8":first.header.hash,"empty8":miss_child.header.hash,"cd_block":miss_block.header.hash,"cd_tick":miss_block.header.timestamp-h})
    );
    if settle_retry {
        // Later G2 changes the marker, never the already charged receipt for A.
        let retry = wait_for(timeout, || async {
            let Some(retry) = l1.get_transaction_receipt(g2).await? else {
                return Ok(None);
            };
            let Some(application) = reader.get_transaction_receipt(a).await? else {
                return Ok(None);
            };
            let Some(safe) = reader.get_block_by_number(BlockNumberOrTag::Safe).await? else {
                return Ok(None);
            };
            Ok((retry.status()
                && retry.block_number.is_some_and(|k| k > target)
                && application == failed
                && safe.header.number >= n + 6
                && slot_zero(&reader, probe, safe.header.hash).await? == U256::from(2))
            .then_some((retry, application, safe)))
        })
        .await
        .context("later retry failed to become safe before the reversal")?;
        ensure!(l1.get_transaction_receipt(post).await?.is_none());
        println!(
            "ORPHANED_RETRY {}",
            json!({"l1":retry.0.block_hash,"height":retry.0.block_number,
            "a_block":retry.1.block_hash,"a_height":retry.1.block_number,"safe":retry.2.header.number})
        );
    }
    world.pause_bundles_after(0)?;
    world
        .l1_reorg_control
        .as_mut()
        .unwrap()
        .reorg_with_private_source(
            parent.number,
            parent.hash,
            (groups == 1 && retry == Retry::Private).then_some(g2),
        )
        .await?;
    let winner = block_at(&l1, target).await?;
    let expected = [post, g1, g2];
    ensure!(
        winner.header.hash != miss.header.hash
            && winner.header.timestamp == h + 12
            && winner.header.parent_hash == parent.hash
    );
    ensure!(
        winner
            .transactions
            .hashes()
            .eq(expected[..=groups].iter().copied()),
        "winning target txs {:?}",
        winner.transactions
    );
    for id in &expected[..=groups] {
        let r = l1
            .get_transaction_receipt(*id)
            .await?
            .context("missing L1 receipt")?;
        ensure!(r.status() && r.block_hash == Some(winner.header.hash));
    }
    world.node.wait_for_reorg_seen(timeout).await?;
    // A follower that never polled the short-lived empty sibling can adopt the
    // winner directly. Verify its actual block below in either case.
    let marker = U256::from(groups);
    // A follower can still report a higher safe height on the orphaned retry
    // while the producer has already applied the replacement at this height.
    let restored = wait_for(timeout, || async {
        let Some(block) = producer.get_block_by_number(n.into()).await? else {
            return Ok(None);
        };
        let Some(safe) = reader.get_block_by_number(BlockNumberOrTag::Safe).await? else {
            return Ok(None);
        };
        if safe.header.number < n {
            return Ok(None);
        }
        let Some(peer) = reader.get_block_by_number(n.into()).await? else {
            return Ok(None);
        };
        let value = slot_zero(&producer, probe, block.header.hash).await?;
        Ok((value == marker && same_block(&peer, &block)).then_some(block))
    })
    .await
    .context("producer and independent follower did not adopt the selected Sync hash and root")?;
    if settle_retry && groups == 2 {
        // The orphaned retry is already safe. Allow fresh posts while watching
        // ordinary receipts so a paused builder cannot account for their absence.
        world.resume_bundles()?;
    }
    let c_new = wait_for(timeout, || async {
        let r = producer.get_transaction_receipt(c).await?;
        let Some(r) = r else { return Ok(None) };
        let height = r.block_number.unwrap();
        let Some(block) = producer.get_block_by_number(height.into()).await? else {
            return Ok(None);
        };
        Ok((r.status()
            && r.block_hash == Some(block.header.hash)
            && block.header.hash != miss_block.header.hash)
            .then_some(r))
    })
    .await;
    if c_new.is_err() {
        let local = producer
            .get_block_by_number(BlockNumberOrTag::Latest)
            .await?
            .unwrap();
        let safe = reader
            .get_block_by_number(BlockNumberOrTag::Safe)
            .await?
            .unwrap();
        let child = full_block(&producer, n + 1).await?;
        let peer = reader.get_block_by_number((n + 1).into()).await?;
        let mut chain = Vec::new();
        // Look up blocks independently by height. A receipt lookup by transaction
        // hash can still refer to the branch that just lost fork choice.
        for height in n..=local.header.number {
            let Some(block) = producer.get_block_by_number(height.into()).await? else {
                continue;
            };
            let peer = reader.get_block_by_number(height.into()).await?;
            let wanted = block
                .transactions
                .hashes()
                .filter(|id| [a, b, b2, c, d].contains(id))
                .collect::<Vec<_>>();
            chain.push(json!({"height":height,"hash":block.header.hash,
                "parent":block.header.parent_hash,"named":wanted,
                "peer_hash":peer.as_ref().map(|p|p.header.hash),
                "peer_root_match":peer.as_ref().map(|p|p.header.state_root==block.header.state_root)}));
        }
        let target_now = block_at(&l1, target).await?;
        println!(
            "CANONICAL_BODIES {}",
            json!({"winner_still_canonical":target_now.header.hash==winner.header.hash,
            "safe_height":safe.header.number,"safe_hash":safe.header.hash,"blocks":chain})
        );
        let mut probes = Vec::new();
        for (name, id) in [("A", a), ("B", b), ("B2", b2), ("C", c), ("D", d)] {
            let tx = producer.get_transaction_by_hash(id).await?;
            let receipt = producer.get_transaction_receipt(id).await?;
            let peer_receipt = reader.get_transaction_receipt(id).await?;
            probes.push(json!({"name":name, "hash":id, "known_locally":tx.is_some(),
                "producer":receipt.map(|r|(r.block_number,r.block_hash,r.status())),
                "follower":peer_receipt.map(|r|(r.block_number,r.block_hash,r.status()))}));
        }
        println!(
            "RECOVERY_TIMEOUT {}",
            json!({"head":local.header.number,
            "safe":safe.header.number,"sync":restored.header.hash,"winner":winner.header.hash,
            "child":child.header.hash,"peer_child":peer.map(|s|s.header.hash),
            "child_txs":child.transactions.hashes().collect::<Vec<_>>(),
            "plus8_order_preserved":signed_body(&child)?==original,"probes":probes})
        );
    }
    if warm_anchor && c_new.is_err() {
        // A separate client action after the automatic recovery deadline. Preserve
        // the failed automatic-replay assertion even if resubmission succeeds.
        let response = producer.send_raw_transaction(&c_raw).await;
        let submitted = response.as_ref().is_ok_and(|r| r.tx_hash() == &c);
        let receipt = wait_for(Duration::from_secs(40), || async {
            let Some(r) = reader.get_transaction_receipt(c).await? else {
                return Ok(None);
            };
            let (Some(k), Some(i)) = (r.block_number, r.transaction_index) else {
                return Ok(None);
            };
            let Some(block) = reader.get_block_by_number(k.into()).await? else {
                return Ok(None);
            };
            let safe = reader
                .get_block_by_number(BlockNumberOrTag::Safe)
                .await?
                .unwrap();
            Ok((r.status()
                && k <= safe.header.number
                && r.block_hash == Some(block.header.hash)
                && block.header.hash != miss_block.header.hash
                && block.transactions.hashes().nth(i as usize) == Some(c))
            .then_some(r))
        })
        .await
        .ok();
        println!(
            "CLIENT_RESUBMISSION {}",
            json!({"same_hash_acknowledged":submitted,
            "rpc_error":response.err().map(|e|e.to_string()),"hash":c,
            "successful_follower_receipt":receipt.map(|r|(r.block_number,r.block_hash))})
        );
    }
    let c_new = c_new.context("C had no successful replacement receipt within 90 seconds")?;
    let restored_child = full_block(&producer, n + 1).await?;
    let ordered = signed_body(&restored_child)? == original;
    let ar = producer.get_transaction_receipt(a).await?;
    let dr = producer.get_transaction_receipt(d).await?;
    println!(
        "REPLACED {}",
        json!({"winner":winner.header.hash,"restored_sync":restored.header.hash,"restored_child":restored_child.header.hash,"ordered":ordered,"A":ar.as_ref().map(|r|(r.block_number,r.status())),"D":dr.as_ref().map(|r|(r.block_number,r.status())),"C":c_new.block_number,"marker":marker})
    );
    ensure!(ordered, "+8 order changed after L1 reorg");
    if groups == 1 {
        for rpc in [&producer, &reader] {
            for id in [a, d] {
                ensure!(
                    rpc.get_transaction_receipt(id).await?.is_none_or(|r| !r.status() && r.block_hash != Some(miss_block.header.hash)),
                    "orphan or successful receipt on G1-only state"
                );
            }
        }
        if retry != Retry::Public {
            ensure!(l1.get_transaction_receipt(g2).await?.is_none());
        }
    }
    if !settle_retry || groups == 1 {
        world.resume_bundles()?;
    }
    // A public orphaned source can spend its nonce outside the bundle. This is
    // conclusive failure of that envelope. Only a fresh application request can
    // produce the second effect in this scenario.
    let finishing_g2 = if retry == Retry::Public {
        let spent = wait_for(timeout, || async {
            let Some(r) = l1.get_transaction_receipt(g2).await? else {
                return Ok(None);
            };
            let Some(k) = r.block_number else {
                return Ok(None);
            };
            let Some(b) = l1.get_block_by_number(k.into()).await? else {
                return Ok(None);
            };
            Ok((k > target
                && !r.status()
                && r.block_hash == Some(b.header.hash)
                && b.transactions.hashes().any(|id| id == g2))
            .then_some(k))
        })
        .await
        .context("expected independently re-mined failed public G2")?;
        let fresh = send(&world.l1_xchain(), ANVIL_KEY_4, DEV_CHAIN_ID, proxy, &[2]).await?;
        ensure!(fresh != g2);
        println!(
            "PUBLIC_SOURCE {}",
            json!({"spent":g2,"failed_at":spent,"fresh":fresh})
        );
        fresh
    } else {
        g2
    };
    let end = wait_for(Duration::from_secs(130), || async {
        let Some(safe) = reader.get_block_by_number(BlockNumberOrTag::Safe).await? else {
            return Ok(None);
        };
        if slot_zero(&reader, probe, safe.header.hash).await? != U256::from(2) {
            return Ok(None);
        }
        for id in [a, b, b2, c, d] {
            if reader
                .get_transaction_receipt(id)
                .await?
                .is_none_or(|r| r.block_number.is_none_or(|n| n > safe.header.number))
            {
                return Ok(None);
            }
        }
        Ok(Some(safe.header.number))
    })
    .await
    .context("canonical probes or safe G2 effect missing")?;
    let mut effects = 0;
    let mut locations = Vec::new();
    for height in 1..=end {
        let from = block_at(&producer, height).await?;
        let to = if height == n + 1 {
            full_block(&reader, height).await?
        } else {
            block_at(&reader, height).await?
        };
        ensure!(same_block(&from, &to), "follower disagreement at {height}");
        let state = slot_zero(&reader, probe, to.header.hash).await?;
        if height == n + 1 {
            ensure!(signed_body(&to)? == original);
        }
        for (i, id) in to.transactions.hashes().enumerate() {
            let r: Value = reader
                .client()
                .request("eth_getTransactionReceipt", (id,))
                .await?;
            if r["type"] == "0x45" {
                ensure!(r["status"] == "0x1");
                effects += 1;
            }
            if [a, b, b2, c, d].contains(&id) {
                let success =
                    (id != a || state == U256::from(2)) && (id != d || state != U256::from(1));
                ensure!(to.header.hash != miss_block.header.hash);
                for rpc in [&producer, &reader] {
                    check_receipt(rpc, id, &to, i, success).await?;
                }
                locations.push((id, height, to.header.timestamp - h, i));
            }
        }
    }
    ensure!(
        effects == 2
            && locations.len() == 5
            && [a, b, b2, c, d]
                .iter()
                .all(|id| locations.iter().any(|row| row.0 == *id)),
        "unexpected canonical effect or user count {effects}, {locations:?}"
    );
    let final_g2 = l1
        .get_transaction_receipt(finishing_g2)
        .await?
        .context("G2 never landed")?;
    ensure!(final_g2.status() && (final_g2.block_number == Some(target)) == (groups == 2));
    println!(
        "VERIFIED {}",
        json!({"groups":groups,"effects":effects,"safe_heights":end,"locations":locations,"g2_l1":final_g2.block_number})
    );
    world.midpoint_succeeded();
    Ok(())
}
