//! Experimental cross-chain transaction difficulty (opt-in,
//! `EEZ_COMPOSER_XCHAIN_DIFFICULTY=1`; see
//! `docs/proposals/xchain-difficulty.md`).
//!
//! A request is difficult when its L1 execution may change between
//! composition and inclusion: outside whitelisted EEZ contracts it either
//! net-changes a slot that at least `warm_min` transactions of the last
//! `window_blocks` canonical L1 blocks also changed, or executes PREVRANDAO,
//! COINBASE or GASLIMIT. Difficult requests pay a configured premium and are
//! composed after easier requests of the same phase.
//!
//! The window is fed by replaying each new canonical L1 block natively on its
//! parent state, one transaction at a time, so every count is a per-transaction
//! net change. Quotes reuse their existing native simulation through
//! [`observe`].

pub mod assess;
pub mod config;
pub mod observe;
pub mod order;
pub mod window;

use std::{
    collections::{HashMap, VecDeque},
    sync::{Mutex, RwLock},
};

use alloy_consensus::transaction::Recovered;
use alloy_eips::Decodable2718 as _;
use alloy_primitives::{Address, B256, Bytes, U256};
use reth_evm::ConfigureEvm as _;
use tracing::{Level, event};

pub use assess::{Difficulty, Tier, Whitelist};
pub use config::Config;
pub use observe::{Observation, Scope};
pub use window::{BlockChanges, WarmWindow, WindowInfo};

use crate::{HeldTx, LocalChainClient, local::SimState};

/// Admission records retained for ordering; older records are forgotten and
/// order as easy.
const BOOK_CAPACITY: usize = 16_384;

/// One canonical L1 block as delivered by the embedded node: transactions in
/// block order with their recovered senders, EIP-2718 encoded.
#[derive(Debug, Clone)]
pub struct L1Block {
    pub number: u64,
    pub hash: B256,
    pub parent_hash: B256,
    pub transactions: Vec<(Address, Bytes)>,
}

#[derive(Debug, Default)]
struct Book {
    scores: HashMap<B256, u32>,
    order: VecDeque<B256>,
}

impl Book {
    fn record(&mut self, hash: B256, score: u32) {
        if self.scores.insert(hash, score).is_none() {
            self.order.push_back(hash);
        }
        while self.order.len() > BOOK_CAPACITY {
            if let Some(oldest) = self.order.pop_front() {
                self.scores.remove(&oldest);
            }
        }
    }
}

/// Shared state of the feature: the warm-slot window, the deployment whitelist
/// and the difficulty recorded for admitted sources.
#[derive(Debug)]
pub struct DifficultyTracker {
    config: Config,
    registry: Address,
    whitelist: Vec<Address>,
    window: RwLock<WarmWindow>,
    book: Mutex<Book>,
}

impl DifficultyTracker {
    /// `registry` holds `authorizedProxies`; `whitelist` lists the other EEZ
    /// deployment contracts (rollup manager, proof systems, postBatch target).
    pub fn new(config: Config, registry: Address, mut whitelist: Vec<Address>) -> Self {
        whitelist.sort_unstable();
        whitelist.dedup();
        Self {
            window: RwLock::new(WarmWindow::new(config.window_blocks)),
            config,
            registry,
            whitelist,
            book: Mutex::default(),
        }
    }

    pub const fn config(&self) -> Config {
        self.config
    }

    pub fn window_info(&self) -> WindowInfo {
        self.window
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .info()
    }

    /// Apply one canonical-chain notification: drop a reverted segment, then
    /// replay the committed blocks that can still be inside the window. Runs
    /// synchronous EVM work; call it from a blocking worker.
    pub fn apply_canonical(
        &self,
        client: &LocalChainClient,
        reverted_from: Option<u64>,
        mut blocks: Vec<L1Block>,
    ) {
        if let Some(number) = reverted_from {
            self.window
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .truncate_from(number);
        }
        blocks.sort_by_key(|block| block.number);
        let newest = blocks.last().map_or(0, |block| block.number);
        let oldest = newest.saturating_sub(self.config.window_blocks - 1);
        for block in blocks.into_iter().filter(|block| block.number >= oldest) {
            if self
                .window
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains_block(block.number, block.hash)
            {
                continue;
            }
            let started = std::time::Instant::now();
            match replay_block(client, &block) {
                Ok(changes) => {
                    event!(name: "eez.composer.difficulty.block", Level::DEBUG,
                        number = block.number, hash = %block.hash,
                        transactions = changes.transactions, unreplayed = changes.failed,
                        truncated = changes.truncated,
                        elapsed_ms = started.elapsed().as_millis() as u64,
                        "L1 block added to the warm-slot window");
                    self.window
                        .write()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .insert(changes);
                }
                Err(error) => {
                    event!(name: "eez.composer.difficulty.block_skipped", Level::WARN,
                        number = block.number, hash = %block.hash, %error,
                        "L1 block not replayed; the warm-slot window omits it");
                }
            }
        }
    }

    /// Verdict for one request's observed L1 execution. `read` reads storage at
    /// the request's pinned L1 state (whitelist implementations and proxies).
    pub fn assess(&self, observation: &Observation, read: assess::ReadStorage<'_>) -> Difficulty {
        let whitelist = Whitelist::resolve(self.registry, &self.whitelist, read);
        let window = self
            .window
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assess::assess(observation, &window, self.config.warm_min, &whitelist, read)
    }

    /// Scale a required amount for a difficult request (rounding up).
    pub fn premium(&self, difficulty: &Difficulty, amount: U256) -> Option<U256> {
        if !difficulty.is_difficult() {
            return Some(amount);
        }
        let product = amount.checked_mul(U256::from(self.config.fee_percent))?;
        Some(product.div_ceil(U256::from(100)))
    }

