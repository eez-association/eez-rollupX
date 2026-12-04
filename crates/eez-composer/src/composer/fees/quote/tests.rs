use super::*;
use alloy_consensus::SignableTransaction;

struct NonceSnapshots {
    sender: Address,
    sampled: L1BlockRef,
    current: L1BlockRef,
    current_nonce: u64,
}

impl crate::local::provider::StateSnapshotProvider for NonceSnapshots {
    fn latest(
        &self,
    ) -> reth_storage_api::errors::provider::ProviderResult<reth_storage_api::StateProviderBox>
    {
        panic!("nonce freshness must use hash-bound states")
    }

    fn state_by_block_hash(
        &self,
        hash: alloy_primitives::B256,
    ) -> reth_storage_api::errors::provider::ProviderResult<reth_storage_api::StateProviderBox>
    {
        use reth_provider::test_utils::{ExtendedAccount, MockEthProvider};
        let nonce = if hash == self.sampled.hash {
            9
        } else {
            assert_eq!(hash, self.current.hash);
            self.current_nonce
        };
        let provider: MockEthProvider = MockEthProvider::new();
        provider.add_account(self.sender, ExtendedAccount::new(nonce, U256::ZERO));
        StateProviderFactory::latest(&provider)
    }
}

fn source_nonce_snapshot_regression(requested: Option<u64>) {
    let mut states = NonceSnapshots {
        sender: Address::repeat_byte(1),
        sampled: L1BlockRef {
            number: 39,
            hash: alloy_primitives::B256::repeat_byte(39),
        },
        current: L1BlockRef {
            number: 40,
            hash: alloy_primitives::B256::repeat_byte(40),
        },
        current_nonce: 10,
    };
    let pool = crate::held_pool::HeldPool::new(Default::default());
    // Ordinary nonce 9 has mined, so it is correctly absent from the held pool.
    // Explicit 10 must not be a permanent gap; omission must not select spent 9.
    let error =
        validate_source_nonce(&states, states.sender, states.sampled, states.current).unwrap_err();
    assert!(matches!(
        error,
        FeeQuoteError::SourceSnapshot {
            sampled_nonce: 9,
            current_nonce: 10,
            ..
        }
    ));
    assert_eq!(error.code(), "stale_context");
    assert_eq!(error.diagnostics().unwrap()["currentNonce"], "0xa");
    // Only after the completed context advances may the pool select nonce 10.
    validate_source_nonce(&states, states.sender, states.current, states.current).unwrap();
    assert_eq!(
        pool.quote_predecessors(states.sender, crate::Direction::Inbound, 10, requested, 8)
            .unwrap()
            .0,
        10
    );
    assert!(matches!(
        pool.quote_predecessors(states.sender, crate::Direction::Inbound, 10, Some(11), 8),
        Err(crate::held_pool::QuotePrefixError::Invalid(
            "queued nonce prefix has a gap"
        ))
    ));
    // Unrelated head advancement is still allowed. A later source consumption
    // must be caught by the same check at the end of calculation, including errors.
    states.current_nonce = 9;
    validate_source_nonce(&states, states.sender, states.sampled, states.current).unwrap();
    states.current_nonce = 10;
    assert!(matches!(
        validate_source_nonce(&states, states.sender, states.sampled, states.current),
        Err(FeeQuoteError::SourceSnapshot { .. })
    ));
}

#[test]
fn explicit_nonce_rejects_obsolete_snapshot_before_prefix_selection() {
    source_nonce_snapshot_regression(Some(10));
}

#[test]
fn omitted_nonce_rejects_obsolete_snapshot_before_prefix_selection() {
    source_nonce_snapshot_regression(None);
}

fn transaction() -> Value {
    json!({"type":"0x2","chainId":"0x1","from":Address::repeat_byte(0x11),
        "to":Address::repeat_byte(0x22),"nonce":"0x0","gas":"0x186a0","value":"0x0","data":"0x1234"})
}

