//! Private offline prototype. All keys, roots, signer state and L1 headers are local fixtures.
use super::*;
use crate::testkit::history_observations::CaptureScenario;
use alloy_consensus::{
    Header, SignableTransaction as _, TxLegacy, transaction::SignerRecoverable as _,
};
use alloy_genesis::GenesisAccount;
use alloy_primitives::{Signature, TxKind};
use alloy_signer_local::PrivateKeySigner;
use eez_protocol::{
    entries::{InboundSidecar, IncomingEntry},
    native_source::LiveSourceContext,
    system_tx::{SystemTxContext, build_inbound_system_txs},
};

const READER: Address = Address::with_last_byte(0x91);
const SOURCE: Address = Address::with_last_byte(0x50);

fn l1_parent() -> Header {
    let first = crate::testkit::history::l1_spec().genesis_header().clone();
    let second = Header {
        number: 1,
        parent_hash: first.hash_slow(),
        timestamp: 80,
        ..first
    };
    Header {
        number: 2,
        parent_hash: second.hash_slow(),
        timestamp: 92,
        ..second
    }
}

fn sender(byte: u8) -> PrivateKeySigner {
    PrivateKeySigner::from_bytes(&B256::repeat_byte(byte)).unwrap()
}

fn sample(groups: usize) -> Fixture {
    let context = LiveSourceContext::new(1, l1_parent().hash_slow()).unwrap();
    let config = SystemTxContext {
        eezl2_address: eez_primitives::EEZL2_ADDRESS,
        l2_chain_id: 1,
        this_rollup_id: 1,
    };
    let native_prefix = (0..groups)
        .map(|i| {
            let sidecar = InboundSidecar::new(IncomingEntry {
                target: PROBE,
                source: SOURCE,
                value: U256::ZERO,
                data: Bytes::from(vec![i as u8 + 1]),
                source_rollup_id: RollupId::MAINNET,
                l2_rollup_id: RollupId(1),
                return_data: Bytes::new(),
                success: true,
            })
            .unwrap();
            build_inbound_system_txs(&[sidecar], &config).unwrap()[0]
                .at_position(
                    eez_protocol::l2::GAS_LIMIT,
                    0,
                    context.entry(i as u64).hash(),
                )
                .unwrap()
                .into()
        })
        .collect();
    // Inbound calls set slot 0 to their one-byte payload. An ordinary call with
    // empty data succeeds only after group 2 has set that slot to 2.
    let probe_code = hex::decode("3615600d575f3560f81c5f55005b5f546002146019575f5ffd5b00").unwrap();
    let mut accounts: Vec<_> = [0x22, 0x33]
        .into_iter()
        .map(|b| {
            (
                sender(b).address(),
                GenesisAccount {
                    balance: U256::from(10u64.pow(19)),
                    ..Default::default()
                },
            )
        })
        .collect();
    // A read-only callback returns success on the full branch. The second calldata
    // word selects the stride: zero gives common reads, 8192 gives divergent reads.
    let mut code = vec![0x5f, 0x35, 0x5f, 0x5f, 0x5f, 0x5f, 0x73];
    code.extend_from_slice(PROBE.as_slice());
    code.extend([0x5a, 0xfa, 0x60, 0x20, 0x35, 0x02, 0x01]);
    // LOG0(sum) makes incorrect storage reads observable by the receipt oracle.
    code.push(0x5f);
    for _ in 0..8 {
        code.extend([0x81, 0x54, 0x01, 0x90, 0x60, 0x01, 0x01, 0x90]);
    }
    code.extend([0x90, 0x50, 0x5f, 0x52, 0x60, 0x20, 0x5f, 0xa0, 0x00]);
    let slots = (0u64..128)
        .map(|k| {
            (
                B256::from(U256::from(k * 67)),
                B256::from(U256::from(k + 1)),
            )
        })
        .collect();
    accounts.push((
        READER,
        GenesisAccount {
            code: Some(code.into()),
            nonce: Some(1),
            storage: Some(slots),
            ..Default::default()
        },
    ));
    let mut fixture = Fixture::with_capture_scenario(
        false,
        Some(probe_code),
        CaptureScenario {
            accounts,
            native_prefix,
            midpoint: true,
            omit_donation: true,
            ..Default::default()
        },
    );
    fixture.blocks.truncate(6);
    fixture
}