    /// Record an admitted source's difficulty score for later ordering.
    pub fn record_score(&self, hash: B256, score: u32) {
        self.book
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .record(hash, score);
    }

    pub fn score(&self, hash: &B256) -> u32 {
        self.book
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .scores
            .get(hash)
            .copied()
            .unwrap_or(0)
    }

    /// Order one composition phase: most difficult last, per-sender nonce
    /// order and equal-score FIFO order unchanged.
    pub fn order_phase(&self, phase: &mut Vec<(usize, HeldTx)>) -> bool {
        order::order_by_difficulty(
            phase,
            |(_, held)| (held.sender, held.direction, held.nonce),
            |(_, held)| self.score(&held.hash),
        )
    }
}

/// Replay `block` on its parent state, one transaction at a time, and count
/// each transaction's net storage changes. Pre-block system calls are not
/// replayed; a transaction that fails validation is counted as unreplayed.
pub fn replay_block(client: &LocalChainClient, block: &L1Block) -> Result<BlockChanges, String> {
    let chain = client.chain_provider();
    let header = chain
        .headers
        .header_by_number(block.number)
        .map_err(|error| format!("header: {error}"))?
        .ok_or("header missing")?;
    if header.hash_slow() != block.hash {
        return Err("block is no longer canonical".into());
    }
    let state = chain
        .provider
        .state_by_block_hash(block.parent_hash)
        .map_err(|error| format!("parent state: {error}"))?;
    let env = chain
        .evm_config
        .evm_env(&header)
        .map_err(|error| format!("block environment: {error}"))?;
    let mut sim = SimState::new(state, None);
    let mut per_tx = Vec::with_capacity(block.transactions.len());
    let mut failed = 0;
    for (sender, raw) in &block.transactions {
        let Ok(tx) = eez_primitives::EezTxEnvelope::decode_2718_exact(raw) else {
            failed += 1;
            continue;
        };
        let tx = Recovered::new_unchecked(eez_evm::EezEvmTx::from(tx), *sender);
        match sim.transact(&chain.evm_config, &env, &tx, None) {
            Ok(result) => {
                per_tx.push(observe::changed_slots(&result.pending_state));
                sim.commit(&result.pending_state);
            }
            Err(error) => {
                tracing::trace!(number = block.number, %error, "L1 transaction not replayed");
                failed += 1;
            }
        }
    }
    Ok(BlockChanges::from_transactions(
        block.number,
        block.hash,
        per_tx,
        failed,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tracker(fee_percent: u16) -> DifficultyTracker {
        DifficultyTracker::new(
            Config {
                fee_percent,
                ..Config::default()
            },
            Address::repeat_byte(0xee),
            vec![Address::repeat_byte(0xe1), Address::repeat_byte(0xe1)],
        )
    }

    fn difficulty(score: u32) -> Difficulty {
        let mut observation = Observation::default();
        for index in 0..score {
            observation.record_opcode(
                0x44,
                Address::with_last_byte(index as u8 + 1),
                Address::ZERO,
            );
        }
        tracker(110).assess(&observation, &|_, _| None)
    }

    #[test]
    fn premium_applies_only_to_difficult_requests_and_rounds_up() {
        let default = tracker(110);
        assert_eq!(
            default.premium(&difficulty(0), U256::from(1000)),
            Some(U256::from(1000))
        );
        assert_eq!(
            default.premium(&difficulty(1), U256::from(1000)),
            Some(U256::from(1100))
        );
        assert_eq!(
            default.premium(&difficulty(1), U256::from(1001)),
            Some(U256::from(1102))
        );
        assert_eq!(default.premium(&difficulty(1), U256::MAX), None);
        assert_eq!(
            tracker(150).premium(&difficulty(2), U256::from(10)),
            Some(U256::from(15))
        );
    }

    #[test]
    fn order_phase_uses_recorded_scores_and_keeps_nonce_order() {
        let tracker = tracker(110);
        let held = |sender: u8, nonce: u64, hash: u8| HeldTx {
            raw_tx: Bytes::new(),
            hash: B256::with_last_byte(hash),
            attempts: 0,
            excluded_slots: 0,
            sender: Address::repeat_byte(sender),
            nonce,
            direction: crate::Direction::Inbound,
            max_fee_per_gas: 1,
            priority_fee_per_gas: 1,
        };
        let mut phase = vec![
            (0, held(1, 0, 1)),
            (1, held(1, 1, 2)),
            (2, held(2, 0, 3)),
            (3, held(3, 0, 4)),
        ];
        assert!(
            !tracker.order_phase(&mut phase),
            "unrecorded sources stay FIFO"
        );
        tracker.record_score(B256::with_last_byte(1), 2);
        tracker.record_score(B256::with_last_byte(4), 1);
        assert!(tracker.order_phase(&mut phase));
        assert_eq!(
            phase.iter().map(|(index, _)| *index).collect::<Vec<_>>(),
            vec![2, 3, 0, 1],
            "easy first, difficult last, sender 1 keeps nonce order"
        );
    }

    #[test]
    fn book_records_scores_and_forgets_oldest() {
        let tracker = tracker(110);
        let hash = B256::with_last_byte(1);
        assert_eq!(tracker.score(&hash), 0);
        tracker.record_score(hash, difficulty(2).score);
        assert_eq!(tracker.score(&hash), 2);
        let mut book = Book::default();
        for index in 0..=BOOK_CAPACITY as u64 {
            book.record(B256::from(U256::from(index)), 1);
        }
        assert_eq!(book.scores.len(), BOOK_CAPACITY);
        assert!(!book.scores.contains_key(&B256::ZERO));
    }
}
