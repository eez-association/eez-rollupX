//! Local speculative execution inputs and ordered publication records. An entry
//! supplies admission evidence only; it never grants settlement ownership.
use std::sync::Arc;

use alloy_eips::Encodable2718;
use alloy_primitives::{Address, B256, Bytes};
use eez_evm::EezEvmConfig;
use eez_l1::BundleTarget;
use reth_primitives_traits::SealedHeader;
use reth_storage_api::{BlockReader, StateProviderFactory};

use crate::local::BuiltSyncBlock;
use crate::local::build::replay_sync_block;

type PublishedBody = Arc<std::sync::OnceLock<Vec<Bytes>>>;

/// An absent attempt is not evidence of a miss. Proof preparation can still
/// be in flight, and the ledger does not survive a restart.
pub(super) fn admission<P: BlockReader<Header = alloy_consensus::Header>>(
    rollup: &super::RollupState<P>,
    parent: &SealedHeader,
    timing: super::RollupTiming,
) -> (Vec<crate::optimistic::AttemptRecord>, bool) {
    let head = &rollup.l1_head;
    let scan = head.policy_anchor_snapshot();
    let mut open = rollup.optimistic.reconciliation_attempts();
    let provider = rollup.l2_provider.as_ref();
    // commit_sequenced fences this canonical lookup against a changed parent.
    let (Some(at), Some(end)) = (scan.through, scan.endpoint) else {
        return (open, false);
    };
    if end.number > parent.number
        || provider
            .sealed_header(end.number)
            .ok()
            .flatten()
            .is_none_or(|h| h.hash() != end.hash)
    {
        return (open, false);
    }
    let depth = parent.number % u64::from(timing.k());
    let height = parent.number - depth;
    // A missed or never-submitted post does not advance the L2 endpoint.
    // Require the scanned L1 header to have passed the target and the local
    // Sync to contain no conditional effects before charging for a revert.
    let resolved = if depth < 3 {
        false
    } else if end.number >= height {
        true
    } else if let Some(history) = head.prepared_history()
        && let Ok(header) = history.chain().at(at.number)
        && header.hash() == at.hash
        && let Ok(sync) = sync_ancestor(provider, parent, height)
        && sync
            .timestamp
            .checked_add(timing.live_lead_seconds())
            .is_some_and(|target| header.header().timestamp >= target)
    {
        super::sync_block_is_empty(provider, &sync).unwrap_or(false)
    } else {
        false
    };
    if !head.generation_is(scan.generation) {
        return (open, false);
    }
    open.retain(|a| a.sync_height > end.number);
    let ordinary = resolved && open.is_empty();
    (open, ordinary)
}

/// Retain the winning bodies on every descendant of the candidate's common
/// parent, including the empty Sync that the independent clock can publish.
pub(super) struct MidpointWindow {
    pub(super) base: reth_primitives_traits::SealedHeader<alloy_consensus::Header>,
    pub(super) target: BundleTarget,
    // Empty until the physical prefixes are known. A window with no coverage
    // can publish paced blocks, but must keep ordinary pool transactions held.
    pub(super) candidate: std::sync::OnceLock<Option<MidpointCandidate>>,
    // Five ordinary children between successive midpoint Syncs (+8 through +16).
    pub(super) published: [PublishedBody; 5],
}

impl MidpointWindow {
    /// Recomposition may shrink a candidate to a subset of the states already
    /// simulated. It cannot introduce a new possible state behind a published receipt.
    pub(super) fn register(&self, candidate: Option<MidpointCandidate>) -> Result<(), String> {
        if let Err(next) = self.candidate.set(candidate)
            && let Some(Some(original)) = self.candidate.get()
            && !next.is_some_and(|next| {
                original.includes(next.full_hash)
                    && next
                        .prefixes
                        .iter()
                        .all(|(_, hash)| original.includes(*hash))
            })
        {
            return Err("midpoint recomposition exceeds original branch coverage".into());
        }
        Ok(())
    }

    /// Rebuild alternatives only from bodies actually published on this parent chain.
    pub(super) fn child_lineage<P: BlockReader>(
        &self,
        provider: &P,
        mut head: B256,
        index: usize,
    ) -> Result<(B256, Vec<Bytes>), String> {
        use alloy_consensus::BlockHeader as _;
        use reth_primitives_traits::{Block as _, BlockBody as _};
        let mut children = Vec::with_capacity(index);
        for slot in self.published[..index].iter().rev() {
            let saved = slot.get().ok_or("missing published midpoint child")?;
            let block = provider
                .block_by_hash(head)
                .map_err(|e| e.to_string())?
                .ok_or("missing midpoint child block")?;
            if &block.body().encoded_2718_transactions() != saved {
                return Err("published midpoint body differs from parent chain".into());
            }
            head = block.header().parent_hash();
            children.push(alloy_rlp::encode(block).into());
        }
        children.reverse();
        Ok((head, children))
    }

    pub(super) fn publication_index<P: BlockReader<Header = alloy_consensus::Header>>(
        &self,
        provider: &P,
        parent: &reth_primitives_traits::SealedHeader<alloy_consensus::Header>,
    ) -> Result<Option<usize>, String> {
        let Some(index) = parent
            .number
            .checked_sub(self.base.number + 1)
            .and_then(|n| usize::try_from(n).ok())
            .filter(|&i| i < self.published.len())
        else {
            return Ok(None);
        };
        let ancestor = sync_ancestor(provider, parent, self.base.number + 1)?;
        Ok((ancestor.parent_hash == self.base.hash()).then_some(index))
    }
}