#[test]
fn source_balance_errors_survive_priced_and_estimation_paths() {
    let balance = crate::SourceBalanceError {
        available: U256::from(999_999_946_856_400u64),
        required: U256::from(1_204_265_508_506_016u64),
        chain_id: 906969,
    };
    let error =
        eez_protocol::ExecutorErrorKind::SourceBlocked(eez_protocol::SourceCondition::Balance {
            required: balance.required,
            available: balance.available,
        })
        .into();
    for error in [
        source_simulation_error(balance.chain_id, error),
        compact::estimate_error(
            super::super::super::estimate::EstimateError::InsufficientFunds(balance.clone()),
        ),
    ] {
        assert_eq!(error.code(), "insufficient_funds");
        let details = error.diagnostics().unwrap();
        assert_eq!(details["reason"], "source_balance");
        assert_eq!(details["sourceChainId"], "0xdd6d9");
        assert_eq!(details["availableBalance"], json!(balance.available));
        assert_eq!(details["requiredBalance"], json!(balance.required));
        assert_eq!(
            details["shortfall"],
            json!(U256::from(204_265_561_649_616u64))
        );
        assert!(details.get("requiredPayment").is_none());
    }
    let provider_error = eez_protocol::ExecutorErrorKind::Unavailable(
        "insufficient funds in backend error text".into(),
    )
    .into();
    assert!(matches!(
        source_simulation_error(balance.chain_id, provider_error),
        FeeQuoteError::Unavailable("source simulation")
    ));
}

#[test]
fn transaction_profile_is_explicit_and_bounded() {
    let parsed = L2FeeRequest::parse(&transaction()).unwrap();
    assert_eq!(parsed.tx.gas_limit(), 100_000);
    for (field, value) in [
        ("gas", json!(100000)),
        ("nonce", json!("0x00")),
        ("chainId", json!("0x0")),
        ("gas", json!("0x1000001")),
        ("type", json!("0x4")),
        ("to", Value::Null),
        (
            "data",
            json!(format!("0x{}", "ff".repeat(MAX_CALLDATA + 1))),
        ),
        ("from", json!(eez_primitives::SYSTEM_ADDRESS)),
    ] {
        let mut bad = transaction();
        bad[field] = value;
        assert!(L2FeeRequest::parse(&bad).is_err(), "{field}");
    }
    for field in ["gas", "value", "nonce", "from"] {
        let mut bad = transaction();
        bad.as_object_mut().unwrap().remove(field);
        assert!(L2FeeRequest::parse(&bad).is_err());
    }
    for field in [
        "accessList",
        "authorizationList",
        "maxFeePerGas",
        "gasPrice",
    ] {
        let mut bad = transaction();
        bad[field] = json!([]);
        assert!(L2FeeRequest::parse(&bad).is_err());
    }
}

#[test]
fn quote_and_signed_admission_accept_the_full_source_transaction_gas_range() {
    use alloy_network::TxSignerSync;
    let signer = alloy_signer_local::PrivateKeySigner::from_bytes(
        &alloy_primitives::B256::with_last_byte(7),
    )
    .unwrap();
    // Include the recorded Falcon Safe creation/transfer limits, not just gas used.
    for tx_type in [0, 2] {
        for gas_limit in [
            21_000, 5_000_001, 6_050_247, 6_037_754, 16_777_216, 20_999, 16_777_217,
        ] {
            let mut input = transaction();
            input["type"] = json!(format!("{tx_type:#x}"));
            let mut tx = L2FeeRequest::parse(&input).unwrap().tx;
            input["gas"] = json!(format!("{gas_limit:#x}"));
            let envelope = match &mut tx {
                TypedTransaction::Legacy(tx) => {
                    tx.gas_limit = gas_limit;
                    tx.gas_price = 456;
                    let signature = signer.sign_transaction_sync(tx).unwrap();
                    alloy_consensus::TxEnvelope::from(tx.clone().into_signed(signature))
                }
                TypedTransaction::Eip1559(tx) => {
                    tx.gas_limit = gas_limit;
                    tx.max_priority_fee_per_gas = 123;
                    tx.max_fee_per_gas = 456;
                    let signature = signer.sign_transaction_sync(tx).unwrap();
                    alloy_consensus::TxEnvelope::from(tx.clone().into_signed(signature))
                }
                _ => unreachable!(),
            };
            for result in [
                L2FeeRequest::parse(&input),
                L2FeeRequest::from_signed(&envelope),
            ] {
                if (21_000..=16_777_216).contains(&gas_limit) {
                    assert_eq!(result.unwrap().tx.gas_limit(), gas_limit);
                } else {
                    assert!(matches!(
                        result,
                        Err(FeeQuoteError::Invalid("gas must be 21000..16777216"))
                    ));
                }
            }
        }
    }
}

