//! Parent-derived timing and live/catch-up classification. These pure checks
//! require independently authenticated L1 context; they cannot establish it.

use alloy_consensus::Header;
use alloy_primitives::{Address, B256};
use serde::{Deserialize, Serialize};

use super::ProfileError;

/// Finalized L1 reference selected before calculating the L2 genesis hash.
/// Startup must check the exact canonical finalized header and chain identity;
/// deserialization alone does not authenticate these supplied values.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GenesisL1Reference {
    /// Settlement network's EIP-155 identity.
    pub chain_id: u64,
    /// Reference execution block number (zero is valid on private fixtures).
    pub number: u64,
    /// Exact reference header hash, including its timestamp and RANDAO.
    pub hash: B256,
    /// Reference timestamp, also fixing the settlement slot phase.
    pub timestamp: u64,
    /// Bootstrap randomness, retained until the first scheduled history update.
    pub prev_randao: B256,
}

/// Explicit genesis parameters, separate from local preparation/proof deadlines.
/// Mainnet uses 2-second blocks and six positions; Chiado uses 1 and five.
/// Private settlement networks may select their own whole-second schedule.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DerivationConfig {
    /// Recipient of ordinary L2 base fees, authenticated by the offline profile.
    #[serde(deserialize_with = "deserialize_fee_collector")]
    pub fee_collector: Address,
    /// Whole seconds between every pair of consecutive L2 blocks.
    pub block_interval_seconds: u64,
    /// Number of positions in a complete Sync-to-Sync interval, at least two.
    pub sync_interval_blocks: u32,
    /// Fixed history/PREVRANDAO update offset; must be less than the Sync interval.
    pub history_update_offset: u32,
    /// Independently authenticated startup reference for timing and bootstrap history.
    pub l1_reference: GenesisL1Reference,
}

/// A structurally checked schedule pinned to one exact L2 genesis. Its L1
/// reference still needs canonical/finalized authentication by the runtime.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Schedule {
    config: DerivationConfig,
    live_lead_seconds: u64,
    genesis_hash: B256,
    genesis_timestamp: u64,
    l1_slot_seconds: u64,
}

/// Endpoint eligibility relative to the settlement context. History and randomness
/// follow their fixed delayed schedule independently of this classification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnchorKind {
    /// Endpoint matches the live timestamp rule of the selected profile.
    Live,
    /// Endpoint predates the settlement context; cross-chain actions are forbidden.
    CatchUp,
}

impl Schedule {
    /// Reject invalid configuration or genesis values without supplying defaults
    /// or changing phase. This does not check L1 canonicality or finality.
    pub fn new(config: DerivationConfig, genesis: &Header) -> Result<Self, ProfileError> {
        Self::for_chain(config, genesis, 0)
    }

    /// The L2 chain ID comes from the same chain spec as the genesis header.
    /// Without it the experimental public schedule cannot be selected.
    pub fn for_chain(
        config: DerivationConfig,
        genesis: &Header,
        l2_chain_id: u64,
    ) -> Result<Self, ProfileError> {
        validate_fee_collector(config.fee_collector)?;
        let step = config.block_interval_seconds;
        let positions = config.sync_interval_blocks;
        if step == 0
            || positions < 2
            || config.history_update_offset >= positions
            || config.l1_reference.chain_id == 0
            || config.l1_reference.hash == B256::ZERO
        {
            return Err(ProfileError("invalid genesis derivation parameters"));
        }
        match config.l1_reference.chain_id {
            1 if (step, positions) != (2, 6) => {
                return Err(ProfileError(
                    "mainnet requires a 2-second, six-position schedule",
                ));
            }
            10200 if (step, positions) != (1, 5) => {
                return Err(ProfileError(
                    "Chiado requires a 1-second, five-position schedule",
                ));
            }
            _ => {}
        }
        let l1_slot_seconds = step
            .checked_mul(u64::from(positions))
            .ok_or(ProfileError("settlement interval overflow"))?;
        let phase = genesis
            .timestamp
            .checked_sub(config.l1_reference.timestamp)
            .ok_or(ProfileError("genesis precedes its L1 reference"))?;
        let hoodi = (config.l1_reference.chain_id, l2_chain_id) == (560_048, 926_969);
        if hoodi
            && (phase != 18
                || (step, positions, config.history_update_offset) != (2, 6, 5)
                || config.l1_reference.number == 0
                || crate::l1_history::HOODI
                    .slot(config.l1_reference.timestamp)
                    .is_none())
        {
            return Err(ProfileError("invalid Hoodi Sync shift genesis"));
        }
        let midpoint = hoodi
            || cfg!(feature = "offline-midpoint-prototype")
                && config.l1_reference.chain_id == 1337
                && (step, positions) == (2, 6)
                && phase >= 18
                && phase % 12 == 6;
        if genesis.number != 0
            || (!midpoint && !phase.is_multiple_of(l1_slot_seconds))
            || genesis.mix_hash != config.l1_reference.prev_randao
        {
            return Err(ProfileError(
                "genesis number, slot phase or reference RANDAO",
            ));
        }
        Ok(Self {
            config,
            live_lead_seconds: if midpoint { 6 } else { 0 },
            genesis_hash: genesis.hash_slow(),
            genesis_timestamp: genesis.timestamp,
            l1_slot_seconds,
        })
    }

