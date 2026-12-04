//! Difficulty verdict for one observed request. Whitelisted contracts are the
//! EEZ deployment, their EIP-1967 implementations, and registered
//! CrossChainProxies; their storage and opcodes never make a request difficult.

use std::collections::{HashMap, HashSet};

use alloy_primitives::{Address, B256, U256, b256};
use serde_json::{Value, json};

use super::{
    observe::{Observation, opcode_name},
    window::{SlotKey, WarmWindow, WindowInfo},
};

/// `bytes32(uint256(keccak256("eip1967.proxy.implementation")) - 1)`.
pub const EIP1967_IMPLEMENTATION_SLOT: B256 =
    b256!("0x360894a13ba1a3210667c828492db98dca3e2076cc3735a920a3ca505d382bbc");

/// Reports at most this many warm slots and opcode sites.
const MAX_REPORTED: usize = 8;

/// Storage reads at the request's pinned L1 state. `None` means unreadable,
/// which never whitelists anything.
pub type ReadStorage<'a> = &'a dyn Fn(Address, B256) -> Option<U256>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Whitelist {
    addresses: HashSet<Address>,
    registry: Address,
}

impl Whitelist {
    /// Resolve the configured deployment and each EIP-1967 implementation.
    pub fn resolve(registry: Address, base: &[Address], read: ReadStorage<'_>) -> Self {
        let mut addresses: HashSet<Address> = base.iter().copied().collect();
        addresses.insert(registry);
        let implementations: Vec<Address> = addresses
            .iter()
            .filter_map(|address| read(*address, EIP1967_IMPLEMENTATION_SLOT))
            .map(|word| Address::from_word(B256::from(word)))
            .filter(|implementation| !implementation.is_zero())
            .collect();
        addresses.extend(implementations);
        addresses.remove(&Address::ZERO);
        Self {
            addresses,
            registry,
        }
    }

    pub fn contains_static(&self, address: &Address) -> bool {
        self.addresses.contains(address)
    }
}

/// Registered proxy: `EEZ.authorizedProxies(addr).isProxy` at the pinned
/// state, or a registration written by the simulated request itself.
struct Membership<'a> {
    whitelist: &'a Whitelist,
    observation: &'a Observation,
    read: ReadStorage<'a>,
    cache: HashMap<Address, bool>,
}