#[test]
fn quote_and_signed_admission_enforce_64_kib_calldata_boundary() {
    use alloy_network::TxSignerSync;
    let signer = alloy_signer_local::PrivateKeySigner::from_bytes(
        &alloy_primitives::B256::with_last_byte(7),
    )
    .unwrap();
    for tx_type in [0, 2] {
        for length in [0, 12_288, 13_000, 65_535, 65_536, 65_537] {
            let data = Bytes::from(vec![0xff; length]);
            let mut input = transaction();
            input["type"] = json!(format!("{tx_type:#x}"));
            input["gas"] = json!("0x1000000");
            let mut tx = L2FeeRequest::parse(&input).unwrap().tx;
            match &mut tx {
                TypedTransaction::Legacy(tx) => tx.input = data.clone(),
                TypedTransaction::Eip1559(tx) => tx.input = data.clone(),
                _ => unreachable!(),
            }
            let signature = signer.sign_transaction_sync(&mut tx).unwrap();
            let envelope = tx.into_envelope(signature);
            input["data"] = json!(data);
            for result in [
                L2FeeRequest::parse(&input),
                L2FeeRequest::from_signed(&envelope),
            ] {
                if length <= 65_536 {
                    assert_eq!(
                        result.unwrap().tx.input(),
                        &data,
                        "type {tx_type}, {length}"
                    );
                } else {
                    assert!(
                        matches!(result, Err(FeeQuoteError::Invalid(message))
                            if message == "calldata must be hex and at most 64 KiB"),
                        "type {tx_type}, {length}: {result:?}"
                    );
                }
            }
            let compact = CompactFeeRequest::parse(&input, &json!({}));
            assert_eq!(compact.is_ok(), length <= 65_536, "{compact:?}");
        }
    }
    for data in ["0x0", "0xzz", "ff"] {
        let mut input = transaction();
        input["data"] = json!(data);
        assert!(matches!(
            L2FeeRequest::parse(&input),
            Err(FeeQuoteError::Invalid(_))
        ));
    }
}

#[test]
fn signed_admission_recovers_sender_and_preserves_fee_caps() {
    use alloy_network::TxSignerSync;
    let signer = alloy_signer_local::PrivateKeySigner::from_bytes(
        &alloy_primitives::B256::with_last_byte(7),
    )
    .unwrap();
    let mut tx = L2FeeRequest::parse(&transaction())
        .unwrap()
        .tx
        .eip1559()
        .unwrap()
        .clone();
    tx.max_priority_fee_per_gas = 123;
    tx.max_fee_per_gas = 456;
    let signature = signer.sign_transaction_sync(&mut tx).unwrap();
    let envelope = alloy_consensus::TxEnvelope::from(tx.clone().into_signed(signature));
    let request = L2FeeRequest::from_signed(&envelope).unwrap();
    assert_eq!(request.sender, signer.address());
    assert_eq!(request.tx, tx.clone().into());
    assert!(request.signed_fees);

    tx.access_list = alloy_eips::eip2930::AccessList(vec![alloy_eips::eip2930::AccessListItem {
        address: Address::repeat_byte(0x22),
        storage_keys: vec![],
    }]);
    let signature = signer.sign_transaction_sync(&mut tx).unwrap();
    assert!(matches!(
        L2FeeRequest::from_signed(&tx.into_signed(signature).into()),
        Err(FeeQuoteError::Unsupported(
            "access lists are outside the quote profile"
        ))
    ));
}