    /// Shared delayed-update schedule. Reject a genesis before its bootstrap
    /// window; no legacy seed path or activation bootstrap is inferred.
    pub fn history(&self) -> Result<crate::l1_history::HistorySchedule, ProfileError> {
        let history = crate::l1_history::HistorySchedule::new(
            self.genesis_timestamp,
            self.config.block_interval_seconds,
            self.config.sync_interval_blocks,
            self.config.history_update_offset,
        )?;
        if self.config.l1_reference.timestamp > history.bootstrap_cutoff() {
            return Err(ProfileError("genesis reference is after bootstrap cutoff"));
        }
        Ok(history)
    }

    /// Exact genesis identity whose timestamp defines block-number alignment.
    pub const fn genesis_hash(&self) -> B256 {
        self.genesis_hash
    }

    /// Immutable parameters shared by production, reconstruction and replay.
    pub const fn config(&self) -> &DerivationConfig {
        &self.config
    }

    /// Nominal L1 interval in whole seconds, independent of missed slots.
    pub const fn l1_slot_seconds(&self) -> u64 {
        self.l1_slot_seconds
    }

    /// Derive the timestamp with checked multiplication/addition. No wall clock,
    /// local Live/Future label, or supplied child timestamp participates.
    pub fn timestamp(&self, number: u64) -> Result<u64, ProfileError> {
        number
            .checked_mul(self.config.block_interval_seconds)
            .and_then(|offset| self.genesis_timestamp.checked_add(offset))
            .ok_or(ProfileError("block timestamp overflow"))
    }

    /// Check the actual parent's position before deriving its next position.
    /// Parent hash/state authentication remains the caller's responsibility.
    pub fn next(&self, parent: &Header) -> Result<(u64, u64), ProfileError> {
        self.validate_position(parent)?;
        let number = parent
            .number
            .checked_add(1)
            .ok_or(ProfileError("block number overflow"))?;
        Ok((number, self.timestamp(number)?))
    }

    /// Whether this schedule requires the fresh Hoodi execution and header rules.
    pub fn hoodi_shift(&self) -> bool {
        self.config.l1_reference.chain_id == 560_048 && self.live_lead_seconds == 6
    }

    /// Distance from a live Sync block's execution time to its bound L1 target.
    pub const fn live_lead_seconds(&self) -> u64 {
        self.live_lead_seconds
    }

    /// A complete candidate starts from a Sync parent and ends at a Sync position.
    /// Wire count validity and operator replay budgets are separate checks.
    /// `has_actions` includes failed/static actions that emit no L2 transaction.
    pub fn candidate(
        &self,
        parent: &Header,
        blocks: u32,
        target_timestamp: u64,
        has_actions: bool,
    ) -> Result<(u64, AnchorKind), ProfileError> {
        self.validate_position(parent)?;
        let interval = u64::from(self.config.sync_interval_blocks);
        if blocks == 0
            || !parent.number.is_multiple_of(interval)
            || !u64::from(blocks).is_multiple_of(interval)
        {
            return Err(ProfileError(
                "candidate must cover complete Sync-to-Sync intervals",
            ));
        }
        let number = parent
            .number
            .checked_add(u64::from(blocks))
            .ok_or(ProfileError("candidate endpoint overflow"))?;
        let endpoint_timestamp = self.timestamp(number)?;
        let kind = self.anchor_kind(number, endpoint_timestamp, target_timestamp)?;
        if kind == AnchorKind::CatchUp && has_actions {
            return Err(ProfileError(
                "catch-up candidates cannot carry cross-chain actions",
            ));
        }
        Ok((number, kind))
    }