impl Membership<'_> {
    fn contains(&mut self, address: Address) -> bool {
        if self.whitelist.contains_static(&address) {
            return true;
        }
        if let Some(known) = self.cache.get(&address) {
            return *known;
        }
        let key = eez_protocol::authorized_proxies::proxy_mapping_key(
            address,
            eez_protocol::EEZ_AUTHORIZED_PROXIES_SLOT,
        );
        let registered = self
            .observation
            .changed
            .contains(&(self.whitelist.registry, key))
            || (self.read)(self.whitelist.registry, key)
                .and_then(eez_protocol::authorized_proxies::decode_proxy_value)
                .is_some();
        self.cache.insert(address, registered);
        registered
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tier {
    Easy,
    Difficult,
}

impl Tier {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Easy => "easy",
            Self::Difficult => "difficult",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpcodeHit {
    pub opcode: u8,
    pub context: Address,
    pub code: Address,
    pub count: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Difficulty {
    pub tier: Tier,
    /// Warm slots changed plus distinct unpredictable opcode sites; zero is
    /// easy. Ordering places larger scores later.
    pub score: u32,
    pub warm_slots: u32,
    pub hottest: u32,
    pub warm_samples: Vec<(SlotKey, u32)>,
    pub opcodes: Vec<OpcodeHit>,
    pub changed_slots: usize,
    pub whitelisted_slots: usize,
    pub whitelisted_opcodes: usize,
    pub warm_min: u32,
    pub window: WindowInfo,
    pub truncated: bool,
}

impl Difficulty {
    pub fn is_difficult(&self) -> bool {
        self.tier == Tier::Difficult
    }

    pub fn json(&self, fee_percent: u16) -> Value {
        json!({
            "tier": self.tier.as_str(),
            "score": self.score,
            "feePercent": if self.is_difficult() { fee_percent } else { 100 },
            "reasons": {
                "warmSlots": self.warm_slots,
                "hottestWarmSlotChanges": self.hottest,
                "warmSlotSamples": self.warm_samples.iter().map(|((address, slot), count)| json!({
                    "address": address, "slot": slot, "windowChanges": count,
                })).collect::<Vec<_>>(),
                "opcodes": self.opcodes.iter().map(|hit| json!({
                    "opcode": opcode_name(hit.opcode), "context": hit.context,
                    "code": hit.code, "count": hit.count,
                })).collect::<Vec<_>>(),
            },
            "changedSlots": self.changed_slots,
            "whitelistedSlots": self.whitelisted_slots,
            "whitelistedOpcodeSites": self.whitelisted_opcodes,
            "observationTruncated": self.truncated,
            "window": {
                "warmMin": self.warm_min, "blocks": self.window.blocks,
                "firstBlock": self.window.first, "lastBlock": self.window.last,
                "transactions": self.window.transactions,
                "unreplayedTransactions": self.window.failed,
            },
        })
    }
}

pub fn assess(
    observation: &Observation,
    window: &WarmWindow,
    warm_min: u32,
    whitelist: &Whitelist,
    read: ReadStorage<'_>,
) -> Difficulty {
    let mut membership = Membership {
        whitelist,
        observation,
        read,
        cache: HashMap::new(),
    };
    let mut warm = Vec::new();
    let mut whitelisted_slots = 0;
    for key in &observation.changed {
        if membership.contains(key.0) {
            whitelisted_slots += 1;
            continue;
        }
        let count = window.count(key);
        if count >= warm_min {
            warm.push((*key, count));
        }
    }
    warm.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let mut opcodes = Vec::new();
    let mut whitelisted_opcodes = 0;
    for ((opcode, context, code), count) in &observation.opcodes {
        if membership.contains(*context) {
            whitelisted_opcodes += 1;
        } else {
            opcodes.push(OpcodeHit {
                opcode: *opcode,
                context: *context,
                code: *code,
                count: *count,
            });
        }
    }
    let warm_slots = u32::try_from(warm.len()).unwrap_or(u32::MAX);
    let score = warm_slots.saturating_add(u32::try_from(opcodes.len()).unwrap_or(u32::MAX));
    let hottest = warm.first().map_or(0, |(_, count)| *count);
    warm.truncate(MAX_REPORTED);
    opcodes.truncate(MAX_REPORTED);
    Difficulty {
        tier: if score > 0 {
            Tier::Difficult
        } else {
            Tier::Easy
        },
        score,
        warm_slots,
        hottest,
        warm_samples: warm,
        opcodes,
        changed_slots: observation.changed.len(),
        whitelisted_slots,
        whitelisted_opcodes,
        warm_min,
        window: window.info(),
        truncated: observation.truncated,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::difficulty::window::BlockChanges;

    const REGISTRY: Address = Address::repeat_byte(0xee);
    const ROLLUP: Address = Address::repeat_byte(0xe1);
    const ROLLUP_IMPL: Address = Address::repeat_byte(0xe2);
    const PROXY: Address = Address::repeat_byte(0xe3);
    const APP: Address = Address::repeat_byte(0xa1);

    fn read(address: Address, slot: B256) -> Option<U256> {
        if address == ROLLUP && slot == EIP1967_IMPLEMENTATION_SLOT {
            return Some(U256::from_be_slice(ROLLUP_IMPL.as_slice()));
        }
        let proxy_key = eez_protocol::authorized_proxies::proxy_mapping_key(PROXY, 0);
        if address == REGISTRY && slot == proxy_key {
            return Some(U256::from(1));
        }
        None
    }

    fn slot(address: Address, slot: u8) -> SlotKey {
        (address, B256::with_last_byte(slot))
    }

    fn window(hot: &[(SlotKey, usize)]) -> WarmWindow {
        let mut window = WarmWindow::new(10);
        let mut txs = Vec::new();
        for (key, count) in hot {
            for _ in 0..*count {
                txs.push(vec![*key]);
            }
        }
        window.insert(BlockChanges::from_transactions(1, B256::ZERO, txs, 0));
        window
    }

    fn whitelist() -> Whitelist {
        Whitelist::resolve(REGISTRY, &[ROLLUP], &read)
    }

    #[test]
    fn resolves_implementations_and_registered_proxies() {
        let whitelist = whitelist();
        assert!(whitelist.contains_static(&REGISTRY));
        assert!(whitelist.contains_static(&ROLLUP_IMPL));
        assert!(!whitelist.contains_static(&PROXY));
        let observation = Observation::default();
        let mut membership = Membership {
            whitelist: &whitelist,
            observation: &observation,
            read: &read,
            cache: HashMap::new(),
        };
        assert!(membership.contains(PROXY));
        assert!(!membership.contains(APP));
        // A proxy registered by the request itself is also whitelisted.
        let fresh = Address::repeat_byte(0xe4);
        let mut observation = Observation::default();
        observation.record_slots([(
            REGISTRY,
            eez_protocol::authorized_proxies::proxy_mapping_key(fresh, 0),
        )]);
        let mut membership = Membership {
            whitelist: &whitelist,
            observation: &observation,
            read: &read,
            cache: HashMap::new(),
        };
        assert!(membership.contains(fresh));
    }

    #[test]
    fn warm_slot_changes_are_difficult_unless_whitelisted() {
        let hot = slot(APP, 1);
        let cool = slot(APP, 2);
        let window = window(&[
            (hot, 4),
            (cool, 2),
            (slot(ROLLUP, 1), 9),
            (slot(PROXY, 1), 9),
        ]);
        let mut observation = Observation::default();
        observation.record_slots([cool, slot(APP, 3), slot(ROLLUP, 1), slot(PROXY, 1)]);
        let easy = assess(&observation, &window, 3, &whitelist(), &read);
        assert_eq!(easy.tier, Tier::Easy);
        assert_eq!(
            (easy.score, easy.changed_slots, easy.whitelisted_slots),
            (0, 4, 2)
        );

        observation.record_slots([hot]);
        let difficult = assess(&observation, &window, 3, &whitelist(), &read);
        assert_eq!(difficult.tier, Tier::Difficult);
        assert_eq!(
            (difficult.score, difficult.warm_slots, difficult.hottest),
            (1, 1, 4)
        );
        assert_eq!(difficult.warm_samples, vec![(hot, 4)]);
        let json = difficult.json(110);
        assert_eq!(json["tier"], "difficult");
        assert_eq!(json["feePercent"], 110);
        assert_eq!(json["reasons"]["hottestWarmSlotChanges"], 4);
        // A lower threshold turns the cool slot warm too.
        assert_eq!(
            assess(&observation, &window, 2, &whitelist(), &read).score,
            2
        );
        assert_eq!(easy.json(110)["feePercent"], 100);
    }

    #[test]
    fn unpredictable_opcodes_are_difficult_by_storage_context() {
        let window = WarmWindow::new(10);
        let mut observation = Observation::default();
        // Proxy context running some implementation: whitelisted.
        observation.record_opcode(0x44, PROXY, APP);
        observation.record_opcode(0x41, ROLLUP, ROLLUP_IMPL);
        let whitelisted = assess(&observation, &window, 3, &whitelist(), &read);
        assert_eq!(
            (whitelisted.tier, whitelisted.whitelisted_opcodes),
            (Tier::Easy, 2)
        );
        // An app delegating to the whitelisted implementation is not.
        observation.record_opcode(0x45, APP, ROLLUP_IMPL);
        observation.record_opcode(0x45, APP, ROLLUP_IMPL);
        let difficult = assess(&observation, &window, 3, &whitelist(), &read);
        assert_eq!(difficult.tier, Tier::Difficult);
        assert_eq!(
            difficult.opcodes,
            vec![OpcodeHit {
                opcode: 0x45,
                context: APP,
                code: ROLLUP_IMPL,
                count: 2
            }]
        );
        assert_eq!(
            difficult.json(110)["reasons"]["opcodes"][0]["opcode"],
            "GASLIMIT"
        );
    }

    #[test]
    fn unreadable_state_never_whitelists() {
        let whitelist = Whitelist::resolve(REGISTRY, &[ROLLUP], &|_, _| None);
        assert!(!whitelist.contains_static(&ROLLUP_IMPL));
        let mut observation = Observation::default();
        observation.record_opcode(0x44, PROXY, PROXY);
        let verdict = assess(&observation, &WarmWindow::new(1), 3, &whitelist, &|_, _| {
            None
        });
        assert_eq!(verdict.tier, Tier::Difficult);
    }
}