#[test]
fn legacy_admission_preserves_gas_price_and_requires_replay_protection() {
    use alloy_network::TxSignerSync;
    let signer = alloy_signer_local::PrivateKeySigner::from_bytes(
        &alloy_primitives::B256::with_last_byte(7),
    )
    .unwrap();
    let mut tx = alloy_consensus::TxLegacy {
        chain_id: Some(1),
        gas_limit: 100_000,
        gas_price: 15,
        to: TxKind::Call(Address::repeat_byte(0x22)),
        ..Default::default()
    };
    let signature = signer.sign_transaction_sync(&mut tx).unwrap();
    let envelope = tx.clone().into_signed(signature).into();
    let request = L2FeeRequest::from_signed(&envelope).unwrap();
    assert_eq!(request.sender, signer.address());
    assert!(request.signed_fees);
    let fields = request.fields(5, 15);
    assert_eq!(fields["type"], "0x0");
    assert_eq!(fields["gasPrice"], "0xf");
    assert!(fields.get("maxFeePerGas").is_none());
    assert!(fields.get("maxPriorityFeePerGas").is_none());
    let env = request.env(5, 15);
    assert!(matches!(env.inner(), evm2::ethereum::TxEnvelope::Legacy(_)));
    assert_eq!(env.max_priority_fee_per_gas(), None);
    assert_eq!(env.max_fee_per_gas(), 15);
    assert_eq!(env.chain_id(), Some(1));

    tx.chain_id = None;
    let signature = signer.sign_transaction_sync(&mut tx).unwrap();
    assert!(matches!(
        L2FeeRequest::from_signed(&tx.into_signed(signature).into()),
        Err(FeeQuoteError::Unsupported(
            "legacy source requires EIP-155 replay protection"
        ))
    ));
}

#[test]
fn legacy_quote_sizes_the_actual_eip155_envelope() {
    use alloy_eips::Decodable2718;
    for chain in [1, 906969, u64::from(u32::MAX)] {
        let mut input = transaction();
        input["type"] = json!("0x0");
        input["chainId"] = json!(format!("{chain:#x}"));
        let request = L2FeeRequest::parse(&input).unwrap();
        let encoded = request.sizing_bytes(5, 15).unwrap();
        let decoded = alloy_consensus::TxEnvelope::decode_2718(&mut encoded.as_ref()).unwrap();
        assert_eq!(decoded.ty(), 0);
        assert_eq!(decoded.chain_id(), Some(chain));
        assert_eq!(decoded.gas_price(), Some(15));
        assert_eq!(decoded.effective_tip_per_gas(10), Some(5));
        assert_eq!(decoded.effective_tip_per_gas(16), None);
        for parity in [false, true] {
            let mut tx = request.tx.legacy().unwrap().clone();
            tx.gas_price = 15;
            let signature = Signature::new(U256::MAX, U256::MAX, parity);
            assert!(tx.into_signed(signature).encoded_2718().len() <= encoded.len());
        }
    }
}

#[test]
fn rounded_tip_covers_cost_without_using_the_gas_limit() {
    assert_eq!(required_tip(U256::from(100_001), 21_000).unwrap(), 5);
    assert_eq!(required_tip(U256::ZERO, 21_000).unwrap(), 0);
    assert!(required_tip(U256::MAX, 1).is_err());
    assert!(required_tip(U256::from(1), 0).is_err());
    for gas in [21_000, 99_999, 5_000_000] {
        let amount = U256::from(10_000_000_000_u64);
        let tip = required_tip(amount, gas).unwrap();
        assert!(U256::from(tip) * U256::from(gas) >= amount);
        assert!(U256::from(tip - 1) * U256::from(gas) < amount);
    }
}