    /// Classify an endpoint against the bound settlement timestamp. Neither
    /// classification changes the delayed history/PREVRANDAO update schedule.
    pub fn anchor_kind(
        &self,
        number: u64,
        timestamp: u64,
        l1_timestamp: u64,
    ) -> Result<AnchorKind, ProfileError> {
        if !number.is_multiple_of(u64::from(self.config.sync_interval_blocks))
            || timestamp != self.timestamp(number)?
            || l1_timestamp
                .checked_sub(self.config.l1_reference.timestamp)
                .is_none_or(|offset| !offset.is_multiple_of(self.l1_slot_seconds))
            || timestamp > l1_timestamp
        {
            return Err(ProfileError(
                "anchor position or containing settlement slot",
            ));
        }
        Ok(
            if timestamp.checked_add(self.live_lead_seconds) == Some(l1_timestamp) {
                AnchorKind::Live
            } else {
                AnchorKind::CatchUp
            },
        )
    }

    /// Check Engine payload coordinates before a header or execution state exists.
    pub fn validate_coordinates(&self, number: u64, timestamp: u64) -> Result<(), ProfileError> {
        if timestamp != self.timestamp(number)? {
            return Err(ProfileError(
                "header does not occupy its genesis-derived position",
            ));
        }
        Ok(())
    }

    /// Enforce the same number/timestamp relationship on supplied replay headers.
    pub fn validate_position(&self, header: &Header) -> Result<(), ProfileError> {
        self.validate_coordinates(header.number, header.timestamp)?;
        if header.number == 0 && header.hash_slow() != self.genesis_hash {
            return Err(ProfileError(
                "header does not occupy its genesis-derived position",
            ));
        }
        Ok(())
    }
}

/// Reject destinations whose balance is reserved or cleared by the protocol.
/// Sender and block-beneficiary aliases remain valid ordinary recipients.
pub fn validate_fee_collector(address: Address) -> Result<(), ProfileError> {
    if address.is_zero()
        || address == eez_primitives::SYSTEM_ADDRESS
        || address == eez_primitives::EEZL2_ADDRESS
    {
        return Err(ProfileError("invalid L2 fee collector"));
    }
    Ok(())
}

