//! Sliding window of per-transaction net storage changes on recent canonical
//! L1 blocks. Each block keeps its own counts so eviction and reorg rewinds
//! subtract exactly what the block added; memory is bounded by the window.

use std::collections::{HashMap, HashSet, VecDeque};

use alloy_primitives::{Address, B256};

/// `(storage context address, slot)`.
pub type SlotKey = (Address, B256);

/// Distinct slots retained per block. A 60M-gas block cannot net-change more
/// than ~12k cold slots (5k gas each), so this only guards malformed input.
pub const MAX_SLOTS_PER_BLOCK: usize = 1 << 16;

/// Counts for one canonical block: how many of its transactions net-changed
/// each slot (one count per transaction, however often it wrote the slot).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockChanges {
    pub number: u64,
    pub hash: B256,
    pub transactions: usize,
    /// Transactions that could not be replayed; their changes are missing.
    pub failed: usize,
    pub truncated: bool,
    slots: HashMap<SlotKey, u32>,
}

impl BlockChanges {
    /// `per_tx` yields, for every replayed transaction, the slots whose final
    /// value differs from the value before that transaction. Duplicates within
    /// one transaction collapse to one count.
    pub fn from_transactions<I, S>(number: u64, hash: B256, per_tx: I, failed: usize) -> Self
    where
        I: IntoIterator<Item = S>,
        S: IntoIterator<Item = SlotKey>,
    {
        let mut slots: HashMap<SlotKey, u32> = HashMap::new();
        let mut transactions = 0;
        let mut truncated = false;
        for tx in per_tx {
            transactions += 1;
            let unique: HashSet<SlotKey> = tx.into_iter().collect();
            for key in unique {
                if let Some(count) = slots.get_mut(&key) {
                    *count = count.saturating_add(1);
                } else if slots.len() < MAX_SLOTS_PER_BLOCK {
                    slots.insert(key, 1);
                } else {
                    truncated = true;
                }
            }
        }
        Self {
            number,
            hash,
            transactions: transactions + failed,
            failed,
            truncated,
            slots,
        }
    }

    pub fn count(&self, key: &SlotKey) -> u32 {
        self.slots.get(key).copied().unwrap_or(0)
    }
}

#[derive(Debug, Clone)]
pub struct WarmWindow {
    capacity: u64,
    blocks: VecDeque<BlockChanges>,
    counts: HashMap<SlotKey, u32>,
}

/// Window coverage reported with each assessment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WindowInfo {
    pub blocks: usize,
    pub first: Option<u64>,
    pub last: Option<u64>,
    pub transactions: usize,
    pub failed: usize,
    pub slots: usize,
}

impl WarmWindow {
    pub fn new(capacity: u64) -> Self {
        assert!(capacity > 0, "window holds at least one block");
        Self {
            capacity,
            blocks: VecDeque::new(),
            counts: HashMap::new(),
        }
    }

    /// Add a canonical block. A block at or below the newest height replaces
    /// that height and everything above it (a reorg or replay); blocks that
    /// fall out of `(number - capacity, number]` are evicted.
    pub fn insert(&mut self, block: BlockChanges) {
        self.truncate_from(block.number);
        let oldest_kept = block.number.saturating_sub(self.capacity - 1);
        while self
            .blocks
            .front()
            .is_some_and(|front| front.number < oldest_kept)
        {
            let evicted = self.blocks.pop_front().expect("front checked");
            self.subtract(&evicted);
        }
        for (key, count) in &block.slots {
            let total = self.counts.entry(*key).or_insert(0);
            *total = total.saturating_add(*count);
        }
        self.blocks.push_back(block);
    }

    /// Drop every block at or above `number` (the first block of a reorged
    /// segment).
    pub fn truncate_from(&mut self, number: u64) {
        while self.blocks.back().is_some_and(|back| back.number >= number) {
            let removed = self.blocks.pop_back().expect("back checked");
            self.subtract(&removed);
        }
    }

    fn subtract(&mut self, block: &BlockChanges) {
        for (key, count) in &block.slots {
            if let Some(total) = self.counts.get_mut(key) {
                *total = total.saturating_sub(*count);
                if *total == 0 {
                    self.counts.remove(key);
                }
            }
        }
    }

    /// Window transactions that net-changed `key`.
    pub fn count(&self, key: &SlotKey) -> u32 {
        self.counts.get(key).copied().unwrap_or(0)
    }