#[test]
fn difficulty_premium_applies_only_to_difficult_requests_and_matches_admission() {
    use crate::difficulty::{Config, DifficultyTracker, Observation};
    let policy =
        super::super::pricing::tests::parse(super::super::pricing::tests::policy_json()).unwrap();
    let tracker = DifficultyTracker::new(Config::default(), Address::repeat_byte(0xee), Vec::new());
    let easy = tracker.assess(&Observation::default(), &|_, _| None);
    let mut observed = Observation::default();
    observed.record_opcode(0x44, Address::repeat_byte(0xa1), Address::repeat_byte(0xa1));
    let difficult = tracker.assess(&observed, &|_, _| None);
    assert!(difficult.is_difficult() && !easy.is_difficult());

    let cost = U256::from(1_000_000_000_000_u64);
    let base = policy.required_payment(cost).unwrap();
    let gas = 123_457;
    // The admission rule: a signed tip must cover `minimum_l2` over the source gas.
    let admits = |paid_tip: u128, payment: &super::super::pricing::RequiredPayment| {
        required_tip(payment.minimum_l2, gas).unwrap() <= paid_tip
    };

    // Feature disabled or easy request: identical payment.
    for (tracker, difficulty) in [
        (None, Some(&difficult)),
        (Some(&tracker), Some(&easy)),
        (Some(&tracker), None),
    ] {
        let same =
            premium_payment(tracker, policy.required_payment(cost).unwrap(), difficulty).unwrap();
        assert_eq!(
            (same.l1, same.l2, same.minimum_l1, same.minimum_l2),
            (base.l1, base.l2, base.minimum_l1, base.minimum_l2)
        );
    }

    let bumped = premium_payment(
        Some(&tracker),
        policy.required_payment(cost).unwrap(),
        Some(&difficult),
    )
    .unwrap();
    for (before, after) in [
        (base.l1, bumped.l1),
        (base.l2, bumped.l2),
        (base.minimum_l1, bumped.minimum_l1),
        (base.minimum_l2, bumped.minimum_l2),
    ] {
        assert_eq!(after, (before * U256::from(110)).div_ceil(U256::from(100)));
    }
    // Subtotal, risk and profit stay the measured components.
    assert_eq!(
        (bumped.subtotal, bumped.risk, bumped.profit),
        (base.subtotal, base.risk, base.profit)
    );
    // The difficult quote's tip passes the difficult admission check...
    let quoted_tip = required_tip(bumped.l2, gas).unwrap();
    assert!(admits(quoted_tip, &bumped));
    // ...while the undiscounted quote no longer does.
    let old_tip = required_tip(base.minimum_l2, gas).unwrap();
    assert!(admits(old_tip, &base));
    assert!(!admits(old_tip, &bumped));

    let l1 = policy.required_l1_payment(cost).unwrap();
    let l1_bumped = premium_l1_payment(
        Some(&tracker),
        policy.required_l1_payment(cost).unwrap(),
        Some(&difficult),
    )
    .unwrap();
    assert_eq!(
        l1_bumped.minimum_l1,
        (l1.minimum_l1 * U256::from(110)).div_ceil(U256::from(100))
    );
    assert_eq!(
        l1_bumped.l1,
        (l1.l1 * U256::from(110)).div_ceil(U256::from(100))
    );
    let l1_easy = premium_l1_payment(
        Some(&tracker),
        policy.required_l1_payment(cost).unwrap(),
        Some(&easy),
    )
    .unwrap();
    assert_eq!((l1_easy.l1, l1_easy.minimum_l1), (l1.l1, l1.minimum_l1));
}

#[test]
fn placeholder_bounds_signature_encoding_but_env_has_real_sender() {
    let request = L2FeeRequest::parse(&transaction()).unwrap();
    let mut signed = request.tx.eip1559().unwrap().clone();
    signed.max_priority_fee_per_gas = 5;
    signed.max_fee_per_gas = 15;
    for signature in [
        Signature::new(U256::from(1), U256::from(2), false),
        Signature::new(U256::MAX, U256::MAX, true),
    ] {
        assert!(
            signed.clone().into_signed(signature).encoded_2718().len()
                <= request.sizing_bytes(5, 15).unwrap().len()
        );
    }
    let env = request.env(5, 15);
    assert_eq!(env.signer(), request.sender);
    assert_eq!(env.max_priority_fee_per_gas(), Some(5));
    assert_eq!(env.max_fee_per_gas(), 15);
    assert_eq!(env.gas_limit(), 100_000);
}

#[test]
fn cancellation_and_frame_exhaustion_fail_closed() {
    let cancelled = Arc::new(AtomicBool::new(false));
    let budget = Budget::new(Arc::clone(&cancelled), 1);
    assert!(budget.check().is_ok());
    budget.exhausted.store(true, Ordering::Relaxed);
    assert!(matches!(
        budget.check(),
        Err(FeeQuoteError::Limit("nested frame budget"))
    ));
    budget.exhausted.store(false, Ordering::Relaxed);
    cancelled.store(true, Ordering::Relaxed);
    assert!(budget.check().is_err());
}