fn deserialize_fee_collector<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Address, D::Error> {
    use serde::de::Error as _;
    let value = String::deserialize(deserializer)?;
    if value.len() != 42 || !value.starts_with("0x") {
        return Err(D::Error::custom(
            "feeCollector must be 0x followed by 40 hex digits",
        ));
    }
    let address = value.parse().map_err(D::Error::custom)?;
    validate_fee_collector(address).map_err(D::Error::custom)?;
    Ok(address)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(chain_id: u64, step: u64, positions: u32) -> (DerivationConfig, Header) {
        let seed = B256::with_last_byte(7);
        (
            DerivationConfig {
                fee_collector: alloy_primitives::address!(
                    "f39fd6e51aad88f6f4ce6ab8827279cfffb92266"
                ),
                history_update_offset: 0,
                block_interval_seconds: step,
                sync_interval_blocks: positions,
                l1_reference: GenesisL1Reference {
                    chain_id,
                    number: 10,
                    hash: B256::with_last_byte(10),
                    timestamp: 1000,
                    prev_randao: seed,
                },
            },
            Header {
                timestamp: 1000,
                mix_hash: seed,
                ..Default::default()
            },
        )
    }

    #[test]
    fn offline_midpoint_is_specific_to_the_fresh_local_genesis_and_exact_target() {
        let (config, mut genesis) = fixture(1337, 2, 6);
        genesis.timestamp += 18;
        if cfg!(feature = "offline-midpoint-prototype") {
            let schedule = Schedule::new(config, &genesis).unwrap();
            let e = genesis.timestamp + 12;
            assert_eq!(
                schedule.candidate(&genesis, 6, e + 6, true).unwrap().1,
                AnchorKind::Live
            );
            for wrong in [e, e + 4, e + 18] {
                assert!(schedule.candidate(&genesis, 6, wrong, true).is_err());
            }
            assert_eq!(
                schedule.candidate(&genesis, 6, e + 18, false).unwrap().1,
                AnchorKind::CatchUp
            );
        } else {
            assert!(Schedule::new(config, &genesis).is_err());
        }
        let (mainnet, _) = fixture(1, 2, 6);
        assert!(Schedule::new(mainnet, &genesis).is_err());
    }

    #[test]
    fn hoodi_shift_is_bound_to_both_chains_and_the_exact_public_slot() {
        let (mut config, mut genesis) = fixture(560_048, 2, 6);
        config.history_update_offset = 5;
        let reference = crate::l1_history::HOODI.amsterdam;
        config.l1_reference.timestamp = reference;
        genesis.timestamp = reference + 18;
        let schedule = Schedule::for_chain(config, &genesis, 926_969).unwrap();
        assert!(schedule.hoodi_shift());
        let target = reference + 36;
        assert_eq!(
            schedule.candidate(&genesis, 6, target, true).unwrap(),
            (6, AnchorKind::Live)
        );
        for wrong in [target - 6, target - 1, target + 12] {
            assert!(schedule.candidate(&genesis, 6, wrong, true).is_err());
        }
        assert_eq!(
            schedule
                .candidate(&genesis, 6, target + 12, false)
                .unwrap()
                .1,
            AnchorKind::CatchUp
        );
        assert!(Schedule::new(config, &genesis).is_err());
        assert!(Schedule::for_chain(config, &genesis, 696_990).is_err());
        for phase in [6, 12, 24, 30] {
            let mut other = genesis.clone();
            other.timestamp = reference + phase;
            assert!(Schedule::for_chain(config, &other, 926_969).is_err());
        }
        for (chain, step, count, offset, number, time) in [
            (1, 2, 6, 5, 10, reference),
            (560_048, 1, 12, 5, 10, reference),
            (560_048, 2, 6, 2, 10, reference),
            (560_048, 2, 6, 5, 0, reference),
            (560_048, 2, 6, 5, 10, reference - 12),
            (560_048, 2, 6, 5, 10, reference + 1),
        ] {
            let (mut bad, mut header) = fixture(chain, step, count);
            bad.l1_reference.timestamp = time;
            bad.l1_reference.number = number;
            bad.history_update_offset = offset;
            header.timestamp = time + 18;
            assert!(Schedule::for_chain(bad, &header, 926_969).is_err());
        }
    }

    #[test]
    fn exact_mainnet_and_chiado_positions_and_complete_intervals() {
        for (chain, step, positions) in [(1, 2, 6), (10200, 1, 5)] {
            let (config, genesis) = fixture(chain, step, positions);
            let schedule = Schedule::new(config, &genesis).unwrap();
            let slot = step * u64::from(positions);
            for n in 1..=u64::from(positions) * 3 {
                assert_eq!(schedule.timestamp(n).unwrap(), 1000 + n * step);
            }
            assert_eq!(schedule.next(&genesis).unwrap(), (1, 1000 + step));
            assert_eq!(
                schedule
                    .candidate(&genesis, positions, 1000 + slot, true)
                    .unwrap(),
                (u64::from(positions), AnchorKind::Live)
            );
            assert_eq!(
                schedule
                    .candidate(&genesis, positions * 2, 1000 + slot * 3, false)
                    .unwrap()
                    .1,
                AnchorKind::CatchUp
            );
            assert!(
                schedule
                    .candidate(&genesis, positions * 2, 1000 + slot * 3, true)
                    .is_err()
            );
            for count in [0, 1, positions - 1, positions + 1] {
                assert!(
                    schedule
                        .candidate(&genesis, count, 1000 + slot * 3, false)
                        .is_err()
                );
            }
            assert!(
                schedule
                    .candidate(&genesis, positions * 2, 1000 + slot, false)
                    .is_err()
            );
            assert!(
                schedule
                    .candidate(&genesis, positions, 1001 + slot, false)
                    .is_err()
            );
            let mut parent = genesis.clone();
            parent.number = 1;
            parent.timestamp += step;
            assert!(
                schedule
                    .candidate(&parent, positions, 1000 + slot * 2, false)
                    .is_err()
            );
            parent.timestamp += 1;
            assert!(schedule.next(&parent).is_err());
        }
    }

    #[test]
    fn full_u32_range_is_not_a_wire_ceiling_or_an_allocation() {
        let (config, genesis) = fixture(10200, 1, 5);
        let schedule = Schedule::new(config, &genesis).unwrap();
        let endpoint = u64::from(u32::MAX);
        assert_eq!(
            schedule
                .candidate(&genesis, u32::MAX, 1000 + endpoint, false)
                .unwrap(),
            (endpoint, AnchorKind::Live)
        );
        assert!(schedule.timestamp(u64::MAX).is_err());
        let overflow = Header {
            number: u64::MAX,
            timestamp: 1000,
            ..Default::default()
        };
        assert!(schedule.next(&overflow).is_err());
    }

    #[test]
    fn supplied_config_genesis_and_unknown_fields_are_rejected_without_defaults() {
        let (config, genesis) = fixture(1, 2, 6);
        for (step, positions) in [(0, 6), (2, 0), (1, 6), (2, 5), (u64::MAX, u32::MAX)] {
            let mut wrong = config;
            wrong.block_interval_seconds = step;
            wrong.sync_interval_blocks = positions;
            assert!(Schedule::new(wrong, &genesis).is_err());
        }
        let changes: &[fn(&mut Header)] = &[
            |h| h.timestamp += 1,
            |h| h.timestamp -= 1,
            |h| h.number = 1,
            |h| h.mix_hash = B256::ZERO,
        ];
        for change in changes {
            let mut wrong = genesis.clone();
            change(&mut wrong);
            assert!(Schedule::new(config, &wrong).is_err());
        }
        let mut document = serde_json::to_value(config).unwrap();
        document["blockIntervalMillis"] = 2000.into();
        assert!(serde_json::from_value::<DerivationConfig>(document).is_err());
    }

    #[test]
    fn fee_collector_is_required_exact_and_not_a_protocol_sink() {
        let (config, genesis) = fixture(1, 2, 6);
        let document = serde_json::to_value(config).unwrap();
        let mut absent = document.clone();
        absent.as_object_mut().unwrap().remove("feeCollector");
        assert!(serde_json::from_value::<DerivationConfig>(absent).is_err());
        for value in [
            serde_json::Value::Null,
            serde_json::json!(""),
            serde_json::json!(1),
            serde_json::json!("0x123"),
            serde_json::json!("f39fd6e51aad88f6f4ce6ab8827279cfffb92266"),
            serde_json::json!("0xgggggggggggggggggggggggggggggggggggggggg"),
            serde_json::json!(Address::ZERO),
            serde_json::json!(eez_primitives::SYSTEM_ADDRESS),
            serde_json::json!(eez_primitives::EEZL2_ADDRESS),
        ] {
            let mut bad = document.clone();
            bad["feeCollector"] = value;
            assert!(serde_json::from_value::<DerivationConfig>(bad).is_err());
        }
        for address in [
            Address::ZERO,
            eez_primitives::SYSTEM_ADDRESS,
            eez_primitives::EEZL2_ADDRESS,
        ] {
            assert!(
                Schedule::new(
                    DerivationConfig {
                        fee_collector: address,
                        ..config
                    },
                    &genesis
                )
                .is_err()
            );
        }
        let mut mixed = document.clone();
        mixed["feeCollector"] = serde_json::json!("0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266");
        assert_eq!(
            serde_json::from_value::<DerivationConfig>(mixed).unwrap(),
            config
        );
        let mut extra = document;
        extra["feeCollectorOverride"] = serde_json::json!(Address::repeat_byte(1));
        assert!(serde_json::from_value::<DerivationConfig>(extra).is_err());
    }
}