fn full_request(
    fixtures: &[Fixture],
    service: &ServiceState,
    partial_override: Option<B256>,
) -> Vec<WindowChunk> {
    let full = &fixtures[2];
    let operations = payload(&full.blocks);
    let mut chunks = request(service, full.blocks.clone(), operations.clone());
    let post = header_mut(&mut chunks[0]).post_batch.as_mut().unwrap();
    let ctx = post.posting_context.clone().unwrap();
    assert_eq!(ctx.target_timestamp, 104);
    assert_eq!(ctx.parent_hash, l1_parent().hash_slow().as_slice());
    let mut batch = settlement::decode_canonical_post_batch(post.abi_calldata.clone())
        .unwrap()
        .as_batch()
        .clone();
    let mut roots: Vec<B256> = fixtures
        .iter()
        .map(|f| B256::from_slice(&f.blocks.last().unwrap().hash))
        .collect();
    if let Some(partial) = partial_override {
        roots[1] = partial;
    }
    assert!(roots.windows(2).all(|p| p[0] != p[1]));
    batch.entries[0].rootUpdates[0].newRoot = roots[0];
    eez_protocol::entries::finalize_l1_rolling_hashes(&mut batch).unwrap();
    let mut semantics = Vec::new();
    for i in 0..2 {
        let semantic = SemanticTransaction {
            origin_chain: RollupId::MAINNET,
            operations_version: Default::default(),
            tx_data: Bytes::new(),
            actions: vec![fixture_action(
                RollupId::MAINNET,
                RollupId(1),
                SOURCE,
                PROBE,
                U256::ZERO,
                Bytes::from(vec![i as u8 + 1]),
                Bytes::new(),
                true,
            )],
        };
        let mut source = semantic.materialize().unwrap().source;
        assert_eq!(source.batch.entries.len(), 1);
        source.batch.entries[0].rootUpdates = vec![RootUpdateSol {
            rollupId: 1,
            currentRoot: roots[i],
            newRoot: roots[i + 1],
            etherDelta: EtherDeltaSol::ZERO,
        }];
        eez_protocol::entries::finalize_l1_entry_traces(&mut source.batch, &source.entry_traces)
            .unwrap();
        batch.entries.extend(source.batch.entries);
        semantics.push(semantic);
    }
    batch.callData = operations.into();
    *post = public_input_post_batch_for_semantics(batch, &semantics);
    post.posting_context = Some(ctx);
    chunks
}

async fn prototype_server(service: Arc<ServiceState>) -> TestServer {
    // This complete-trie fixture includes inactive storage leaves in every block witness.
    // Use the finite captured-fixture envelope, with production validation intact.
    TestServer::with_limits(
        service,
        ServiceLimits::new(ServiceLimitsParams {
            max_window_blocks: nz(16),
            max_window_bytes: nz(16 * 1024 * 1024),
            max_window_witness_items: nz(100_000),
            stream_idle_timeout: Duration::from_secs(5),
            request_timeout: Duration::from_secs(30),
        })
        .unwrap(),
    )
    .await
}

mod trial;

#[tokio::test]
#[ignore = "explicit private midpoint root rejection control"]
async fn offline_midpoint_rejects_wrong_partial_commitment() {
    let fixtures: Vec<_> = (0..3).map(sample).collect();
    let service = state(&fixtures[2]);
    let input = full_request(&fixtures, &service, Some(B256::repeat_byte(0x99)));
    let server = prototype_server(service).await;
    let rejection = server.prove(input).await;
    assert_eq!(rejection.code(), Code::FailedPrecondition, "{rejection}");
    assert_eq!(rejection.message(), "settlement validation rejected");
}