#[test]
fn bounded_session_refuses_further_target_execution() {
    struct Counter(Arc<AtomicUsize>);
    impl TargetExecutionSession for Counter {
        fn execute(
            &mut self,
            _: ExecutionRequest,
            _: &mut CompositionBuilder,
        ) -> ExecutorResult<eez_protocol::ExecutionOutcome> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Ok(eez_protocol::ExecutionOutcome::Resolved {
                return_data: vec![],
                gas_used: 1,
                success: true,
            })
        }
        fn checkpoint(&mut self) -> ExecutorResult<SessionSnapshot> {
            Ok(Box::new(()))
        }
        fn rollback(&mut self, _: &SessionSnapshot) -> ExecutorResult<()> {
            Ok(())
        }
    }
    for (types, allowed_frames) in [(1, 32), (2, 64)] {
        let count = Arc::new(AtomicUsize::new(0));
        let budget = Arc::new(Budget::new(Arc::new(AtomicBool::new(false)), types));
        let mut session = BoundedSession {
            inner: Box::new(Counter(Arc::clone(&count))),
            budget: Arc::clone(&budget),
        };
        let req = ExecutionRequest {
            call_mode: eez_protocol::CallMode::Mutable,
            target_address: Address::ZERO,
            data: Bytes::new(),
            value: U256::ZERO,
            source_address: Address::ZERO,
            source_rollup_id: RollupId(1),
        };
        let mut builder = CompositionBuilder::new(RollupId(1), HashMap::new());
        for _ in 0..allowed_frames {
            session.execute(req.clone(), &mut builder).unwrap();
        }
        assert!(session.execute(req.clone(), &mut builder).is_err());
        assert!(session.execute(req, &mut builder).is_err());
        assert_eq!(count.load(Ordering::Relaxed), allowed_frames);
        assert!(matches!(
            budget.check(),
            Err(FeeQuoteError::Limit("nested frame budget"))
        ));
    }
}

#[test]
fn advisory_parent_keeps_ordinary_history_and_excludes_unsettled_native_effects() {
    use reth_provider::test_utils::MockEthProvider;
    let provider = MockEthProvider::<eez_primitives::EezPrimitives>::new();
    let mut blocks = Vec::new();
    for number in 0..=4 {
        let mut block = eez_primitives::Block::default();
        block.header.number = number;
        block.header.parent_hash = blocks
            .last()
            .map_or(Default::default(), |header: &Header| header.hash_slow());
        if number == 2 || number == 4 {
            block.body.transactions.push(
                eez_primitives::SystemTransaction {
                    chain_id: 1,
                    source_hash: alloy_primitives::B256::from(
                        alloy_primitives::U256::from(number).to_be_bytes::<32>(),
                    ),
                    gas_limit: eez_primitives::SYSTEM_TX_GAS_CAP,
                    to: eez_protocol::EEZL2_ADDRESS,
                    value: U256::ZERO,
                    input: Bytes::new(),
                }
                .into(),
            );
        }
        blocks.push(block.header.clone());
        provider.add_block(block.header.hash_slow(), block);
    }
    let budget = Budget::new(Arc::new(AtomicBool::new(false)), 1);
    for (settled, expected) in [(0, 1), (2, 3), (4, 4)] {
        let endpoint = L2Endpoint {
            number: settled,
            hash: blocks[settled as usize].hash_slow(),
        };
        let parent = advisory_parent(&provider, endpoint, 4, &budget).unwrap();
        assert_eq!(parent.number, expected);
        assert_eq!(parent.hash(), blocks[expected as usize].hash_slow());
        assert!(history_size(&provider, &parent, endpoint, Address::ZERO, 4, &budget).is_ok());
    }
    assert!(matches!(
        advisory_parent(
            &provider,
            L2Endpoint {
                number: 0,
                hash: Default::default()
            },
            4,
            &budget
        ),
        Err(FeeQuoteError::Stale)
    ));
}