    pub fn contains_block(&self, number: u64, hash: B256) -> bool {
        self.blocks
            .iter()
            .any(|block| block.number == number && block.hash == hash)
    }

    pub fn info(&self) -> WindowInfo {
        WindowInfo {
            blocks: self.blocks.len(),
            first: self.blocks.front().map(|block| block.number),
            last: self.blocks.back().map(|block| block.number),
            transactions: self.blocks.iter().map(|block| block.transactions).sum(),
            failed: self.blocks.iter().map(|block| block.failed).sum(),
            slots: self.counts.len(),
        }
    }

    /// The `limit` most-changed slots, highest first (diagnostics only).
    pub fn hottest(&self, limit: usize) -> Vec<(SlotKey, u32)> {
        let mut slots: Vec<_> = self
            .counts
            .iter()
            .map(|(key, count)| (*key, *count))
            .collect();
        slots.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        slots.truncate(limit);
        slots
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(address: u8, slot: u8) -> SlotKey {
        (Address::repeat_byte(address), B256::with_last_byte(slot))
    }

    fn block(number: u64, txs: Vec<Vec<SlotKey>>) -> BlockChanges {
        BlockChanges::from_transactions(number, B256::with_last_byte(number as u8), txs, 0)
    }

    #[test]
    fn counts_one_per_transaction_across_blocks() {
        let mut window = WarmWindow::new(10);
        // One transaction writing the same slot repeatedly counts once.
        window.insert(block(1, vec![vec![key(1, 1), key(1, 1), key(1, 2)]]));
        window.insert(block(2, vec![vec![key(1, 1)], vec![key(1, 1)], vec![]]));
        assert_eq!(window.count(&key(1, 1)), 3);
        assert_eq!(window.count(&key(1, 2)), 1);
        assert_eq!(window.count(&key(2, 1)), 0);
        let info = window.info();
        assert_eq!((info.blocks, info.first, info.last), (2, Some(1), Some(2)));
        assert_eq!(info.transactions, 4);
        assert_eq!(window.hottest(1), vec![(key(1, 1), 3)]);
    }

    #[test]
    fn evicts_blocks_outside_the_window_and_forgets_their_counts() {
        let mut window = WarmWindow::new(3);
        for number in 1..=3 {
            window.insert(block(number, vec![vec![key(1, 1)]]));
        }
        window.insert(block(4, vec![vec![key(1, 2)]]));
        assert_eq!(window.count(&key(1, 1)), 2, "block 1 evicted");
        window.insert(block(10, vec![]));
        assert_eq!(
            window.count(&key(1, 1)),
            0,
            "a height gap evicts stale blocks"
        );
        assert_eq!(window.count(&key(1, 2)), 0);
        assert_eq!(window.info().blocks, 1);
        assert_eq!(window.info().slots, 0, "zero counts are removed");
    }

    #[test]
    fn reorg_replaces_the_segment_and_its_counts() {
        let mut window = WarmWindow::new(10);
        for number in 1..=5 {
            window.insert(block(number, vec![vec![key(1, 1)]]));
        }
        // A replacement block 4 drops the old blocks 4 and 5.
        let replacement =
            BlockChanges::from_transactions(4, B256::repeat_byte(0xee), vec![vec![key(2, 2)]], 0);
        window.insert(replacement);
        assert_eq!(window.count(&key(1, 1)), 3);
        assert_eq!(window.count(&key(2, 2)), 1);
        assert!(window.contains_block(4, B256::repeat_byte(0xee)));
        assert!(!window.contains_block(5, B256::with_last_byte(5)));
        window.truncate_from(2);
        assert_eq!(window.count(&key(1, 1)), 1);
        assert_eq!(window.count(&key(2, 2)), 0);
    }

    #[test]
    fn failed_replays_are_reported_and_per_block_slots_are_bounded() {
        let changes = BlockChanges::from_transactions(
            1,
            B256::ZERO,
            vec![
                (0..=MAX_SLOTS_PER_BLOCK as u32)
                    .map(|i| (Address::ZERO, B256::from(alloy_primitives::U256::from(i)))),
            ],
            2,
        );
        assert!(changes.truncated);
        assert_eq!(changes.transactions, 3);
        assert_eq!(changes.failed, 2);
        let mut window = WarmWindow::new(1);
        window.insert(changes);
        assert_eq!(window.info().slots, MAX_SLOTS_PER_BLOCK);
        assert_eq!(window.info().failed, 2);
    }
}