pub(super) fn sync_ancestor<P: BlockReader<Header = alloy_consensus::Header>>(
    provider: &P,
    parent: &SealedHeader,
    height: u64,
) -> Result<SealedHeader, String> {
    let mut ancestor = parent.clone();
    for _ in height..parent.number {
        ancestor = provider
            .sealed_header_by_hash(ancestor.parent_hash)
            .map_err(|e| e.to_string())?
            .ok_or("missing midpoint ancestor")?;
    }
    if ancestor.number != height {
        return Err("wrong midpoint ancestor height".into());
    }
    Ok(ancestor)
}

pub(super) struct MidpointCandidate {
    pub(super) full_hash: B256,
    full_block: Bytes,
    transactions: Vec<Bytes>,
    // Exact transaction counts for the empty state and each distinct possible
    // settlement prefix. Reexecution must reproduce its declared commitment.
    prefixes: Vec<(usize, B256)>,
    timestamp: u64,
    beneficiary: Address,
}

impl MidpointCandidate {
    pub(super) fn from_checkpoints(
        built: &BuiltSyncBlock,
        ordinary_prefix_hash: B256,
        effects: &[B256],
        positions: &[usize],
        hashes: &[B256],
    ) -> Option<Self> {
        if built.block.body().transactions.len() > 16 || effects.len() > 8 {
            return None;
        }
        let transactions: Vec<Bytes> = built
            .block
            .body()
            .transactions
            .iter()
            .map(|t| t.encoded_2718().into())
            .collect();
        let empty_len = usize::from(
            transactions
                .first()
                .is_some_and(|t| t.first() == Some(&0x46)),
        );
        let mut prefixes = vec![(empty_len, ordinary_prefix_hash)];
        for hash in effects {
            if prefixes.iter().any(|(_, h)| h == hash) {
                continue;
            }
            let index = hashes.iter().position(|h| h == hash)?;
            // Core positions name the last included transaction (zero based).
            // Prefix replay takes the count, including that transaction.
            let end = positions.get(index)?.checked_add(1)?;
            if end > transactions.len() {
                return None;
            }
            prefixes.push((end, *hash));
        }
        Some(Self {
            full_hash: built.header.hash(),
            full_block: alloy_rlp::encode(built.block.sealed_block().clone_block()).into(),
            timestamp: built.header.timestamp,
            beneficiary: built.header.beneficiary,
            prefixes,
            transactions,
        })
    }

    pub(super) fn includes(&self, hash: B256) -> bool {
        self.full_hash == hash || self.prefixes.iter().any(|(_, h)| *h == hash)
    }

    pub(super) fn alternatives<P: StateProviderFactory>(
        &self,
        provider: &P,
        config: &EezEvmConfig,
        window: &MidpointWindow,
        selected: B256,
    ) -> Result<Vec<Bytes>, String> {
        if !self.includes(selected) {
            return Err("selected Sync is outside midpoint branch coverage".into());
        }
        let mut alternatives = Vec::new();
        if self.full_hash != selected {
            alternatives.push(self.full_block.clone());
        }
        for &(end, hash) in &self.prefixes {
            if hash == selected || hash == self.full_hash {
                continue;
            }
            let prefix = replay_sync_block(
                provider,
                config,
                &window.base,
                self.timestamp,
                self.beneficiary,
                &self.transactions[..end],
            )
            .map_err(|e| e.to_string())?;
            if prefix.header.hash() != hash {
                return Err("midpoint prefix commitment mismatch".into());
            }
            alternatives.push(alloy_rlp::encode(prefix.block.sealed_block().clone_block()).into());
        }
        Ok(alternatives)
    }
}

#[test]
fn empty_coverage_rejects_drift_and_preserves_published_order() {
    use reth_provider::test_utils::MockEthProvider;
    let window = MidpointWindow {
        base: SealedHeader::seal_slow(Default::default()),
        target: BundleTarget::Exact {
            block: 1,
            timestamp: 12,
        },
        candidate: Default::default(),
        published: Default::default(),
    };
    let empty = B256::repeat_byte(1);
    let sibling = B256::repeat_byte(2);
    let candidate = |full_hash| MidpointCandidate {
        full_hash,
        full_block: Bytes::new(),
        transactions: vec![],
        prefixes: vec![(0, empty)],
        timestamp: 6,
        beneficiary: Address::ZERO,
    };
    window.register(Some(candidate(empty))).unwrap();
    let body = vec![Bytes::from_static(&[2]), Bytes::from_static(&[1])];
    window.published[0].set(body.clone()).unwrap();
    assert!(window.register(Some(candidate(sibling))).is_err());
    assert_eq!(window.published[0].get(), Some(&body));
    let coverage = window.candidate.get().unwrap().as_ref().unwrap();
    let provider: MockEthProvider = MockEthProvider::new();
    let config = EezEvmConfig::for_l1_simulation(Arc::new(
        reth_chainspec::ChainSpecBuilder::mainnet().build(),
    ));
    assert!(
        coverage
            .alternatives(&provider, &config, &window, empty)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        coverage
            .alternatives(&provider, &config, &window, sibling)
            .unwrap_err(),
        "selected Sync is outside midpoint branch coverage"
    );
    let limited = MidpointWindow {
        candidate: Default::default(),
        ..window
    };
    limited.register(None).unwrap();
    limited.register(Some(candidate(empty))).unwrap();
    assert!(matches!(limited.candidate.get(), Some(None)));
}