#[test]
fn quote_history_uses_the_posting_window_and_ignores_the_native_suffix() {
    use reth_provider::test_utils::MockEthProvider;
    let provider = MockEthProvider::<eez_primitives::EezPrimitives>::new();
    let mut hash = alloy_primitives::B256::ZERO;
    let mut endpoint = L2Endpoint { number: 0, hash };
    for number in 0..=600 {
        let mut block = eez_primitives::Block::default();
        block.header.number = number;
        block.header.parent_hash = hash;
        if number == 301 {
            block.body.transactions.push(
                eez_primitives::SystemTransaction {
                    chain_id: 1,
                    source_hash: alloy_primitives::B256::with_last_byte(0),
                    gas_limit: eez_primitives::SYSTEM_TX_GAS_CAP,
                    to: eez_protocol::EEZL2_ADDRESS,
                    value: U256::ZERO,
                    input: Bytes::new(),
                }
                .into(),
            );
        }
        hash = block.header.hash_slow();
        if number == 0 {
            endpoint.hash = hash;
        }
        provider.add_block(hash, block);
    }
    let budget = Budget::new(Arc::new(AtomicBool::new(false)), 1);
    // A 301-block posting window fits 300 ordinary blocks plus the new terminal.
    // The newer speculative suffix is irrelevant to this independent quote.
    let parent = advisory_parent(&provider, endpoint, 300, &budget).unwrap();
    assert_eq!(parent.number, 300);
    assert!(history_size(&provider, &parent, endpoint, Address::ZERO, 300, &budget).is_ok());
    for result in [
        advisory_parent(&provider, endpoint, 299, &budget).map(|_| ()),
        history_size(&provider, &parent, endpoint, Address::ZERO, 299, &budget).map(|_| ()),
    ] {
        assert!(matches!(
            result,
            Err(FeeQuoteError::Limit(
                "ordinary history exceeds posting window"
            ))
        ));
    }
}

#[test]
fn history_sizing_matches_encoding_and_refuses_unreconciled_native_blocks() {
    use alloy_network::TxSignerSync;
    use reth_provider::test_utils::MockEthProvider;
    let provider = MockEthProvider::<eez_primitives::EezPrimitives>::new();
    let genesis = Header::default();
    let endpoint = L2Endpoint {
        number: 0,
        hash: genesis.hash_slow(),
    };
    let signer = alloy_signer_local::PrivateKeySigner::from_bytes(
        &alloy_primitives::B256::with_last_byte(7),
    )
    .unwrap();
    let mut tx = L2FeeRequest::parse(&transaction())
        .unwrap()
        .tx
        .eip1559()
        .unwrap()
        .clone();
    let sig = signer.sign_transaction_sync(&mut tx).unwrap();
    let tx = eez_primitives::EezTxEnvelope::from(tx.into_signed(sig));
    let raw = Bytes::from(tx.encoded_2718());
    let beneficiary = Address::repeat_byte(0x44);
    let mut block = eez_primitives::Block::default();
    block.header.number = 1;
    block.header.parent_hash = endpoint.hash;
    block.header.beneficiary = beneficiary;
    block.body.transactions.push(tx);
    let parent = SealedHeader::seal_slow(block.header.clone());
    provider.add_block(parent.hash(), block.clone());
    let budget = Budget::new(Arc::new(AtomicBool::new(false)), 1);
    let measured = history_size(&provider, &parent, endpoint, beneficiary, 4, &budget).unwrap();
    let expected = eez_payload_codec::v0::encode(&[
        BlockRun {
            blocks: 1,
            beneficiary,
            extra_data: &[],
            transactions: &[raw],
        },
        BlockRun {
            blocks: 1,
            beneficiary,
            extra_data: eez_driver::BUILDER_EXTRA_DATA,
            transactions: &[],
        },
    ])
    .unwrap()
    .len();
    assert_eq!(measured, expected);
    assert!(matches!(
        history_size(
            &provider,
            &parent,
            L2Endpoint {
                hash: alloy_primitives::B256::ZERO,
                ..endpoint
            },
            beneficiary,
            4,
            &budget
        ),
        Err(FeeQuoteError::Stale)
    ));
    block.body.transactions = vec![
        eez_primitives::SystemTransaction {
            chain_id: 1,
            source_hash: alloy_primitives::B256::with_last_byte(0),
            gas_limit: eez_primitives::SYSTEM_TX_GAS_CAP,
            to: eez_protocol::EEZL2_ADDRESS,
            value: U256::ZERO,
            input: Bytes::new(),
        }
        .into(),
    ];
    provider.add_block(parent.hash(), block);
    assert!(matches!(
        history_size(&provider, &parent, endpoint, beneficiary, 4, &budget),
        Err(FeeQuoteError::Unavailable(
            "unsettled native history requires reconciliation"
        ))
    ));
}

#[test]
fn quote_blob_backlog_reserves_a_full_post() {
    let capacity = eez_blob_codec::DATA_BYTES_PER_BLOB;
    for maximum in [1, 2] {
        let operations = capacity * (maximum + 1);
        let result = da_estimate(operations, 512, Address::ZERO, maximum).unwrap();
        assert!(result.history_deferred);
        assert_eq!(result.blobs, maximum);
        assert!(result.bytes > operations);
    }
    let small = da_estimate(100, 512, Address::ZERO, 2).unwrap();
    assert_eq!((small.blobs, small.history_deferred), (1, false));
}

#[test]
fn quote_individually_oversized_group_is_not_deferred() {
    let capacity = eez_blob_codec::DATA_BYTES_PER_BLOB;
    let beneficiary = Address::repeat_byte(0x42);
    let terminal = eez_payload_codec::v0::encode_current(&[BlockRun {
        blocks: 1,
        beneficiary,
        extra_data: eez_driver::BUILDER_EXTRA_DATA,
        transactions: &[],
    }])
    .unwrap()
    .len();
    let overhead = eez_blob_codec::native_stream_len(terminal, 0).unwrap();
    for maximum in [1, 2] {
        let semantics = maximum * capacity - overhead;
        for operations in [terminal, capacity * (maximum + 1)] {
            let exact = da_estimate(operations, semantics, beneficiary, maximum).unwrap();
            assert_eq!(exact.blobs, maximum);
            assert_eq!(exact.history_deferred, operations != terminal);
            if operations == terminal {
                assert_eq!(exact.bytes, maximum * capacity);
            }
            assert!(matches!(
                da_estimate(operations, semantics + 1, beneficiary, maximum),
                Err(FeeQuoteError::Limit("blob allowance"))
            ));
        }
    }
}

#[test]
fn quote_blob_budget_keeps_exact_fit_and_zero_limit() {
    let operations = 100;
    let overhead = eez_blob_codec::native_stream_len(operations, 0).unwrap();
    let capacity = eez_blob_codec::DATA_BYTES_PER_BLOB;
    let exact = da_estimate(operations, capacity - overhead, Address::ZERO, 1).unwrap();
    assert_eq!(
        (exact.bytes, exact.blobs, exact.history_deferred),
        (capacity, 1, false)
    );
    assert!(da_estimate(100, 100, Address::ZERO, 0).is_err());
}

#[test]
fn tariff_sizing_keeps_full_history_above_the_quote_work_bound() {
    let estimate = da_estimate(MAX_DA_BYTES, 512, Address::ZERO, 1).unwrap();
    assert!(estimate.bytes > MAX_DA_BYTES);
    assert_eq!((estimate.blobs, estimate.history_deferred), (1, true));
}

#[derive(Clone, Default)]
struct CapturedLogs(std::sync::Arc<std::sync::Mutex<String>>);

impl tracing::field::Visit for CapturedLogs {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        use std::fmt::Write;
        write!(self.0.lock().unwrap(), " {field}={value:?}").unwrap();
    }
}

impl tracing::Subscriber for CapturedLogs {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, attrs: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        attrs.record(&mut self.clone());
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, values: &tracing::span::Record<'_>) {
        values.record(&mut self.clone());
    }
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        event.record(&mut self.clone());
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

#[tokio::test]
async fn escrow_quote_redacts_remote_failures() {
    use tracing::instrument::WithSubscriber as _;
    let replies = alloy_provider::mock::Asserter::new();
    replies.push_failure(serde_json::from_value(serde_json::json!({"code":-32603,"message":"sentinel-password","data":"https://sentinel-user@example.test/sentinel-path?key=sentinel-query"})).unwrap());
    let provider = alloy_provider::ProviderBuilder::default().connect_mocked_client(replies);
    let logs = CapturedLogs::default();
    let error = async {
        super::super::super::read_anchored_escrow(
            &provider,
            Address::ZERO,
            1,
            alloy_primitives::B256::ZERO,
        )
        .await
        .map_err(|e| unavailable("L1 escrow", e))
        .unwrap_err()
    }
    .with_subscriber(logs.clone())
    .await;
    assert!(matches!(error, FeeQuoteError::Unavailable("L1 escrow")));
    let logs = logs.0.lock().unwrap();
    assert!(logs.contains("-32603"), "{logs}");
    assert!(!logs.contains("sentinel-"), "{logs}");
}
