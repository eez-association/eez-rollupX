//! Attempt-scoped transaction ownership. A height or an observer verdict is
//! never proof of completion; only canonical derivation plus source outcomes
//! can resolve an attempt.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

use alloy_primitives::{Address, B256, Bytes};
use eez_l1::L1BlockRef;
use eez_protocol::settlement_manifest::{SettlementManifest, TransactionReferences};
use reth_primitives_traits::SealedHeader;

use crate::held_pool::HeldTx;
use crate::ingress::Direction;

/// Identity carried by asynchronous observers. Height reuse cannot match it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttemptId {
    pub generation: u64,
    pub post_batch_hash: B256,
}

/// Submission observations never prove which users settled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubmissionObservation {
    /// Prepared before the submitter resolves/dispatches the target.
    Prepared,
    /// Recorded at the submitter's last gate, before the network request.
    Dispatched { block: u64, timestamp: u64 },
    /// The signed postBatch has a canonical receipt; derivation still decides
    /// which effects applied.
    Included { block: L1BlockRef },
    /// Conclusively not included in this slot.
    Excluded {
        block: u64,
        chargeable_hash: Option<B256>,
    },
    /// The exact, never-dispatched bundle failed local native effect validation.
    /// Reconcile source ownership before reducing its next whole-group selection.
    PreflightRejected {
        /// Set only by completed native execution of this signed L1 companion.
        source: Option<B256>,
    },
    /// Network error or incomplete observation. Retain ownership.
    Uncertain,
}

impl SubmissionObservation {
    pub(crate) fn charges_excluded_slot(&self, canonical: Option<L1BlockRef>) -> bool {
        matches!(self, Self::Excluded {block, chargeable_hash: Some(hash)}
            if canonical == Some(L1BlockRef {number: *block, hash: *hash}))
    }
}

/// Excluded target slots tolerated per user before eviction, independently of
/// the settlement-attempt bound. An excluded slot is one whose block was built
/// without the bundle — locally by the proposer, by a builder that never held
/// it, or by one that left it out — so the postBatch spent no gas. Many such
/// slots are outside the Composer's reach; charging them to the small
/// settlement bound evicted valid requests after a few unlucky slots. Twelve
/// slots (about 2.4 minutes on Ethereum) keeps a bundle that builders keep
/// rejecting bounded, while a run of unreachable slots no longer evicts.
pub const MAX_EXCLUDED_SLOT_ATTEMPTS: u32 = 12;

/// What a reconciled attempt charges to its retryable users.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttemptCharge {
    /// Nothing attributable to the users (skipped slot, uncertainty, deferral).
    None,
    /// The target block was built without the bundle. Counts only toward
    /// [`MAX_EXCLUDED_SLOT_ATTEMPTS`].
    ExcludedSlot,
    /// The postBatch landed but the user did not complete. Counts toward the
    /// caller's settlement-attempt bound, because each retry spends L1 gas.
    Settlement,
    /// An indivisible, never-dispatched candidate failed native execution.
    /// Shares the bounded execution-attempt counter without implying L1 spend.
    Preflight,
}

/// Explicit terminal user outcomes. Local policy terminations have no L1
/// dependency; canonical source outcomes must be reconsidered after a reorg.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalReason {
    Committed,
    SourceReverted,
    SourceCompletedWithMissingEffects,
    SourceCompleted,
    SourceNonceSpent,
    AttemptsExhausted,
    NonceGap,
    /// Removed from the pool without a settlement attempt: replaced by a
    /// higher-fee transaction with the same nonce, rejected by a composition
    /// rule other than its own simulation, or lost during recovery.
    PoolDiscarded,
    /// Evicted before any settlement attempt because composing it failed
    /// deterministically: the source transaction reverted in simulation, or
    /// its cross-chain calls cannot be composed. The status RPC carries the
    /// bounded diagnostic recorded at eviction.
    SimulationFailed,
}

/// Current ownership, independently of historical attempts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UserLocation {
    Queued,
    /// Drained for recomposition but not externally dispatched.
    Composing,
    AwaitingEvidence,
    Terminal {
        reason: TerminalReason,
        canonical: Option<L1BlockRef>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OwnedUser {
    pub tx: HeldTx,
    pub owner: u64,
    /// First attempt of this retained admission, including retries and replacements.
    /// Explicit readmission removes the old owner and starts a new sequence.
    pub first_attempt: u64,
    pub fifo_position: usize,
    pub location: UserLocation,
}

/// Submitted attempt retained for reconciliation and reorg history.
/// Pending lookups receive a detached clone before asynchronous evidence reads.
#[derive(Debug, Clone)]
pub struct AttemptRecord {
    pub id: AttemptId,
    pub sync_height: u64,
    pub parent: SealedHeader<alloy_consensus::Header>,
    pub txs: Vec<HeldTx>,
    pub manifest: SettlementManifest,
    pub post_batch: Bytes,
    /// A single source exceeded the Amsterdam planning reserve and needs native sizing.
    pub(crate) probe_only: bool,
    /// A composition-time unspent nonce proof shared by this attempt’s inbound users.
    pub(crate) inbound_unspent_at: Option<L1BlockRef>,
    /// Actual resolved target is retained even if observation later fails.
    pub dispatched_target: Option<(u64, u64)>,
    pub observation: SubmissionObservation,
    /// Full foreground source reads on an unchanged dispatch/scan share one L1-slot budget.
    dispatch_read: Option<(u64, tokio::time::Instant)>,
    /// The observation deadline released this attempt for recomposition.
    /// Its observer and manifest remain history; this is not evidence of failure.
    pub(crate) replacement_released: bool,
    /// Rechecking source ownership cannot make the same candidate
    /// a second failure sample for the automatic admission controller.
    capacity_failure_recorded: bool,
    /// Users already charged for this submission, retained across nonce rechecks.
    charged_users: BTreeSet<B256>,
    /// Sticky across reorgs. An observer belongs to one dispatch; canonical
    /// recovery can reopen the ledger without restarting the network task.
    observer_finished: tokio::sync::watch::Sender<bool>,
    pub(crate) partition: Option<SourcePartition>,
    /// Receipt-cost observation follows canonical ownership reconciliation.
    /// It has no authority over users and is retried on the existing tick.
    pub(crate) cost_recorded_at: Option<L1BlockRef>,
}

/// Disposition of every member at one canonical scan. Pending partitions
/// permit another Sync while awaiting attribution. Completed ones retain the
/// same evidence for queued retries and finality.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SourcePartition {
    pub(crate) at: L1BlockRef,
    pub(crate) outcomes: Vec<SourceOutcome>,
    pub(crate) pending: bool,
}

impl AttemptRecord {
    pub(crate) fn pending_partition(&self) -> Option<&SourcePartition> {
        self.partition
            .as_ref()
            .filter(|partition| partition.pending)
    }

    pub(crate) fn reconciled_at(&self) -> Option<L1BlockRef> {
        self.partition
            .as_ref()
            .filter(|partition| !partition.pending)
            .map(|p| p.at)
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct AttemptState {
    pub next_generation: u64,
    pub attempts: BTreeMap<u64, AttemptRecord>,
    pub users: BTreeMap<B256, OwnedUser>,
}

/// Conclusive outcome supplied by canonical source reconciliation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceOutcome {
    /// Complete effects validated against this attempt's exact canonical batch.
    /// Unlike source completion elsewhere, this also authenticates its references.
    Applied,
    /// Canonical nonce advanced, but its source occurrence is still unavailable.
    AwaitingSourceEvidence,
    /// First scan that proved this nonce advanced, or the next authenticated
    /// parent body when historical state could not identify the spending block.
    SourceMembershipSearch {
        block: L1BlockRef,
        unspent_at: Option<L1BlockRef>,
    },
    /// Membership at the pending audit anchor is known. Only the receipt is missing.
    AwaitingSourceReceipt,
    /// Source disposition without proof that this attempt supplied its effects.
    /// `Committed` here covers an outbound source found in another canonical batch.
    Terminal(TerminalReason),
    /// Canonical source nonce at the checked snapshot, not an optimistic
    /// receipt or pending nonce.
    Retryable { source_nonce: u64 },
}

impl SourceOutcome {
    pub(crate) fn awaits_source(self) -> bool {
        matches!(
            self,
            Self::AwaitingSourceEvidence
                | Self::SourceMembershipSearch { .. }
                | Self::AwaitingSourceReceipt
        )
    }
}

/// Terminal user whose ownership record was pruned after finality. Diagnostic
/// only: it never authorizes execution, admission or recovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinalizedUser {
    pub hash: B256,
    pub identity: (Address, Direction, u64),
    pub reason: TerminalReason,
    pub canonical: Option<L1BlockRef>,
    /// Bounded RPC history retained with the existing terminal observation.
    pub transaction_references: Option<(u64, TransactionReferences)>,
}

/// Nonce suffix that cannot progress after a retry budget is exhausted.
#[derive(Debug, Clone, Copy)]
pub struct NonceGap {
    pub sender: Address,
    pub direction: Direction,
    pub nonce: u64,
    pub hash: B256,
    pub attempts: u32,
    pub excluded_slots: u32,
}

impl From<&HeldTx> for NonceGap {
    fn from(tx: &HeldTx) -> Self {
        Self {
            sender: tx.sender,
            direction: tx.direction,
            nonce: tx.nonce,
            hash: tx.hash,
            attempts: tx.attempts,
            excluded_slots: tx.excluded_slots,
        }
    }
}

/// In-memory ownership of submitted users and unfinalized attempts.
/// Restart reconstructs canonical state; pending users may need resubmission.
#[derive(Debug, Default)]
pub struct OptimisticallyIncluded {
    pub(crate) observation_changed: tokio::sync::Notify,
    pub(crate) midpoint_rewind: tokio::sync::Notify,
    state: Mutex<AttemptState>,
}

impl OptimisticallyIncluded {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn read<T>(&self, f: impl FnOnce(&AttemptState) -> T) -> T {
        let state = self.state.lock().expect("optimistic ledger mutex poisoned");
        f(&state)
    }

    /// Publish a complete ownership decision or leave the original unchanged.
    /// No ledger lock is held across an await.
    pub(crate) fn update<T>(
        &self,
        f: impl FnOnce(&mut AttemptState) -> Result<T, String>,
    ) -> Result<T, String> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| "optimistic ledger mutex poisoned")?;
        let mut next = state.clone();
        let result = f(&mut next)?;
        *state = next;
        Ok(result)
    }

    /// Register a freshly prepared attempt before handing it to the submitter.
    pub fn begin(
        &self,
        sync_height: u64,
        post_batch_hash: B256,
        parent: SealedHeader<alloy_consensus::Header>,
        txs: Vec<HeldTx>,
        manifest: SettlementManifest,
        post_batch: Bytes,
    ) -> Result<AttemptId, String> {
        if manifest.sync_number != sync_height {
            return Err("attempt manifest does not cover its Sync height".into());
        }
        self.begin_at(
            parent,
            txs,
            manifest,
            post_batch_hash,
            post_batch,
            None,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn begin_at(
        &self,
        parent: SealedHeader<alloy_consensus::Header>,
        txs: Vec<HeldTx>,
        manifest: SettlementManifest,
        post_batch_hash: B256,
        post_batch: Bytes,
        inbound_unspent_at: Option<L1BlockRef>,
        probe_only: bool,
    ) -> Result<AttemptId, String> {
        if probe_only && txs.len() != 1 {
            return Err("native sizing probe requires exactly one source".into());
        }
        let sync_height = manifest.sync_number;
        if manifest.users.len() != txs.len() {
            return Err("attempt manifest does not cover its users and Sync height".into());
        }
        for (tx, user) in txs.iter().zip(&manifest.users) {
            if tx.hash != user.tx_hash
                || tx.sender != user.sender
                || tx.nonce != user.nonce
                || tx.attempts != user.attempts
                || (tx.direction == Direction::Inbound) != (user.source_rollup_id.0 == 0)
            {
                return Err("attempt signed-user identity differs from manifest".into());
            }
        }
        self.update(|state| {
            if state
                .attempts
                .values()
                .any(|attempt| needs_resolution(state, attempt))
            {
                return Err("another submitted attempt still owns unresolved users".into());
            }
            let generation = state.next_generation;
            state.next_generation = generation
                .checked_add(1)
                .ok_or("attempt generation exhausted")?;
            let id = AttemptId {
                generation,
                post_batch_hash,
            };
            for (fifo_position, tx) in txs.iter().cloned().enumerate() {
                let first_attempt = state
                    .users
                    .get(&tx.hash)
                    .filter(|user| {
                        matches!(
                            user.location,
                            UserLocation::Queued | UserLocation::Composing
                        )
                    })
                    .map_or(generation, |user| user.first_attempt);
                state.users.insert(
                    tx.hash,
                    OwnedUser {
                        tx,
                        owner: generation,
                        first_attempt,
                        fifo_position,
                        location: UserLocation::AwaitingEvidence,
                    },
                );
            }
            state.attempts.insert(
                generation,
                AttemptRecord {
                    id,
                    sync_height,
                    parent,
                    txs,
                    manifest,
                    post_batch,
                    inbound_unspent_at,
                    probe_only,
                    dispatched_target: None,
                    observation: SubmissionObservation::Prepared,
                    dispatch_read: None,
                    replacement_released: false,
                    capacity_failure_recorded: false,
                    charged_users: Default::default(),
                    observer_finished: tokio::sync::watch::channel(false).0,
                    partition: None,
                    cost_recorded_at: None,
                },
            );
            Ok(id)
        })
    }

    /// Lowest unresolved attempt, independently of the scheduling cursor.
    #[must_use]
    pub fn blocking_height(&self) -> Option<u64> {
        self.read(|state| state.blocking_attempt().map(|attempt| attempt.sync_height))
    }

    #[must_use]
    pub fn pending_attempt(&self) -> Option<AttemptRecord> {
        self.read(|state| {
            state
                .attempts
                .values()
                .find(|attempt| needs_resolution(state, attempt))
                .cloned()
        })
    }

    pub(crate) fn begin_dispatch_read(
        &self,
        id: AttemptId,
        observation: &SubmissionObservation,
        scan: u64,
        now: tokio::time::Instant,
        interval: std::time::Duration,
    ) -> bool {
        let mut state = self.state.lock().expect("optimistic ledger mutex poisoned");
        let Some(attempt) = state
            .attempts
            .get_mut(&id.generation)
            .filter(|a| a.id == id)
        else {
            return false;
        };
        if &attempt.observation != observation
            || attempt.dispatched_target.is_none()
            || attempt
                .dispatch_read
                .is_some_and(|(generation, next)| generation == scan && now < next)
        {
            return false;
        }
        attempt.dispatch_read = Some((scan, now + interval));
        true
    }

    pub(crate) fn observer_completion(
        &self,
        id: AttemptId,
    ) -> Option<tokio::sync::watch::Receiver<bool>> {
        self.read(|state| {
            state
                .attempts
                .get(&id.generation)
                .filter(|attempt| attempt.id == id)
                .map(|attempt| attempt.observer_finished.subscribe())
        })
    }

    /// One member per turn gets a historical lookup. A late winner can take the
    /// last awaiting member between rounds. Give the displaced attempt a final
    /// canonical reconciliation without a member lookup or a new Sync reservation.
    pub(crate) fn next_source_audit(
        &self,
        remaining: &mut std::collections::VecDeque<(AttemptId, Option<usize>)>,
    ) -> Option<(AttemptRecord, Option<usize>)> {
        self.read(|state| {
            let owns_member = |attempt: &AttemptRecord, index: usize| {
                state
                    .users
                    .get(&attempt.txs[index].hash)
                    .is_some_and(|user| {
                        user.owner == attempt.id.generation
                            && user.location == UserLocation::AwaitingEvidence
                    })
            };
            if remaining.is_empty() {
                for attempt in state
                    .attempts
                    .values()
                    .filter(|a| a.pending_partition().is_some())
                {
                    let mut owned = (0..attempt.txs.len())
                        .filter(|&i| owns_member(attempt, i))
                        .peekable();
                    if owned.peek().is_none() {
                        remaining.push_back((attempt.id, None));
                    } else {
                        remaining.extend(owned.map(|i| (attempt.id, Some(i))));
                    }
                }
            }
            while let Some((id, member)) = remaining.pop_front() {
                if let Some(attempt) = state.attempts.get(&id.generation)
                    && attempt.id == id
                    && attempt.pending_partition().is_some()
                    && match member {
                        Some(i) => owns_member(attempt, i),
                        None => !(0..attempt.txs.len()).any(|i| owns_member(attempt, i)),
                    }
                {
                    return Some((attempt.clone(), member));
                }
            }
            None
        })
    }

    /// Foreground recovery includes superseded submissions until their Sync is
    /// reconciled. The nonce monitor owns pending receipt/membership audits.
    pub(crate) fn reconciliation_attempts(&self) -> Vec<AttemptRecord> {
        self.read(|state| {
            state
                .attempts
                .values()
                // A late original can complete every source owned by a newer
                // attempt. Keep reconciling that attempt's submission history.
                .filter(|attempt| attempt.partition.is_none())
                .cloned()
                .collect()
        })
    }

    /// Caller holds the pool and engine reconciliation locks after validating
    /// the next-slot deadline and unchanged canonical parent. Keep signed bytes,
    /// reservations and history; a timeout never spends the user's retry budget.
    pub(crate) fn release_for_replacement(&self, id: AttemptId) -> Result<(), String> {
        self.update(|state| {
            let attempt = state
                .attempts
                .get_mut(&id.generation)
                .filter(|attempt| {
                    attempt.id == id
                        && attempt.partition.is_none()
                        && !attempt.replacement_released
                        && attempt.dispatched_target.is_some()
                        && matches!(
                            attempt.observation,
                            SubmissionObservation::Dispatched { .. }
                                | SubmissionObservation::Uncertain
                        )
                })
                .ok_or("attempt is not eligible for deadline replacement")?;
            attempt.replacement_released = true;
            for user in state
                .users
                .values_mut()
                .filter(|user| user.owner == id.generation)
            {
                if user.location == UserLocation::AwaitingEvidence {
                    user.location = UserLocation::Queued;
                }
            }
            Ok(())
        })
    }

    /// Same pending-attempt selection as recovery, without copying its payloads.
    pub(crate) fn pending_observation(&self) -> Option<SubmissionObservation> {
        self.read(|state| {
            state
                .attempts
                .values()
                .find(|attempt| needs_resolution(state, attempt))
                .map(|attempt| attempt.observation.clone())
        })
    }

    /// Count original signed users without cloning transaction payloads. This
    /// includes lookup-only calls and excludes generated system transactions.
    pub(crate) fn attempt_user_counts(&self, id: AttemptId) -> Option<[u64; 2]> {
        self.read(|state| {
            let attempt = state.attempts.get(&id.generation).filter(|a| a.id == id)?;
            let mut counts = [0; 2];
            for tx in &attempt.txs {
                counts[usize::from(tx.direction == Direction::Outbound)] += 1;
            }
            Some(counts)
        })
    }

    pub(crate) fn pending_cost(&self) -> Option<AttemptRecord> {
        self.read(|state| {
            state
                .attempts
                .values()
                .find(|attempt| {
                    attempt.reconciled_at().is_some() && attempt.cost_recorded_at.is_none()
                })
                .cloned()
        })
    }

    pub(crate) fn record_capacity_failure(&self, id: AttemptId) -> bool {
        let mut state = self.state.lock().expect("optimistic ledger mutex poisoned");
        state
            .attempts
            .get_mut(&id.generation)
            .filter(|attempt| attempt.id == id && attempt.reconciled_at().is_some())
            .is_some_and(|attempt| !std::mem::replace(&mut attempt.capacity_failure_recorded, true))
    }

    pub(crate) fn cost_recorded(&self, id: AttemptId) -> bool {
        self.read(|state| {
            state
                .attempts
                .get(&id.generation)
                .is_some_and(|attempt| attempt.id == id && attempt.cost_recorded_at.is_some())
        })
    }

    pub(crate) fn record_cost(&self, id: AttemptId, at: L1BlockRef) -> Result<(), String> {
        self.update(|state| {
            let attempt = state
                .attempts
                .get_mut(&id.generation)
                .filter(|attempt| attempt.id == id && attempt.reconciled_at().is_some())
                .ok_or("cost observation belongs to an unresolved or replaced attempt")?;
            attempt.cost_recorded_at = Some(at);
            Ok(())
        })
    }

    /// Replace the poster envelope before its first external dispatch. The
    /// caller must retain the proved calldata, nonce, sidecar, and signed users
    /// and validate the replacement's complete bundle before sending it.
    ///
    /// Ownership stays in this generation. Updating the hash makes callbacks
    /// for the superseded envelope harmless; a sent or reconciled attempt can
    /// never acquire a parallel replacement through this operation.
    pub(crate) fn replace_prepared_post_batch(
        &self,
        id: AttemptId,
        post_batch_hash: B256,
        post_batch: Bytes,
    ) -> Result<AttemptId, String> {
        self.update(|state| {
            let attempt = state
                .attempts
                .get_mut(&id.generation)
                .filter(|attempt| attempt.id == id)
                .ok_or("prepared attempt was superseded")?;
            if attempt.observation != SubmissionObservation::Prepared
                || attempt.dispatched_target.is_some()
                || attempt.reconciled_at().is_some()
            {
                return Err("only a never-dispatched prepared attempt may be repriced".into());
            }
            if post_batch_hash == id.post_batch_hash && post_batch != attempt.post_batch {
                return Err(
                    "replacement bytes changed without changing transaction identity".into(),
                );
            }
            attempt.id.post_batch_hash = post_batch_hash;
            attempt.post_batch = post_batch;
            for source in &mut attempt.manifest.users {
                if let Some(references) = &mut source.transaction_references {
                    references.post_batch.hash = post_batch_hash;
                    if source.source_rollup_id.0 != 0 {
                        references.l1.hash = post_batch_hash;
                    }
                }
            }
            Ok(attempt.id)
        })
    }

    /// A late callback can update only the exact attempt that created it.
    pub fn observe(
        &self,
        id: AttemptId,
        observation: SubmissionObservation,
    ) -> Result<bool, String> {
        self.update(|state| {
            let Some(attempt) = state
                .attempts
                .get_mut(&id.generation)
                .filter(|attempt| attempt.id == id && !*attempt.observer_finished.borrow())
            else {
                return Ok(false);
            };
            if matches!(observation, SubmissionObservation::PreflightRejected { .. })
                && (attempt.observation != SubmissionObservation::Prepared
                    || attempt.dispatched_target.is_some())
            {
                return Err(
                    "native preflight rejection requires a never-dispatched prepared attempt"
                        .into(),
                );
            }
            if let SubmissionObservation::PreflightRejected { source: Some(hash) } = observation
                && !attempt
                    .txs
                    .iter()
                    .any(|tx| tx.hash == hash && tx.direction == crate::Direction::Inbound)
            {
                return Err("native preflight source does not belong to this attempt".into());
            }
            if let SubmissionObservation::Dispatched { block, timestamp } = observation {
                if attempt.dispatched_target.is_some() {
                    return Err(
                        "attempt already dispatched; expired envelopes must never be resent".into(),
                    );
                }
                attempt.dispatched_target = Some((block, timestamp));
            }
            if attempt.observation != observation {
                attempt.dispatch_read = None;
                if attempt.dispatched_target.is_some() {
                    self.observation_changed.notify_one();
                }
            }
            attempt.observation = observation;
            Ok(true)
        })
    }

    /// Apply the user partition once, retaining the original record for
    /// reorg/finality but transferring only eligible users back to the queue.
    ///
    /// A retryable user is exhausted when its settlement attempts reach
    /// `attempt_limit` or its excluded slots reach
    /// [`MAX_EXCLUDED_SLOT_ATTEMPTS`]; `charge` selects which counter grows.
    pub fn resolve(
        &self,
        id: AttemptId,
        as_of: L1BlockRef,
        outcomes: &[SourceOutcome],
        charge: AttemptCharge,
        attempt_limit: u32,
    ) -> Result<Vec<NonceGap>, String> {
        self.update(|state| {
            let Some(attempt) = state
                .attempts
                .get_mut(&id.generation)
                .filter(|attempt| attempt.id == id && attempt.reconciled_at().is_none())
            else {
                return Ok(Vec::new());
            };
            if outcomes.len() != attempt.txs.len() {
                return Err("source outcomes do not cover the complete attempt".into());
            }
            if charge == AttemptCharge::Preflight
                && (attempt.txs.len() != 1
                    || !matches!(attempt.observation,
                        SubmissionObservation::PreflightRejected { source: Some(hash) }
                            if hash == attempt.txs[0].hash))
            {
                return Err("preflight penalty requires the exact singleton source failure".into());
            }
            let mut gaps = Vec::new();
            for (fifo_position, (tx, outcome)) in attempt.txs.iter().zip(outcomes).enumerate() {
                let Some(user) = state.users.get_mut(&tx.hash) else {
                    continue;
                };
                // Canonical effects select the winning attempt in either direction:
                // a reorg can replace a late original with its newer replacement.
                // Local eviction does not revoke an already-dispatched submission.
                // Only explicit readmission severs this source's retained history.
                // Repeated background audits must retain the first canonical
                // completion of a sibling while another receipt is unavailable.
                if *outcome == SourceOutcome::Applied
                    && user.owner == id.generation
                    && matches!(
                        user.location,
                        UserLocation::Terminal {
                            reason: TerminalReason::Committed,
                            canonical: Some(_)
                        }
                    )
                {
                    continue;
                }
                let applied = *outcome == SourceOutcome::Applied
                    && user.first_attempt <= id.generation
                    && !matches!(user.location, UserLocation::Terminal {
                        canonical: Some(block), ..
                    } if block.number > as_of.number);
                let current_owner = user.owner == id.generation
                    && (user.location == UserLocation::AwaitingEvidence
                        || (attempt.replacement_released
                            && attempt.pending_partition().is_none()
                            && matches!(
                                user.location,
                                UserLocation::Queued | UserLocation::Composing
                            )));
                if !current_owner && !applied {
                    continue;
                }
                if applied {
                    user.owner = id.generation;
                    user.fifo_position = fifo_position;
                }
                user.location = match outcome {
                    SourceOutcome::AwaitingSourceEvidence
                    | SourceOutcome::SourceMembershipSearch { .. }
                    | SourceOutcome::AwaitingSourceReceipt => UserLocation::AwaitingEvidence,
                    SourceOutcome::Applied => UserLocation::Terminal {
                        reason: TerminalReason::Committed,
                        canonical: Some(as_of),
                    },
                    SourceOutcome::Terminal(reason) => UserLocation::Terminal {
                        reason: *reason,
                        canonical: Some(as_of),
                    },
                    SourceOutcome::Retryable { source_nonce } => {
                        if *source_nonce > tx.nonce {
                            return Err("retry requested for a spent source nonce".into());
                        }
                        if charge != AttemptCharge::None && attempt.charged_users.insert(tx.hash) {
                            match charge {
                                AttemptCharge::None => {}
                                AttemptCharge::ExcludedSlot => {
                                    user.tx.excluded_slots =
                                        user.tx.excluded_slots.saturating_add(1);
                                }
                                AttemptCharge::Settlement | AttemptCharge::Preflight => {
                                    user.tx.attempts = user.tx.attempts.saturating_add(1);
                                }
                            }
                        }
                        if user.tx.attempts >= attempt_limit
                            || user.tx.excluded_slots >= MAX_EXCLUDED_SLOT_ATTEMPTS
                        {
                            gaps.push(NonceGap::from(&user.tx));
                            UserLocation::Terminal {
                                reason: TerminalReason::AttemptsExhausted,
                                canonical: None,
                            }
                        } else {
                            UserLocation::Queued
                        }
                    }
                };
            }
            // A source-included revert/completion is terminal but creates no
            // nonce gap. Only a still-reusable nonce exhausted above cascades.
            for user in state.users.values_mut() {
                if matches!(
                    user.location,
                    UserLocation::Queued | UserLocation::Composing
                ) && gaps.iter().any(|gap| {
                    user.tx.sender == gap.sender
                        && user.tx.direction == gap.direction
                        && user.tx.nonce > gap.nonce
                }) {
                    user.location = UserLocation::Terminal {
                        reason: TerminalReason::NonceGap,
                        canonical: None,
                    };
                }
            }
            let pending = attempt.txs.iter().any(|tx| {
                state.users.get(&tx.hash).is_some_and(|user| {
                    user.owner == id.generation && user.location == UserLocation::AwaitingEvidence
                })
            });
            attempt.partition = Some(SourcePartition {
                at: as_of,
                outcomes: outcomes.to_vec(),
                pending,
            });
            attempt.observer_finished.send_replace(true);
            Ok(gaps)
        })
    }

    /// Reorgs revoke canonical conclusions, including same-L2-height rewrites.
    /// Reopen the attempt whose validated effects established completion.
    /// Historical failures cannot reclaim users owned by a retry.
    pub fn invalidate_after_l1(&self, ancestor: u64) -> Result<(), String> {
        self.update(|state| {
            for user in state.users.values_mut() {
                if matches!(user.location, UserLocation::Terminal {
                    canonical: Some(block), ..
                } if block.number > ancestor)
                {
                    user.location = UserLocation::AwaitingEvidence;
                    if let Some(attempt) = state.attempts.get_mut(&user.owner) {
                        if attempt.reconciled_at().is_some() {
                            attempt.partition = None;
                        }
                        attempt.dispatch_read = None;
                        attempt.observation = SubmissionObservation::Uncertain;
                        attempt.replacement_released = false;
                    }
                }
            }
            for attempt in state.attempts.values_mut() {
                if attempt
                    .cost_recorded_at
                    .is_some_and(|block| block.number > ancestor)
                {
                    attempt.cost_recorded_at = None;
                }
                if attempt
                    .partition
                    .as_ref()
                    .is_some_and(|p| p.at.number > ancestor)
                {
                    // Ownerless history can become the canonical winner after a
                    // reorg. Recheck its evidence without returning its users to
                    // the scheduler; the current owner retains that authority.
                    attempt.partition = None;
                    attempt.dispatch_read = None;
                    attempt.observation = SubmissionObservation::Uncertain;
                    if attempt.txs.is_empty() {
                        attempt.replacement_released = false;
                    }
                }
            }
            Ok(())
        })
    }

    #[must_use]
    pub fn finalization_candidates(&self, finalized_l1: u64) -> Vec<(AttemptId, L1BlockRef)> {
        self.read(|state| {
            state
                .attempts
                .values()
                .filter_map(|attempt| {
                    let block = attempt
                        .reconciled_at()
                        .filter(|block| block.number <= finalized_l1)?;
                    can_forget_attempt(state, attempt).then_some((attempt.id, block))
                })
                .collect()
        })
    }

    /// Called only after a conclusive canonical finality audit. Errors or a
    /// reorg retain the record. No held-pool reservation is released here.
    ///
    /// Returns the terminal users whose ownership records were pruned, so the
    /// held pool can keep their outcome in its bounded diagnostic history.
    /// An ineligible attempt prunes nothing and returns an empty list.
    pub fn forget_finalized(
        &self,
        id: AttemptId,
        audited: L1BlockRef,
    ) -> Result<Vec<FinalizedUser>, String> {
        self.update(|state| {
            let eligible = state.attempts.get(&id.generation).is_some_and(|attempt| {
                attempt.id == id
                    && attempt.reconciled_at() == Some(audited)
                    && can_forget_attempt(state, attempt)
            });
            if !eligible {
                return Ok(Vec::new());
            }
            let attempt = state
                .attempts
                .remove(&id.generation)
                .expect("eligibility checked the exact retained attempt");
            let mut released = Vec::new();
            state.users.retain(|hash, user| {
                if user.owner != id.generation {
                    return true;
                }
                if let UserLocation::Terminal { reason, canonical } = user.location {
                    released.push(FinalizedUser {
                        hash: *hash,
                        identity: (user.tx.sender, user.tx.direction, user.tx.nonce),
                        reason,
                        canonical,
                        transaction_references: attempt
                            .manifest
                            .users
                            .iter()
                            .find(|source| source.tx_hash == *hash)
                            .and_then(|source| source.transaction_references.clone())
                            .map(|references| (id.generation, references)),
                    });
                }
                false
            });
            Ok(released)
        })
    }
}

// Selection and pruning use the same predicate under the ledger lock. A
// finalized source receipt does not resolve an earlier attempt's missing effect
// evidence; retain the owner until that history can correct its disposition.
fn can_forget_attempt(state: &AttemptState, attempt: &AttemptRecord) -> bool {
    state
        .users
        .values()
        .filter(|user| user.owner == attempt.id.generation)
        .all(|user| {
            matches!(user.location, UserLocation::Terminal { .. })
                && !state
                    .attempts
                    .range(user.first_attempt..)
                    .any(|(_, other)| {
                        other.id != attempt.id
                            && other.reconciled_at().is_none()
                            && other.txs.iter().any(|tx| tx.hash == user.tx.hash)
                    })
        })
}

impl AttemptState {
    pub(crate) fn blocking_attempt(&self) -> Option<&AttemptRecord> {
        self.attempts
            .values()
            .filter(|attempt| needs_resolution(self, attempt))
            .min_by_key(|attempt| attempt.sync_height)
    }
}

/// An attempt still owning unresolved users, which holds back composition.
fn needs_resolution(state: &AttemptState, attempt: &AttemptRecord) -> bool {
    !attempt.replacement_released
        && attempt.partition.is_none()
        && (attempt.txs.is_empty()
            || state.users.values().any(|user| {
                user.owner == attempt.id.generation
                    && user.location == UserLocation::AwaitingEvidence
            }))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::HeldPool;
    use alloy_consensus::transaction::SignerRecoverable;
    use alloy_consensus::{SignableTransaction, Transaction, TxEip1559, TxEnvelope};
    use alloy_eips::Encodable2718;
    use alloy_network::TxSignerSync;
    use alloy_primitives::{TxKind, U256};
    use alloy_signer_local::PrivateKeySigner;
    use eez_protocol::blob_semantics::SemanticTransaction;
    use eez_protocol::settlement_manifest::{ManifestInput, ProposedUser};
    use eez_protocol::{CallMode, ExecutedAction, ExecutionOutcome, RollupId};
    use std::sync::{Arc, Barrier};

    fn tx(tag: u8, nonce: u64) -> HeldTx {
        tx_with_fees(tag, nonce, 100, 10)
    }

    fn tx_with_fees(tag: u8, nonce: u64, max_fee: u128, priority_fee: u128) -> HeldTx {
        let signer: PrivateKeySigner = B256::with_last_byte(tag).to_string().parse().unwrap();
        let mut unsigned = TxEip1559 {
            chain_id: 31337,
            nonce,
            gas_limit: 1_000_000,
            max_fee_per_gas: max_fee,
            max_priority_fee_per_gas: priority_fee,
            to: TxKind::Call(Address::repeat_byte(4)),
            ..Default::default()
        };
        let signature = signer.sign_transaction_sync(&mut unsigned).unwrap();
        let signed = TxEnvelope::from(unsigned.into_signed(signature));
        HeldTx {
            raw_tx: Bytes::from(signed.encoded_2718()),
            hash: *signed.tx_hash(),
            attempts: 0,
            excluded_slots: 0,
            sender: signed.recover_signer().unwrap(),
            nonce: signed.nonce(),
            direction: Direction::Inbound,
            max_fee_per_gas: max_fee,
            priority_fee_per_gas: priority_fee,
        }
    }

    fn manifest(txs: &[HeldTx]) -> SettlementManifest {
        let semantics = txs
            .iter()
            .map(|tx| SemanticTransaction {
                operations_version: Default::default(),
                origin_chain: RollupId(0),
                tx_data: tx.raw_tx.clone(),
                actions: vec![ExecutedAction {
                    parent_index: None,
                    call_mode: CallMode::Mutable,
                    target_address: Address::repeat_byte(5),
                    target_rollup_id: RollupId(1),
                    source_rollup_id: RollupId(0),
                    source_address: tx.sender,
                    data: Bytes::new(),
                    value: U256::ZERO,
                    outcome: ExecutionOutcome::Resolved {
                        return_data: vec![],
                        gas_used: 1,
                        success: true,
                    },
                    revert_spans: vec![],
                }],
            })
            .collect::<Vec<_>>();
        let positions = (0..txs.len()).collect::<Vec<_>>();
        let hashes = positions
            .iter()
            .map(|i| B256::with_last_byte(u8::try_from(i + 1).unwrap()))
            .collect::<Vec<_>>();
        SettlementManifest::build(ManifestInput {
            rollup_id: 1,
            sync_number: 10,
            sync_hash: hashes.last().copied().unwrap_or_default(),
            users: txs
                .iter()
                .map(|tx| ProposedUser {
                    raw: &tx.raw_tx,
                    source: RollupId(0),
                    attempts: tx.attempts,
                })
                .collect(),
            semantics: &semantics,
            outbound_groups: &[],
            outbound_hosts: &[],
            checkpoint_positions: &positions,
            checkpoint_hashes: &hashes,
        })
        .unwrap()
    }

    fn begin(ledger: &OptimisticallyIncluded, txs: Vec<HeldTx>, tag: u8) -> AttemptId {
        begin_with_probe(ledger, txs, tag, false)
    }

    fn begin_with_probe(
        ledger: &OptimisticallyIncluded,
        txs: Vec<HeldTx>,
        tag: u8,
        probe: bool,
    ) -> AttemptId {
        use eez_protocol::settlement_manifest::ChainTransaction;
        let mut manifest = manifest(&txs);
        let references = (0..txs.len())
            .map(|index| ChainTransaction {
                chain_id: 31338,
                hash: alloy_primitives::keccak256([tag, u8::try_from(index).unwrap()]),
            })
            .collect::<Vec<_>>();
        manifest
            .attach_transaction_references(
                ChainTransaction {
                    chain_id: 31337,
                    hash: B256::repeat_byte(tag),
                },
                &references,
            )
            .unwrap();
        let parent = SealedHeader::seal_slow(alloy_consensus::Header {
            number: 9,
            ..Default::default()
        });
        ledger
            .begin_at(
                parent,
                txs,
                manifest,
                B256::repeat_byte(tag),
                Bytes::new(),
                None,
                probe,
            )
            .unwrap()
    }

    #[test]
    fn compose_error_cannot_requeue_users_awaiting_canonical_evidence() {
        let (ledger, pool, txs, _) = setup();
        pool.requeue_composing(txs.clone());
        assert!(pool.is_empty());
        assert!(txs.iter().all(|tx| pool.owns(tx.hash)));
        ledger.read(|state| {
            assert!(
                state
                    .users
                    .values()
                    .all(|user| user.location == UserLocation::AwaitingEvidence)
            );
        });
    }

    pub(crate) fn setup() -> (
        Arc<OptimisticallyIncluded>,
        Arc<HeldPool>,
        Vec<HeldTx>,
        AttemptId,
    ) {
        let ledger = Arc::new(OptimisticallyIncluded::new());
        let pool = Arc::new(HeldPool::new(Arc::clone(&ledger)));
        let txs = (1..=3).map(|tag| tx(tag, 0)).collect::<Vec<_>>();
        for tx in &txs {
            pool.push_contiguous(tx.clone(), 0).unwrap();
        }
        let id = begin(&ledger, pool.pop_all(), 10);
        (ledger, pool, txs, id)
    }

    fn block(number: u64) -> L1BlockRef {
        L1BlockRef {
            number,
            hash: B256::with_last_byte(u8::try_from(number).unwrap()),
        }
    }

    #[test]
    fn canonical_fifo_prefix_progress_reopens_the_remaining_queue() {
        let ledger = Arc::new(OptimisticallyIncluded::new());
        let pool = HeldPool::new(Arc::clone(&ledger));
        let txs = (1..=4).map(|tag| tx(tag, 0)).collect::<Vec<_>>();
        for tx in &txs {
            pool.push_contiguous(tx.clone(), 0).unwrap();
        }
        pool.retry_fifo_prefix(&txs, 3);
        let id = begin(&ledger, pool.pop_n(2), 10);
        let remaining_prefix = vec![txs[2].clone()];
        assert_eq!(pool.candidates(), remaining_prefix);
        ledger
            .observe(id, SubmissionObservation::Included { block: block(100) })
            .unwrap();
        assert_eq!(
            pool.candidates(),
            remaining_prefix,
            "receipt does not establish progress"
        );
        let outcomes = [
            SourceOutcome::Terminal(TerminalReason::Committed),
            SourceOutcome::Retryable { source_nonce: 0 },
        ];
        assert!(
            pool.resolve_attempt(id, block(100), &outcomes, AttemptCharge::None, 3, || false)
                .is_err()
        );
        assert_eq!(pool.candidates(), remaining_prefix);
        pool.resolve_attempt(id, block(100), &outcomes, AttemptCharge::None, 3, || true)
            .unwrap();
        assert_eq!(
            pool.candidates(),
            txs[1..],
            "canonical progress must not strand the retry prefix tail"
        );
        assert!(pool.candidates().iter().all(|tx| tx.attempts == 0));

        pool.invalidate_after_l1(99).unwrap();
        assert_eq!(ledger.pending_attempt().unwrap().id, id);
        assert!(pool.owns(txs[0].hash));
        pool.resolve_attempt(
            id,
            block(101),
            &[SourceOutcome::Retryable { source_nonce: 0 }; 2],
            AttemptCharge::None,
            3,
            || true,
        )
        .unwrap();
        assert_eq!(
            pool.candidates(),
            txs,
            "reorg recovery retains the original source order"
        );
    }

    #[test]
    fn partial_consumption_without_fifo_head_progress_keeps_the_boundary() {
        let ledger = Arc::new(OptimisticallyIncluded::new());
        let pool = HeldPool::new(Arc::clone(&ledger));
        let txs = (1..=4).map(|tag| tx(tag, 0)).collect::<Vec<_>>();
        for tx in &txs {
            pool.push_contiguous(tx.clone(), 0).unwrap();
        }
        pool.retry_fifo_prefix(&txs, 3);
        let id = begin(&ledger, pool.pop_n(2), 10);
        pool.resolve_attempt(
            id,
            block(100),
            &[
                SourceOutcome::Retryable { source_nonce: 0 },
                SourceOutcome::Terminal(TerminalReason::Committed),
            ],
            AttemptCharge::None,
            3,
            || true,
        )
        .unwrap();
        assert_eq!(pool.candidates(), vec![txs[0].clone(), txs[2].clone()]);
        assert_eq!(pool.len(), 3);
    }

    #[test]
    fn canonical_replacement_of_fifo_head_reopens_the_remaining_queue() {
        let ledger = Arc::new(OptimisticallyIncluded::new());
        let pool = HeldPool::new(Arc::clone(&ledger));
        let txs = (1..=4).map(|tag| tx(tag, 0)).collect::<Vec<_>>();
        for tx in &txs {
            pool.push_contiguous(tx.clone(), 0).unwrap();
        }
        pool.retry_fifo_prefix(&txs, 3);
        let replacement = tx_with_fees(1, 0, 200, 20);
        pool.push_contiguous(replacement.clone(), 0).unwrap();
        assert_eq!(pool.candidates()[0], replacement);
        let id = begin(&ledger, pool.pop_n(1), 10);
        assert_eq!(pool.candidates(), txs[1..3]);
        pool.resolve_attempt(
            id,
            block(100),
            &[SourceOutcome::Terminal(TerminalReason::Committed)],
            AttemptCharge::None,
            3,
            || true,
        )
        .unwrap();
        assert_eq!(pool.candidates(), txs[1..]);
        assert!(!pool.owns(txs[0].hash));
        assert!(!pool.owns(replacement.hash));
    }

    #[test]
    fn deadline_replacement_ignores_source_completion_without_its_own_effect_evidence() {
        let (ledger, pool, txs, original) = setup();
        let original_refs = pool.transaction_status(txs[0].hash).unwrap()["transactions"].clone();
        assert!(pool.release_for_replacement(original).is_err());
        ledger
            .observe(
                original,
                SubmissionObservation::Dispatched {
                    block: 100,
                    timestamp: 1000,
                },
            )
            .unwrap();
        pool.release_for_replacement(original).unwrap();
        assert!(pool.release_for_replacement(original).is_err());
        assert_eq!(ledger.blocking_height(), None);
        assert_eq!(ledger.reconciliation_attempts().len(), 1);
        let recovered = pool.pop_all();
        assert_eq!(recovered, txs);
        let replacement = begin(&ledger, recovered, 11);
        let replacement_refs =
            pool.transaction_status(txs[0].hash).unwrap()["transactions"].clone();
        assert_eq!(
            replacement_refs["postBatch"]["hash"],
            serde_json::json!(replacement.post_batch_hash)
        );
        assert_eq!(replacement_refs["basis"], "attempt");
        assert_ne!(replacement_refs, original_refs);
        ledger
            .observe(
                original,
                SubmissionObservation::Included { block: block(100) },
            )
            .unwrap();
        pool.resolve_attempt(
            original,
            block(100),
            &[SourceOutcome::Terminal(TerminalReason::Committed); 3],
            AttemptCharge::None,
            3,
            || true,
        )
        .unwrap();
        assert_eq!(ledger.pending_attempt().unwrap().id, replacement);
        assert_eq!(
            pool.transaction_status(txs[0].hash).unwrap()["transactions"],
            replacement_refs
        );
        assert!(pool.is_empty());
        assert!(txs.iter().all(|tx| pool.owns(tx.hash)));
        ledger.read(|state| {
            assert!(
                state
                    .users
                    .values()
                    .all(|user| user.owner == replacement.generation
                        && user.location == UserLocation::AwaitingEvidence
                        && user.tx.attempts == 0)
            )
        });
        pool.resolve_attempt(
            replacement,
            block(100),
            &[SourceOutcome::Terminal(TerminalReason::Committed); 3],
            AttemptCharge::None,
            3,
            || true,
        )
        .unwrap();
        assert_eq!(ledger.blocking_height(), None);
        pool.invalidate_after_l1(99).unwrap();
        assert_eq!(ledger.pending_attempt().unwrap().id, replacement);
        assert!(txs.iter().all(|tx| pool.owns(tx.hash)));
    }

    #[test]
    fn retained_replacement_wins_after_original_is_orphaned() {
        for replacement_first in [false, true] {
            let (ledger, pool, txs, original) = setup();
            ledger
                .observe(
                    original,
                    SubmissionObservation::Dispatched {
                        block: 100,
                        timestamp: 1000,
                    },
                )
                .unwrap();
            pool.release_for_replacement(original).unwrap();
            let replacement = begin(&ledger, pool.pop_all(), 11);
            ledger
                .observe(
                    replacement,
                    SubmissionObservation::Dispatched {
                        block: 100,
                        timestamp: 1005,
                    },
                )
                .unwrap();
            pool.resolve_attempt(
                original,
                block(100),
                &[SourceOutcome::Applied; 3],
                AttemptCharge::None,
                3,
                || true,
            )
            .unwrap();
            pool.resolve_attempt(
                replacement,
                block(100),
                &[SourceOutcome::Terminal(TerminalReason::SourceCompletedWithMissingEffects); 3],
                AttemptCharge::None,
                3,
                || true,
            )
            .unwrap();
            pool.invalidate_after_l1(99).unwrap();
            assert_eq!(ledger.reconciliation_attempts().len(), 2);
            let resolve_original = || {
                pool.resolve_attempt(
                    original,
                    block(101),
                    &[SourceOutcome::Terminal(TerminalReason::SourceCompletedWithMissingEffects);
                        3],
                    AttemptCharge::None,
                    3,
                    || true,
                )
                .unwrap();
            };
            if !replacement_first {
                resolve_original();
            }
            // On the alternate branch the newer, retained bundle wins instead.
            pool.resolve_attempt(
                replacement,
                block(101),
                &[SourceOutcome::Applied; 3],
                AttemptCharge::None,
                3,
                || true,
            )
            .unwrap();
            if replacement_first {
                resolve_original();
            }
            let status = pool.transaction_status(txs[0].hash).unwrap();
            assert_eq!(status["ownership"]["reason"], "Committed");
            assert_eq!(
                status["transactions"]["postBatch"]["hash"],
                serde_json::json!(replacement.post_batch_hash)
            );
        }
    }

    #[test]
    fn retained_failed_predispatch_replacement_keeps_original_sequence() {
        let (ledger, pool, txs, original) = setup();
        ledger
            .observe(
                original,
                SubmissionObservation::Dispatched {
                    block: 100,
                    timestamp: 1000,
                },
            )
            .unwrap();
        pool.release_for_replacement(original).unwrap();
        let replacement = begin(&ledger, pool.pop_all(), 11);
        ledger
            .observe(
                replacement,
                SubmissionObservation::Excluded {
                    block: 100,
                    chargeable_hash: None,
                },
            )
            .unwrap();
        pool.resolve_attempt(
            replacement,
            block(99),
            &[SourceOutcome::Retryable { source_nonce: 0 }; 3],
            AttemptCharge::None,
            3,
            || true,
        )
        .unwrap();
        let next = begin(&ledger, pool.pop_all(), 12);
        pool.resolve_attempt(
            original,
            block(100),
            &[SourceOutcome::Applied; 3],
            AttemptCharge::None,
            3,
            || true,
        )
        .unwrap();
        pool.resolve_attempt(
            next,
            block(100),
            &[SourceOutcome::Terminal(TerminalReason::SourceCompletedWithMissingEffects); 3],
            AttemptCharge::None,
            3,
            || true,
        )
        .unwrap();
        assert_eq!(
            pool.transaction_status(txs[0].hash).unwrap()["ownership"]["reason"],
            "Committed"
        );
    }

    #[test]
    fn retained_local_eviction_does_not_mask_original_application() {
        let (ledger, pool, txs, original) = setup();
        ledger
            .observe(
                original,
                SubmissionObservation::Dispatched {
                    block: 100,
                    timestamp: 1000,
                },
            )
            .unwrap();
        pool.release_for_replacement(original).unwrap();
        assert!(
            !pool
                .evict_chain_at_or_above(txs[0].sender, txs[0].direction, txs[0].nonce)
                .is_empty()
        );
        pool.resolve_attempt(
            original,
            block(100),
            &[SourceOutcome::Applied; 3],
            AttemptCharge::None,
            3,
            || true,
        )
        .unwrap();
        assert_eq!(
            pool.transaction_status(txs[0].hash).unwrap()["ownership"]["reason"],
            "Committed"
        );
    }

    #[test]
    fn retained_finality_before_original_evidence() {
        let (ledger, pool, txs, original) = setup();
        ledger
            .observe(
                original,
                SubmissionObservation::Dispatched {
                    block: 100,
                    timestamp: 1000,
                },
            )
            .unwrap();
        pool.release_for_replacement(original).unwrap();
        let replacement = begin(&ledger, pool.pop_all(), 11);
        ledger
            .observe(
                replacement,
                SubmissionObservation::Dispatched {
                    block: 100,
                    timestamp: 1005,
                },
            )
            .unwrap();
        ledger
            .observe(
                replacement,
                SubmissionObservation::Excluded {
                    block: 100,
                    chargeable_hash: None,
                },
            )
            .unwrap();
        pool.resolve_attempt(
            replacement,
            block(100),
            &[SourceOutcome::Terminal(TerminalReason::SourceCompletedWithMissingEffects); 3],
            AttemptCharge::None,
            3,
            || true,
        )
        .unwrap();
        ledger.record_cost(replacement, block(100)).unwrap();
        assert!(
            !ledger
                .finalization_candidates(100)
                .iter()
                .any(|(id, _)| *id == replacement)
        );
        // A caller holding a previously selected candidate cannot bypass the
        // same history check at mutation time.
        assert!(
            ledger
                .forget_finalized(replacement, block(100))
                .unwrap()
                .is_empty()
        );
        // Original lookup remains unavailable while the newer source receipt
        // and reconciliation snapshot have passed their finality audit.
        for (id, at) in ledger.finalization_candidates(100) {
            if ledger.cost_recorded(id) {
                pool.forget_finalized(id, at).unwrap();
            }
        }
        // Exact original effect evidence is now available on the same chain.
        pool.resolve_attempt(
            original,
            block(101),
            &[SourceOutcome::Applied; 3],
            AttemptCharge::None,
            3,
            || true,
        )
        .unwrap();
        let status = pool.transaction_status(txs[0].hash).unwrap();
        assert_eq!(status["ownership"]["reason"], "Committed");
        assert_eq!(
            status["transactions"]["postBatch"]["hash"],
            serde_json::json!(original.post_batch_hash)
        );
    }

    #[test]
    fn retained_reorg_reopens_resolved_ownerless_original() {
        let (ledger, pool, _, original) = setup();
        ledger
            .observe(
                original,
                SubmissionObservation::Dispatched {
                    block: 100,
                    timestamp: 1000,
                },
            )
            .unwrap();
        pool.release_for_replacement(original).unwrap();
        let replacement = begin(&ledger, pool.pop_all(), 11);
        ledger
            .observe(
                replacement,
                SubmissionObservation::Dispatched {
                    block: 100,
                    timestamp: 1005,
                },
            )
            .unwrap();
        ledger
            .observe(
                original,
                SubmissionObservation::Excluded {
                    block: 100,
                    chargeable_hash: None,
                },
            )
            .unwrap();
        pool.resolve_attempt(
            original,
            block(100),
            &[SourceOutcome::Retryable { source_nonce: 0 }; 3],
            AttemptCharge::None,
            3,
            || true,
        )
        .unwrap();
        pool.invalidate_after_l1(99).unwrap();
        // The alternate canonical block 100 may include the original, so its
        // old exclusion must not suppress a fresh source/effect lookup.
        assert!(
            ledger
                .reconciliation_attempts()
                .iter()
                .any(|a| a.id == original)
        );
    }

    proptest::proptest! {
        #![proptest_config(proptest::test_runner::Config::with_cases(192))]

        #[test]
        fn recovery_model_retained_generations(
            // One original plus up to four deadline replacements. Priorities order
            // the canonical callbacks independently of submission order.
            priorities in proptest::collection::vec(proptest::num::u16::ANY, 1..=5),
            pick in 0usize..5, prefix in 0usize..=3, charge in 0u8..3, release in proptest::bool::ANY,
        ) {
            let (ledger, pool, users, original) = setup();
            let mut ids = vec![original];
            for index in 0..priorities.len() {
                let active = ids[index];
                ledger.observe(active, SubmissionObservation::Dispatched {
                    block: 100, timestamp: 1000 + 5 * index as u64,
                }).unwrap();
                if index + 1 < priorities.len() {
                    pool.release_for_replacement(active).unwrap();
                    ids.push(begin(&ledger, pool.pop_all(), 11 + index as u8));
                }
            }
            let active = ids.len() - 1;
            // A callback can arrive after the deadline but before recomposition starts.
            let released = release && ids.len() < 5;
            if released {
                pool.release_for_replacement(ids[active]).unwrap();
            }
            let winner = pick % ids.len();
            let mut callbacks: Vec<_> = (0..ids.len()).collect();
            callbacks.sort_by_key(|&i| priorities[i]);
            let fee = [AttemptCharge::None, AttemptCharge::Settlement, AttemptCharge::ExcludedSlot][usize::from(charge)];
            let mut won = false;
            let mut active_resolved = false;
            let mut charged_prefix = false;
            for index in callbacks {
                let mut outcomes = [SourceOutcome::Retryable { source_nonce: 0 }; 3];
                if index == winner {
                    outcomes[..prefix].fill(SourceOutcome::Applied);
                    won = true;
                }
                if index == active {
                    active_resolved = true;
                    charged_prefix = !won;
                }
                // Repeated canonical evidence must not increment either retry counter twice.
                for _ in 0..2 {
                    pool.resolve_attempt(ids[index], block(100), &outcomes, fee, 3, || true).unwrap();
                    for (position, source) in users.iter().enumerate() {
                        let committed = won && position < prefix;
                        let charged = if position < prefix { charged_prefix } else { active_resolved };
                        let user = ledger.read(|state| state.users[&source.hash].clone());
                        proptest::prop_assert_eq!(pool.owns(source.hash), !committed);
                        proptest::prop_assert_eq!(user.owner, ids[if committed { winner } else { active }].generation);
                        let location = if committed {
                            UserLocation::Terminal { reason: TerminalReason::Committed, canonical: Some(block(100)) }
                        } else if active_resolved || released { UserLocation::Queued } else { UserLocation::AwaitingEvidence };
                        proptest::prop_assert_eq!(user.location, location);
                        proptest::prop_assert_eq!(user.tx.attempts, u32::from(charged && charge == 1));
                        proptest::prop_assert_eq!(user.tx.excluded_slots, u32::from(charged && charge == 2));
                    }
                }
            }
            let remaining: Vec<_> = pool.pop_all().into_iter()
                .map(|tx| (tx.hash, tx.attempts, tx.excluded_slots)).collect();
            let suffix: Vec<_> = users[prefix..].iter()
                .map(|tx| (tx.hash, u32::from(charge == 1), u32::from(charge == 2))).collect();
            proptest::prop_assert_eq!(remaining, suffix);
        }
    }

    #[test]
    fn late_original_commit_reports_settled_references_after_replacement() {
        for replacement_first in [false, true] {
            let (ledger, pool, txs, original) = setup();
            let original_refs =
                pool.transaction_status(txs[0].hash).unwrap()["transactions"].clone();
            ledger
                .observe(
                    original,
                    SubmissionObservation::Dispatched {
                        block: 100,
                        timestamp: 1000,
                    },
                )
                .unwrap();
            pool.release_for_replacement(original).unwrap();
            let replacement = begin(&ledger, pool.pop_all(), 11);
            let resolve_replacement = || {
                pool.resolve_attempt(
                    replacement,
                    block(100),
                    &[SourceOutcome::Terminal(TerminalReason::SourceCompletedWithMissingEffects);
                        3],
                    AttemptCharge::None,
                    3,
                    || true,
                )
                .unwrap()
            };
            if replacement_first {
                resolve_replacement();
            }
            pool.resolve_attempt(
                original,
                block(100),
                &[SourceOutcome::Applied; 3],
                AttemptCharge::None,
                3,
                || true,
            )
            .unwrap();
            if !replacement_first {
                resolve_replacement();
            }
            for tx in &txs {
                let status = pool.transaction_status(tx.hash).unwrap();
                assert_eq!(status["ownership"]["reason"], "Committed");
                assert!(!pool.owns(tx.hash));
            }
            assert_eq!(
                pool.transaction_status(txs[0].hash).unwrap()["transactions"],
                original_refs
            );
            pool.forget_finalized(replacement, block(100)).unwrap();
            pool.forget_finalized(original, block(100)).unwrap();
            let status = pool.transaction_status(txs[0].hash).unwrap();
            assert_eq!(status["ownership"]["reason"], "Committed");
            assert_eq!(status["transactions"], original_refs);
        }
    }

    #[test]
    fn late_original_releases_pending_replacement_history_for_finality() {
        let (ledger, pool, users, original) = setup();
        let original_refs = pool.transaction_status(users[0].hash).unwrap()["transactions"].clone();
        ledger
            .observe(
                original,
                SubmissionObservation::Dispatched {
                    block: 100,
                    timestamp: 1000,
                },
            )
            .unwrap();
        pool.release_for_replacement(original).unwrap();
        let replacement = begin(&ledger, pool.pop_all(), 11);
        ledger
            .observe(
                replacement,
                SubmissionObservation::Dispatched {
                    block: 101,
                    timestamp: 1012,
                },
            )
            .unwrap();
        pool.resolve_attempt(
            replacement,
            block(101),
            &[SourceOutcome::AwaitingSourceEvidence; 3],
            AttemptCharge::None,
            3,
            || true,
        )
        .unwrap();
        let mut round = Default::default();
        assert_eq!(
            ledger.next_source_audit(&mut round).unwrap().0.id,
            replacement
        );

        pool.resolve_attempt(
            original,
            block(102),
            &[SourceOutcome::Applied; 3],
            AttemptCharge::None,
            3,
            || true,
        )
        .unwrap();
        assert_eq!(ledger.blocking_height(), None);
        assert!(ledger.finalization_candidates(102).is_empty());
        // The old round still contains member lookups that no longer belong to the replacement.
        let audit = ledger
            .next_source_audit(&mut round)
            .or_else(|| ledger.next_source_audit(&mut round))
            .expect("displaced replacement must receive a closing audit");
        assert_eq!((audit.0.id, audit.1), (replacement, None));
        let completed = SourceOutcome::Terminal(TerminalReason::SourceCompletedWithMissingEffects);
        pool.resolve_attempt(
            replacement,
            block(103),
            &[completed; 3],
            AttemptCharge::None,
            3,
            || true,
        )
        .unwrap();
        assert_eq!(ledger.finalization_candidates(101), vec![]);
        assert_eq!(
            ledger.finalization_candidates(103),
            vec![(original, block(102)), (replacement, block(103))]
        );
        pool.forget_finalized(replacement, block(103)).unwrap();
        pool.forget_finalized(original, block(102)).unwrap();
        ledger.read(|state| assert!(state.attempts.is_empty() && state.users.is_empty()));
        let status = pool.transaction_status(users[0].hash).unwrap();
        assert_eq!(status["ownership"]["reason"], "Committed");
        assert_eq!(status["transactions"], original_refs);
    }

    #[test]
    fn late_original_partial_application_retains_replacement_suffix_and_reopens_on_reorg() {
        let (ledger, pool, txs, original) = setup();
        let mut active = original;
        for tag in 11..=14 {
            ledger
                .observe(
                    active,
                    SubmissionObservation::Dispatched {
                        block: 100,
                        timestamp: 1000 + 5 * u64::from(tag - 11),
                    },
                )
                .unwrap();
            pool.release_for_replacement(active).unwrap();
            active = begin(&ledger, pool.pop_all(), tag);
        }
        ledger
            .observe(
                active,
                SubmissionObservation::Dispatched {
                    block: 100,
                    timestamp: 1020,
                },
            )
            .unwrap();
        pool.resolve_attempt(
            original,
            block(100),
            &[
                SourceOutcome::Applied,
                SourceOutcome::Retryable { source_nonce: 0 },
                SourceOutcome::Terminal(TerminalReason::SourceCompletedWithMissingEffects),
            ],
            AttemptCharge::Settlement,
            3,
            || true,
        )
        .unwrap();
        assert!(!pool.owns(txs[0].hash));
        assert!(pool.owns(txs[1].hash));
        assert!(pool.owns(txs[2].hash));
        ledger.read(|state| {
            assert_eq!(state.users[&txs[0].hash].owner, original.generation);
            for tx in &txs[1..] {
                assert_eq!(state.users[&tx.hash].owner, active.generation);
                assert_eq!(state.users[&tx.hash].tx.attempts, 0);
            }
        });
        pool.invalidate_after_l1(99).unwrap();
        assert!(txs.iter().all(|tx| pool.owns(tx.hash)));
        assert_eq!(ledger.pending_attempt().unwrap().id, original);
        pool.resolve_attempt(
            original,
            block(101),
            &[SourceOutcome::Applied; 3],
            AttemptCharge::None,
            3,
            || true,
        )
        .unwrap();
        assert!(txs.iter().all(|tx| !pool.owns(tx.hash)));
        // Even without owners, dispatched history must remain reconcilable
        // if its receipt lookup failed during the original recovery pass.
        assert!(
            ledger
                .reconciliation_attempts()
                .iter()
                .any(|a| a.id == active)
        );
    }

    #[test]
    fn late_original_application_cannot_capture_explicit_readmission() {
        let (ledger, pool, txs, original) = setup();
        ledger
            .observe(
                original,
                SubmissionObservation::Dispatched {
                    block: 100,
                    timestamp: 1000,
                },
            )
            .unwrap();
        pool.release_for_replacement(original).unwrap();
        let replacement = begin(&ledger, pool.pop_all(), 11);
        pool.resolve_attempt(
            replacement,
            block(100),
            &[SourceOutcome::Retryable { source_nonce: 0 }; 3],
            AttemptCharge::Settlement,
            1,
            || true,
        )
        .unwrap();
        assert_eq!(
            pool.queue_status()["recentEvictions"]
                .as_array()
                .unwrap()
                .len(),
            3
        );
        for tx in &txs {
            pool.push_contiguous(tx.clone(), 0).unwrap();
        }
        assert_eq!(
            pool.queue_status()["recentEvictions"],
            serde_json::json!([])
        );
        let readmitted = begin(&ledger, pool.pop_all(), 12);
        pool.resolve_attempt(
            original,
            block(101),
            &[SourceOutcome::Applied; 3],
            AttemptCharge::None,
            3,
            || true,
        )
        .unwrap();
        assert_eq!(ledger.pending_attempt().unwrap().id, readmitted);
        assert!(txs.iter().all(|tx| pool.owns(tx.hash)));
        ledger.read(|state| {
            assert!(
                state
                    .users
                    .values()
                    .all(|user| user.owner == readmitted.generation
                        && user.first_attempt == readmitted.generation)
            )
        });
    }

    #[test]
    fn repeated_replacements_preserve_current_owner_through_partial_consumption_and_reorg() {
        let (ledger, pool, txs, original) = setup();
        let mut active = original;
        let mut history = Vec::new();
        for replacement in 1..=4_u8 {
            ledger
                .observe(
                    active,
                    SubmissionObservation::Dispatched {
                        block: 100,
                        timestamp: 1000 + 5 * u64::from(replacement - 1),
                    },
                )
                .unwrap();
            pool.release_for_replacement(active).unwrap();
            history.push(active);
            let recovered = pool.pop_all();
            assert_eq!(recovered, txs);
            active = begin(&ledger, recovered, 10 + replacement);
        }
        assert_eq!(ledger.reconciliation_attempts().len(), 5);
        // Out-of-order historical failure callbacks cannot charge or release
        // the users now owned by the fourth replacement.
        for previous in history.into_iter().rev() {
            pool.resolve_attempt(
                previous,
                block(100),
                &[SourceOutcome::Retryable { source_nonce: 0 }; 3],
                AttemptCharge::Settlement,
                3,
                || true,
            )
            .unwrap();
            assert_eq!(ledger.pending_attempt().unwrap().id, active);
            assert!(pool.is_empty());
            ledger.read(|state| {
                assert!(
                    state
                        .users
                        .values()
                        .all(|user| user.owner == active.generation
                            && user.tx.attempts == 0
                            && user.location == UserLocation::AwaitingEvidence)
                )
            });
        }
        pool.resolve_attempt(
            active,
            block(100),
            &[
                SourceOutcome::Terminal(TerminalReason::Committed),
                SourceOutcome::Retryable { source_nonce: 0 },
                SourceOutcome::Terminal(TerminalReason::Committed),
            ],
            AttemptCharge::None,
            3,
            || true,
        )
        .unwrap();
        assert_eq!(pool.candidates(), vec![txs[1].clone()]);
        assert!(!pool.owns(txs[0].hash));
        assert!(!pool.owns(txs[2].hash));
        pool.invalidate_after_l1(99).unwrap();
        assert_eq!(ledger.pending_attempt().unwrap().id, active);
        assert!(txs.iter().all(|tx| pool.owns(tx.hash)));
    }

    #[test]
    fn late_original_settlement_resolves_users_even_if_replacement_preparation_failed() {
        let (ledger, pool, _, original) = setup();
        ledger
            .observe(
                original,
                SubmissionObservation::Dispatched {
                    block: 100,
                    timestamp: 1000,
                },
            )
            .unwrap();
        pool.release_for_replacement(original).unwrap();
        assert!(!pool.is_empty());
        ledger
            .observe(
                original,
                SubmissionObservation::Included { block: block(100) },
            )
            .unwrap();
        pool.resolve_attempt(
            original,
            block(100),
            &[SourceOutcome::Terminal(TerminalReason::Committed); 3],
            AttemptCharge::None,
            3,
            || true,
        )
        .unwrap();
        assert!(pool.is_empty());
        assert!(ledger.reconciliation_attempts().is_empty());
        pool.invalidate_after_l1(99).unwrap();
        assert_eq!(ledger.pending_attempt().unwrap().id, original);
    }

    #[test]
    fn unsent_repricing_preserves_users_and_rejects_old_callbacks() {
        let (ledger, pool, txs, id) = setup();
        let before = pool.transaction_status(txs[0].hash).unwrap()["transactions"].clone();
        let replacement = Bytes::from_static(b"replacement poster envelope");
        let next = ledger
            .replace_prepared_post_batch(id, B256::repeat_byte(42), replacement.clone())
            .unwrap();
        assert_eq!(next.generation, id.generation);
        assert!(
            !ledger
                .observe(id, SubmissionObservation::Uncertain)
                .unwrap()
        );
        assert!(
            ledger
                .replace_prepared_post_batch(id, B256::ZERO, Bytes::new())
                .is_err()
        );
        let current = ledger.pending_attempt().unwrap();
        assert_eq!(current.id, next);
        assert_eq!(current.post_batch, replacement);
        assert_eq!(
            current.txs.iter().map(|tx| &tx.raw_tx).collect::<Vec<_>>(),
            txs.iter().map(|tx| &tx.raw_tx).collect::<Vec<_>>()
        );
        assert_eq!(current.manifest.users.len(), txs.len());
        let after = pool.transaction_status(txs[0].hash).unwrap()["transactions"].clone();
        assert_eq!(after["l1"], before["l1"], "the signed source is unchanged");
        assert_eq!(after["l2"], before["l2"]);
        assert_eq!(
            after["postBatch"]["hash"],
            serde_json::json!(next.post_batch_hash)
        );
        assert!(pool.pop_all().is_empty());
        assert!(
            ledger
                .observe(
                    next,
                    SubmissionObservation::Dispatched {
                        block: 100,
                        timestamp: 1000,
                    }
                )
                .unwrap()
        );
        assert!(
            ledger
                .replace_prepared_post_batch(next, B256::ZERO, Bytes::new())
                .is_err()
        );
        assert_eq!(ledger.pending_attempt().unwrap().id, next);
    }

    #[test]
    fn native_preflight_rejection_cannot_relabel_a_dispatched_attempt() {
        let (ledger, pool, txs, id) = setup();
        assert!(
            ledger
                .observe(
                    id,
                    SubmissionObservation::PreflightRejected {
                        source: Some(B256::ZERO),
                    }
                )
                .is_err()
        );
        ledger
            .observe(
                id,
                SubmissionObservation::PreflightRejected { source: None },
            )
            .unwrap();
        assert!(
            pool.resolve_attempt(
                id,
                block(100),
                &vec![SourceOutcome::Retryable { source_nonce: 0 }; txs.len()],
                AttemptCharge::Preflight,
                3,
                || true,
            )
            .is_err()
        );
        pool.resolve_attempt(
            id,
            block(100),
            &vec![SourceOutcome::Retryable { source_nonce: 0 }; txs.len()],
            AttemptCharge::None,
            3,
            || true,
        )
        .unwrap();
        assert_eq!(pool.len(), txs.len());
        assert!(
            pool.candidates()
                .iter()
                .all(|tx| tx.attempts == 0 && tx.excluded_slots == 0)
        );
        let (ledger, _, _, id) = setup();
        ledger
            .observe(
                id,
                SubmissionObservation::Dispatched {
                    block: 100,
                    timestamp: 1000,
                },
            )
            .unwrap();
        assert!(
            ledger
                .observe(
                    id,
                    SubmissionObservation::PreflightRejected { source: None }
                )
                .is_err()
        );
        assert!(matches!(
            ledger.pending_observation(),
            Some(SubmissionObservation::Dispatched { .. })
        ));
    }

    #[test]
    fn native_probe_rejection_reconciles_then_yields_without_training_or_charging() {
        let ledger = Arc::new(OptimisticallyIncluded::new());
        let pool = HeldPool::new(Arc::clone(&ledger));
        let source = tx(1, 0);
        let suffix = tx(1, 1);
        let independent = tx(2, 0);
        for user in [&source, &suffix, &independent] {
            pool.push_contiguous(user.clone(), 0).unwrap();
        }
        assert!(pool.claim(&source));
        let id = begin_with_probe(&ledger, vec![source.clone()], 10, true);
        ledger
            .observe(
                id,
                SubmissionObservation::PreflightRejected { source: None },
            )
            .unwrap();
        let attempt = ledger.pending_attempt().unwrap();
        pool.resolve_attempt(
            id,
            block(100),
            &[SourceOutcome::Retryable { source_nonce: 0 }],
            AttemptCharge::None,
            3,
            || true,
        )
        .unwrap();
        assert!(!pool.record_preflight_failure(&attempt));
        assert_eq!(pool.candidates(), [independent, source, suffix]);
    }

    #[test]
    fn exact_singleton_preflight_failures_exhaust_only_its_nonce_chain() {
        let ledger = Arc::new(OptimisticallyIncluded::new());
        let pool = HeldPool::new(Arc::clone(&ledger));
        let source = tx(1, 0);
        let suffix = tx(1, 1);
        let independent = tx(2, 0);
        for user in [&source, &suffix, &independent] {
            pool.push_contiguous(user.clone(), 0).unwrap();
        }
        for failure in 0..3 {
            let current = pool
                .candidates()
                .into_iter()
                .find(|tx| tx.hash == source.hash)
                .unwrap();
            assert_eq!(current.attempts, u32::from(failure));
            assert!(pool.claim(&current));
            let id = begin(&ledger, vec![current], 10 + failure);
            ledger
                .observe(
                    id,
                    SubmissionObservation::PreflightRejected {
                        source: Some(source.hash),
                    },
                )
                .unwrap();
            for _ in 0..2 {
                pool.resolve_attempt(
                    id,
                    block(100 + u64::from(failure)),
                    &[SourceOutcome::Retryable { source_nonce: 0 }],
                    AttemptCharge::Preflight,
                    3,
                    || true,
                )
                .unwrap();
            }
        }
        let remaining = pool.candidates();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].hash, independent.hash);
        assert_eq!(remaining[0].attempts, 0);
        assert_eq!(remaining[0].excluded_slots, 0);
        assert_eq!(
            pool.transaction_status(source.hash).unwrap()["ownership"]["reason"],
            "AttemptsExhausted"
        );
        assert!(!pool.owns(suffix.hash));
    }

    #[test]
    fn uncertain_or_resolved_attempts_cannot_be_repriced() {
        for observation in [
            SubmissionObservation::Uncertain,
            SubmissionObservation::Included { block: block(10) },
            SubmissionObservation::Excluded {
                block: 10,
                chargeable_hash: None,
            },
        ] {
            let (ledger, _, _, id) = setup();
            ledger.observe(id, observation.clone()).unwrap();
            assert!(
                ledger
                    .replace_prepared_post_batch(id, B256::ZERO, Bytes::new())
                    .is_err()
            );
            assert_eq!(ledger.pending_attempt().unwrap().observation, observation);
        }
    }

    fn partial() -> [SourceOutcome; 3] {
        [
            SourceOutcome::Terminal(TerminalReason::Committed),
            SourceOutcome::Terminal(TerminalReason::Committed),
            SourceOutcome::Retryable { source_nonce: 0 },
        ]
    }

    #[test]
    fn monitoring_distinguishes_submission_observations_from_canonical_completion() {
        assert_eq!(
            OptimisticallyIncluded::default().pending_observation(),
            None
        );
        for observation in [
            SubmissionObservation::Prepared,
            SubmissionObservation::Dispatched {
                block: 100,
                timestamp: 1000,
            },
            SubmissionObservation::Included { block: block(100) },
            SubmissionObservation::Excluded {
                block: 100,
                chargeable_hash: None,
            },
            SubmissionObservation::Uncertain,
        ] {
            let (ledger, pool, txs, id) = setup();
            ledger.observe(id, observation.clone()).unwrap();
            assert_eq!(ledger.pending_observation(), Some(observation));
            assert_eq!(
                ledger.pending_observation(),
                ledger.pending_attempt().map(|a| a.observation)
            );
            assert_eq!(pool.queue_snapshot().last_completion_at_ms, None);
            assert_eq!(pool.queue_snapshot().last_completion_l1_block, None);
            let outcomes = vec![SourceOutcome::Terminal(TerminalReason::Committed); txs.len()];
            assert_eq!(ledger.attempt_user_counts(id), Some([3, 0]));
            pool.resolve_attempt(id, block(100), &outcomes, AttemptCharge::None, 5, || true)
                .unwrap();
            assert_eq!(ledger.pending_observation(), None);
            assert!(pool.queue_snapshot().last_completion_at_ms.is_some());
            assert_eq!(pool.queue_snapshot().last_completion_l1_block, Some(100));
            assert_eq!(pool.queue_snapshot().completion_observations, [3, 0]);
            pool.resolve_attempt(id, block(100), &outcomes, AttemptCharge::None, 5, || true)
                .unwrap();
            assert_eq!(pool.queue_snapshot().completion_observations, [3, 0]);
            pool.invalidate_after_l1(99).unwrap();
            assert_eq!(pool.queue_snapshot().last_completion_at_ms, None);
            assert_eq!(pool.queue_snapshot().last_completion_l1_block, None);
            assert!(ledger.pending_observation().is_some());
            assert_eq!(pool.queue_snapshot().completion_observations, [3, 0]);
            pool.resolve_attempt(id, block(100), &outcomes, AttemptCharge::None, 5, || true)
                .unwrap();
            assert_eq!(pool.queue_snapshot().completion_observations, [6, 0]);
        }
    }

    #[test]
    fn completion_observation_is_stable_when_exact_evidence_changes_the_owner() {
        let (ledger, pool, _, original) = setup();
        ledger
            .observe(
                original,
                SubmissionObservation::Dispatched {
                    block: 100,
                    timestamp: 1000,
                },
            )
            .unwrap();
        pool.release_for_replacement(original).unwrap();
        let replacement = begin(&ledger, pool.pop_all(), 11);
        pool.resolve_attempt(
            replacement,
            block(100),
            &[SourceOutcome::Terminal(TerminalReason::Committed); 3],
            AttemptCharge::None,
            3,
            || true,
        )
        .unwrap();
        assert_eq!(pool.queue_snapshot().completion_observations, [3, 0]);
        pool.resolve_attempt(
            original,
            block(100),
            &[SourceOutcome::Applied; 3],
            AttemptCharge::None,
            3,
            || true,
        )
        .unwrap();
        assert_eq!(pool.queue_snapshot().completion_observations, [3, 0]);
        pool.invalidate_after_l1(99).unwrap();
        pool.resolve_attempt(
            replacement,
            block(101),
            &[SourceOutcome::Applied; 3],
            AttemptCharge::None,
            3,
            || true,
        )
        .unwrap();
        assert_eq!(pool.queue_snapshot().completion_observations, [6, 0]);
    }

    #[test]
    fn source_classification_survives_resolution_until_finality() {
        let (ledger, pool, txs, id) = setup();
        assert!(txs.iter().all(|tx| pool.is_cross_chain_source(tx.hash)));
        let outcomes = vec![SourceOutcome::Terminal(TerminalReason::Committed); txs.len()];
        pool.resolve_attempt(
            id,
            block(100),
            &outcomes,
            AttemptCharge::Settlement,
            5,
            || true,
        )
        .unwrap();
        assert!(txs.iter().all(|tx| !pool.owns(tx.hash)));
        // Asynchronous Reth reinjection must still recognize these sources
        // after the canonical ownership transfer has released reservations.
        assert!(txs.iter().all(|tx| pool.is_cross_chain_source(tx.hash)));
        ledger.forget_finalized(id, block(100)).unwrap();
        assert!(txs.iter().all(|tx| !pool.is_cross_chain_source(tx.hash)));
    }

    #[test]
    fn partial_consumption_preserves_tail_in_both_observer_orders() {
        for observer_first in [true, false] {
            let (ledger, pool, txs, id) = setup();
            let barrier = Arc::new(Barrier::new(2));
            let observer = {
                let ledger = Arc::clone(&ledger);
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    if !observer_first {
                        barrier.wait();
                    }
                    ledger
                        .observe(
                            id,
                            SubmissionObservation::Excluded {
                                block: 100,
                                chargeable_hash: Some(B256::ZERO),
                            },
                        )
                        .unwrap();
                    if observer_first {
                        barrier.wait();
                    }
                })
            };
            if observer_first {
                barrier.wait();
            }
            // Canonical classification of a partial prefix; a competing
            // confirmed height alone has never opened this gate.
            assert_eq!(ledger.blocking_height(), Some(10));
            pool.resolve_attempt(
                id,
                block(100),
                &partial(),
                AttemptCharge::Settlement,
                3,
                || true,
            )
            .unwrap();
            if !observer_first {
                barrier.wait();
            }
            observer.join().unwrap();
            assert_eq!(ledger.blocking_height(), None);
            let recovered = pool.pop_all();
            assert_eq!(recovered.len(), 1);
            assert_eq!(recovered[0].hash, txs[2].hash);
            assert_eq!(recovered[0].attempts, 1);
        }
    }

    #[test]
    fn recovery_entered_before_derivation_retains_all_ownership() {
        let (ledger, pool, txs, id) = setup();
        ledger
            .observe(id, SubmissionObservation::Uncertain)
            .unwrap();
        let pending = ledger.pending_attempt().unwrap();
        assert_eq!(pending.id, id);
        assert_eq!(pending.txs.len(), 3);
        assert!(pool.is_empty());
        assert_eq!(ledger.blocking_height(), Some(10));
        pool.resolve_attempt(
            id,
            block(100),
            &partial(),
            AttemptCharge::Settlement,
            3,
            || true,
        )
        .unwrap();
        assert_eq!(pool.pop_all()[0].hash, txs[2].hash);
    }

    #[test]
    fn pending_snapshot_retains_sealed_parent_and_is_independent() {
        let (ledger, _, txs, id) = setup();
        let mut snapshot = ledger.pending_attempt().unwrap();
        assert_eq!(snapshot.id, id);
        assert_eq!(
            snapshot.parent,
            SealedHeader::seal_slow(alloy_consensus::Header {
                number: 9,
                ..Default::default()
            })
        );
        ledger
            .observe(id, SubmissionObservation::Uncertain)
            .unwrap();
        assert_eq!(snapshot.observation, SubmissionObservation::Prepared);
        snapshot.txs.clear();
        snapshot.manifest.users.clear();
        let current = ledger.pending_attempt().unwrap();
        assert_eq!(current.observation, SubmissionObservation::Uncertain);
        assert_eq!(current.txs, txs);
        assert_eq!(current.manifest.users.len(), txs.len());
        assert_eq!(current.parent, snapshot.parent);
    }

    #[test]
    fn reorg_between_observation_and_audit_cannot_charge_the_replacement_target() {
        let target = block(100);
        let excluded = SubmissionObservation::Excluded {
            block: target.number,
            chargeable_hash: Some(target.hash),
        };
        assert!(excluded.charges_excluded_slot(Some(target)));
        assert!(!excluded.charges_excluded_slot(Some(L1BlockRef {
            hash: block(99).hash,
            ..target
        })));
        assert!(!excluded.charges_excluded_slot(None));
        let depth_only = SubmissionObservation::Excluded {
            block: target.number,
            chargeable_hash: None,
        };
        assert!(!depth_only.charges_excluded_slot(Some(target)));
    }

    #[test]
    fn spent_queued_sibling_can_reopen_after_another_members_terminal_audit() {
        let (ledger, pool, users, id) = setup();
        let retry = SourceOutcome::Retryable { source_nonce: 0 };
        let spent = SourceOutcome::Terminal(TerminalReason::SourceNonceSpent);
        pool.resolve_attempt(id, block(100), &[retry; 3], AttemptCharge::None, 3, || true)
            .unwrap();
        pool.retire_spent_source(users[0].hash, None, block(101), || true)
            .unwrap();
        pool.resolve_attempt(id, block(102), &[spent; 3], AttemptCharge::None, 3, || true)
            .unwrap();
        assert!(
            pool.queued_sources()
                .iter()
                .any(|tx| tx.hash == users[1].hash)
        );
        pool.retire_spent_source(users[1].hash, None, block(103), || true)
            .unwrap();
        assert_eq!(ledger.blocking_height(), None);
        // A closing turn selected before the sibling reopened must yield to its member audit.
        let mut round = std::collections::VecDeque::from([(id, None)]);
        assert!(ledger.next_source_audit(&mut round).is_none());
        let (audit, index) = ledger.next_source_audit(&mut round).unwrap();
        assert_eq!((audit.id, index), (id, Some(1)));
        pool.resolve_attempt(id, block(103), &[spent; 3], AttemptCharge::None, 3, || true)
            .unwrap();
        assert_eq!(
            pool.transaction_status(users[1].hash).unwrap()["ownership"]["reason"],
            "SourceNonceSpent"
        );
    }

    #[test]
    fn reopened_nonce_audit_charges_each_submission_once() {
        let retry = SourceOutcome::Retryable { source_nonce: 0 };
        for charge in [AttemptCharge::Settlement, AttemptCharge::ExcludedSlot] {
            let (_, pool, users, id) = setup();
            pool.resolve_attempt(id, block(100), &[retry; 3], charge, 2, || true)
                .unwrap();
            pool.retire_spent_source(
                users[0].hash,
                Some(TerminalReason::SourceNonceSpent),
                block(102),
                || true,
            )
            .unwrap();
            pool.invalidate_after_l1(100).unwrap();
            pool.resolve_attempt(id, block(101), &[retry; 3], charge, 2, || true)
                .unwrap();
            let queued = pool.candidates();
            assert_eq!(queued.len(), 3);
            for tx in queued {
                assert_eq!(tx.attempts, u32::from(charge == AttemptCharge::Settlement));
                assert_eq!(
                    tx.excluded_slots,
                    u32::from(charge == AttemptCharge::ExcludedSlot)
                );
            }
        }
    }

    #[tokio::test]
    async fn observer_completion_follows_reconciliation_and_survives_reopening() {
        let (ledger, pool, _, id) = setup();
        let mut done = ledger.observer_completion(id).unwrap();
        ledger
            .observe(
                id,
                SubmissionObservation::Dispatched {
                    block: 100,
                    timestamp: 1000,
                },
            )
            .unwrap();
        pool.release_for_replacement(id).unwrap();
        assert!(!*done.borrow_and_update());
        pool.resolve_attempt(
            id,
            block(100),
            &[SourceOutcome::AwaitingSourceEvidence; 3],
            AttemptCharge::None,
            3,
            || true,
        )
        .unwrap();
        assert!(*done.wait_for(|value| *value).await.unwrap());
        pool.invalidate_after_l1(99).unwrap();
        assert!(
            !ledger
                .observe(id, SubmissionObservation::Uncertain)
                .unwrap()
        );
    }

    #[tokio::test]
    async fn observer_wakes_recovery_when_its_verdict_changes_after_dispatch() {
        use futures_util::FutureExt as _;

        let (ledger, _pool, _, id) = setup();
        let wake = || {
            ledger
                .observation_changed
                .notified()
                .now_or_never()
                .is_some()
        };
        assert!(!wake());
        ledger
            .observe(
                id,
                SubmissionObservation::Dispatched {
                    block: 100,
                    timestamp: 1000,
                },
            )
            .unwrap();
        assert!(wake());
        let excluded = SubmissionObservation::Excluded {
            block: 100,
            chargeable_hash: None,
        };
        ledger.observe(id, excluded.clone()).unwrap();
        assert!(wake());
        ledger.observe(id, excluded).unwrap();
        assert!(!wake());
        assert!(ledger.pending_attempt().is_some());
    }

    #[test]
    fn unchanged_dispatch_shares_evidence_reads_until_a_new_scan_or_slot() {
        let (ledger, _, _, id) = setup();
        let now = tokio::time::Instant::now();
        let slot = std::time::Duration::from_secs(12);
        let dispatch = SubmissionObservation::Dispatched {
            block: 100,
            timestamp: 1000,
        };
        ledger.observe(id, dispatch.clone()).unwrap();
        assert!(ledger.begin_dispatch_read(id, &dispatch, 1, now, slot));
        assert!(!ledger.begin_dispatch_read(id, &dispatch, 1, now + slot / 2, slot));
        assert!(ledger.begin_dispatch_read(id, &dispatch, 2, now + slot / 2, slot));
        assert!(ledger.begin_dispatch_read(id, &dispatch, 2, now + slot * 2, slot));
        for observation in [
            SubmissionObservation::Uncertain,
            SubmissionObservation::Excluded {
                block: 100,
                chargeable_hash: None,
            },
        ] {
            ledger.observe(id, observation.clone()).unwrap();
            assert!(!ledger.begin_dispatch_read(id, &dispatch, 2, now + slot * 2, slot));
            assert!(ledger.begin_dispatch_read(id, &observation, 2, now + slot * 2, slot));
            assert!(!ledger.begin_dispatch_read(id, &observation, 2, now + slot * 2, slot));
        }
    }

    #[test]
    fn pending_audit_rotates_members_and_retains_known_membership() {
        let (ledger, pool, _, id) = setup();
        let dispatch = SubmissionObservation::Dispatched {
            block: 100,
            timestamp: 1000,
        };
        ledger.observe(id, dispatch.clone()).unwrap();
        let now = tokio::time::Instant::now();
        let slot = std::time::Duration::from_secs(12);
        assert!(ledger.begin_dispatch_read(id, &dispatch, 1, now, slot));
        let pending = [
            SourceOutcome::AwaitingSourceEvidence,
            SourceOutcome::AwaitingSourceReceipt,
            SourceOutcome::Applied,
        ];
        pool.resolve_attempt(id, block(100), &pending, AttemptCharge::None, 3, || true)
            .unwrap();
        let mut work = Default::default();
        for index in [0, 1, 0] {
            let (attempt, member) = ledger.next_source_audit(&mut work).unwrap();
            assert_eq!(member, Some(index));
            assert_eq!(
                attempt.pending_partition(),
                Some(&SourcePartition {
                    at: block(100),
                    outcomes: pending.to_vec(),
                    pending: true
                })
            );
        }
        pool.invalidate_after_l1(99).unwrap();
        assert!(ledger.begin_dispatch_read(id, &SubmissionObservation::Uncertain, 1, now, slot));
        assert!(!ledger.begin_dispatch_read(id, &SubmissionObservation::Uncertain, 1, now, slot));
        assert!(ledger.next_source_audit(&mut work).is_none());
    }

    #[test]
    fn pending_audit_preserves_a_released_siblings_active_claim() {
        let (ledger, pool, users, id) = setup();
        ledger
            .observe(
                id,
                SubmissionObservation::Dispatched {
                    block: 100,
                    timestamp: 1000,
                },
            )
            .unwrap();
        pool.release_for_replacement(id).unwrap();
        let pending = [
            SourceOutcome::AwaitingSourceEvidence,
            SourceOutcome::Retryable { source_nonce: 0 },
            SourceOutcome::Applied,
        ];
        pool.resolve_attempt(id, block(100), &pending, AttemptCharge::None, 3, || true)
            .unwrap();
        assert!(pool.claim(&users[1]));
        pool.resolve_attempt(id, block(101), &pending, AttemptCharge::None, 3, || true)
            .unwrap();
        assert_eq!(
            ledger.read(|s| s.users[&users[1].hash].location.clone()),
            UserLocation::Composing
        );
        assert!(pool.queued_sources().is_empty());
        pool.resolve_attempt(
            id,
            block(102),
            &[SourceOutcome::Applied; 3],
            AttemptCharge::None,
            3,
            || true,
        )
        .unwrap();
        assert_eq!(
            pool.transaction_status(users[1].hash).unwrap()["ownership"]["reason"],
            "Committed"
        );
    }

    #[test]
    fn missing_inbound_evidence_retains_one_owner_while_a_sibling_settles() {
        let (ledger, pool, users, old) = setup();
        let retry = SourceOutcome::Retryable { source_nonce: 0 };
        let pending = [
            SourceOutcome::AwaitingSourceEvidence,
            SourceOutcome::Applied,
            retry,
        ];
        pool.resolve_attempt(
            old,
            block(100),
            &pending,
            AttemptCharge::Settlement,
            3,
            || true,
        )
        .unwrap();
        // The retryable sibling incurs its own charge, but while another member is
        // pending the attempt cannot supply an automatic submission failure sample.
        assert!(!ledger.record_capacity_failure(old));
        assert_eq!(ledger.blocking_height(), None);
        let next = pool.pop_all();
        assert_eq!(next.len(), 1);
        assert_eq!((next[0].hash, next[0].attempts), (users[2].hash, 1));
        let sibling = begin(&ledger, next, 11);
        pool.resolve_attempt(
            sibling,
            block(101),
            &[SourceOutcome::Applied],
            AttemptCharge::None,
            3,
            || true,
        )
        .unwrap();
        assert_eq!(
            ledger
                .next_source_audit(&mut Default::default())
                .unwrap()
                .0
                .id,
            old
        );
        assert_eq!(
            pool.transaction_status(users[2].hash).unwrap()["ownership"]["reason"],
            "Committed"
        );
        pool.resolve_attempt(
            old,
            block(102),
            &pending,
            AttemptCharge::Settlement,
            3,
            || true,
        )
        .unwrap();
        assert_eq!(
            pool.transaction_status(users[1].hash).unwrap()["ownership"]["canonical"]["number"],
            100
        );
        assert!(!ledger.record_capacity_failure(old));
        assert!(pool.owns(users[0].hash));
        pool.invalidate_after_l1(99).unwrap();
        assert!(ledger.next_source_audit(&mut Default::default()).is_none());
        assert_eq!(ledger.pending_attempt().unwrap().id, old);
        pool.resolve_attempt(
            old,
            block(103),
            &[SourceOutcome::Applied, SourceOutcome::Applied, retry],
            AttemptCharge::Settlement,
            3,
            || true,
        )
        .unwrap();
        assert_eq!(
            pool.transaction_status(users[0].hash).unwrap()["ownership"]["reason"],
            "Committed"
        );
        assert!(ledger.record_capacity_failure(old));
        assert!(!ledger.record_capacity_failure(old));
        assert_eq!(ledger.pending_attempt().unwrap().id, sibling);
    }

    #[test]
    fn duplicate_resolution_does_not_release_a_new_attempt_or_charge_again() {
        let (ledger, pool, _, old) = setup();
        pool.resolve_attempt(
            old,
            block(100),
            &partial(),
            AttemptCharge::Settlement,
            3,
            || true,
        )
        .unwrap();
        let retry = pool.pop_all();
        let new = begin(&ledger, retry, 11);
        pool.resolve_attempt(
            old,
            block(100),
            &partial(),
            AttemptCharge::Settlement,
            3,
            || true,
        )
        .unwrap();
        assert!(
            !ledger
                .observe(old, SubmissionObservation::Included { block: block(100) })
                .unwrap()
        );
        assert_eq!(ledger.pending_attempt().unwrap().id, new);
        assert!(pool.is_empty());
        assert_eq!(ledger.pending_attempt().unwrap().txs[0].attempts, 1);
        assert_eq!(ledger.blocking_height(), Some(10));
    }

    #[test]
    fn receipt_cost_retries_do_not_control_users_and_reopen_on_reorg() {
        let (ledger, pool, _, id) = setup();
        assert!(ledger.pending_cost().is_none());
        assert!(ledger.record_cost(id, block(100)).is_err());
        pool.resolve_attempt(
            id,
            block(100),
            &[SourceOutcome::Terminal(TerminalReason::SourceReverted); 3],
            AttemptCharge::Settlement,
            3,
            || true,
        )
        .unwrap();
        assert!(ledger.blocking_height().is_none());
        assert_eq!(ledger.pending_cost().unwrap().id, id);
        ledger.record_cost(id, block(102)).unwrap();
        assert!(ledger.pending_cost().is_none());
        assert!(ledger.cost_recorded(id));
        ledger.invalidate_after_l1(101).unwrap();
        assert_eq!(ledger.pending_cost().unwrap().id, id);
        assert!(ledger.blocking_height().is_none());
        ledger.record_cost(id, block(101)).unwrap();
        ledger.invalidate_after_l1(99).unwrap();
        assert!(
            ledger.pending_cost().is_none(),
            "user evidence must first be reconciled again"
        );
        assert!(ledger.blocking_height().is_some());
        assert!(!ledger.cost_recorded(id));
    }

    #[test]
    fn included_revert_and_caught_failure_spend_nonce_without_retry() {
        let (ledger, pool, _, id) = setup();
        pool.resolve_attempt(
            id,
            block(100),
            &[
                SourceOutcome::Terminal(TerminalReason::SourceReverted),
                SourceOutcome::Terminal(TerminalReason::SourceCompletedWithMissingEffects),
                SourceOutcome::Terminal(TerminalReason::SourceCompleted),
            ],
            AttemptCharge::Settlement,
            3,
            || true,
        )
        .unwrap();
        assert!(pool.is_empty());
        assert!(ledger.blocking_height().is_none());
        assert!(ledger.read(|state| state.users.values().all(|u| u.tx.attempts == 0)));
    }

    #[test]
    fn malformed_partition_and_spent_nonce_retry_are_rejected_without_mutation() {
        let (ledger, pool, _, id) = setup();
        let snapshot = || {
            ledger.read(|state| {
                (
                    state.next_generation,
                    state.users.clone(),
                    state
                        .attempts
                        .iter()
                        .map(|(id, attempt)| {
                            (
                                *id,
                                attempt.reconciled_at(),
                                attempt.observation.clone(),
                                attempt.dispatched_target,
                            )
                        })
                        .collect::<Vec<_>>(),
                )
            })
        };
        let before = snapshot();
        assert!(
            pool.resolve_attempt(
                id,
                block(100),
                &partial()[..2],
                AttemptCharge::Settlement,
                3,
                || true
            )
            .is_err()
        );
        assert!(
            pool.resolve_attempt(
                id,
                block(100),
                &[SourceOutcome::Retryable { source_nonce: 1 }; 3],
                AttemptCharge::Settlement,
                3,
                || true
            )
            .is_err()
        );
        // A late invalid outcome must roll back earlier ownership and counter changes.
        assert!(
            pool.resolve_attempt(
                id,
                block(100),
                &[
                    SourceOutcome::Terminal(TerminalReason::Committed),
                    SourceOutcome::Retryable { source_nonce: 0 },
                    SourceOutcome::Retryable { source_nonce: 1 },
                ],
                AttemptCharge::Settlement,
                1,
                || true,
            )
            .is_err()
        );
        assert_eq!(
            pool.queue_status()["recentEvictions"],
            serde_json::json!([])
        );
        assert_eq!(snapshot(), before);
        assert_eq!(ledger.blocking_height(), Some(10));
        assert!(pool.is_empty());
        assert!(ledger.read(|state| state.users.values().all(|u| u.tx.attempts == 0)));
    }

    #[test]
    fn reorg_restores_reservations_and_rejects_a_stale_ownership_decision() {
        let (ledger, pool, txs, id) = setup();
        assert!(
            pool.resolve_attempt(
                id,
                block(100),
                &partial(),
                AttemptCharge::Settlement,
                3,
                || false
            )
            .is_err()
        );
        assert_eq!(ledger.pending_attempt().unwrap().id, id);
        assert!(pool.is_empty());
        assert!(ledger.read(|state| state.users.values().all(|u| u.tx.attempts == 0)));
        pool.resolve_attempt(
            id,
            block(100),
            &[SourceOutcome::Terminal(TerminalReason::Committed); 3],
            AttemptCharge::None,
            3,
            || true,
        )
        .unwrap();
        assert!(ledger.pending_attempt().is_none());
        pool.invalidate_after_l1(99).unwrap();
        // Ingress cannot reuse a reopened user's source nonce while the
        // replacement canonical scan is still incomplete.
        let mut replacement = txs[0].clone();
        replacement.hash = B256::repeat_byte(0xff);
        assert!(pool.push_contiguous(replacement, 0).is_err());
        pool.push_contiguous(txs[0].clone(), 0).unwrap(); // exact duplicate is idempotent
        assert!(pool.is_empty());
        assert_eq!(ledger.pending_attempt().unwrap().id, id);
        pool.resolve_attempt(id, block(101), &partial(), AttemptCharge::None, 3, || true)
            .unwrap();
        assert_eq!(
            pool.pop_all().iter().map(|tx| tx.hash).collect::<Vec<_>>(),
            vec![txs[2].hash]
        );
    }

    #[test]
    fn reorg_at_same_l2_height_reopens_only_canonical_owned_users() {
        let (ledger, pool, _, old) = setup();
        pool.resolve_attempt(
            old,
            block(100),
            &partial(),
            AttemptCharge::Settlement,
            3,
            || true,
        )
        .unwrap();
        let new = begin(&ledger, pool.pop_all(), 11);
        pool.invalidate_after_l1(99).unwrap();
        assert_eq!(ledger.pending_attempt().unwrap().id, old);
        assert!(ledger.read(|state| {
            state
                .users
                .values()
                .filter(|u| u.owner == new.generation)
                .count()
                == 1
        }));
        // The old attempt cannot claim the tail now owned by its retry.
        pool.resolve_attempt(
            old,
            block(101),
            &[SourceOutcome::Retryable { source_nonce: 0 }; 3],
            AttemptCharge::None,
            3,
            || true,
        )
        .unwrap();
        assert_eq!(pool.len(), 2);
        assert_eq!(ledger.pending_attempt().unwrap().id, new);
    }

    #[test]
    fn finality_prunes_reorged_history_only_after_ownership_has_transferred() {
        let (ledger, pool, _, old) = setup();
        pool.resolve_attempt(
            old,
            block(100),
            &[SourceOutcome::Retryable { source_nonce: 0 }; 3],
            AttemptCharge::Settlement,
            3,
            || true,
        )
        .unwrap();
        let new = begin(&ledger, pool.pop_all(), 11);
        pool.invalidate_after_l1(99).unwrap();
        assert!(ledger.forget_finalized(old, block(100)).unwrap().is_empty());
        assert_eq!(ledger.reconciliation_attempts().len(), 2);
        // The orphaned audit cannot authorize pruning, even without owners.
        pool.resolve_attempt(
            old,
            block(101),
            &[SourceOutcome::Retryable { source_nonce: 0 }; 3],
            AttemptCharge::Settlement,
            3,
            || true,
        )
        .unwrap();
        ledger.forget_finalized(old, block(101)).unwrap();
        assert_eq!(ledger.pending_attempt().unwrap().id, new);
        assert!(ledger.read(|state| {
            state.attempts.len() == 1
                && state.users.len() == 3
                && state.users.values().all(|user| {
                    user.owner == new.generation
                        && user.location == UserLocation::AwaitingEvidence
                        && user.tx.attempts == 1
                })
        }));

        // A reorged canonical completion still owned by this attempt must
        // instead await a fresh source audit, even at the same L2 height.
        pool.resolve_attempt(new, block(101), &partial(), AttemptCharge::None, 3, || true)
            .unwrap();
        pool.invalidate_after_l1(100).unwrap();
        ledger.forget_finalized(new, block(101)).unwrap();
        assert_eq!(ledger.pending_attempt().unwrap().id, new);
    }

    #[test]
    fn finality_only_forgets_audited_history_without_touching_retry() {
        let (ledger, pool, _, old) = setup();
        pool.resolve_attempt(
            old,
            block(100),
            &partial(),
            AttemptCharge::Settlement,
            3,
            || true,
        )
        .unwrap();
        assert!(ledger.finalization_candidates(100).is_empty()); // queued retry still owns its history
        let new = begin(&ledger, pool.pop_all(), 11);
        assert_eq!(ledger.finalization_candidates(100), [(old, block(100))]);
        ledger.forget_finalized(old, block(99)).unwrap(); // stale/incorrect audit
        assert_eq!(ledger.finalization_candidates(100).len(), 1);
        ledger.forget_finalized(old, block(100)).unwrap();
        assert_eq!(ledger.pending_attempt().unwrap().id, new);
        assert!(pool.is_empty());
    }

    #[test]
    fn retries_preserve_fifo_and_infrastructure_failures_do_not_charge() {
        let (_, pool, txs, id) = setup();
        pool.resolve_attempt(
            id,
            block(100),
            &[SourceOutcome::Retryable { source_nonce: 0 }; 3],
            AttemptCharge::None,
            3,
            || true,
        )
        .unwrap();
        let recovered = pool.pop_all();
        assert_eq!(
            recovered.iter().map(|tx| tx.hash).collect::<Vec<_>>(),
            txs.iter().map(|tx| tx.hash).collect::<Vec<_>>()
        );
        assert!(recovered.iter().all(|tx| tx.attempts == 0));
    }

    // Issue #200: an attempt whose source nonce another canonical transaction
    // spent must stop blocking composition for independent senders.
    #[test]
    fn spent_in_flight_nonce_releases_independent_senders() {
        let ledger = Arc::new(OptimisticallyIncluded::new());
        let pool = HeldPool::new(Arc::clone(&ledger));
        let stuck = tx(1, 400);
        pool.push_contiguous(stuck.clone(), 400).unwrap();
        let id = begin(&ledger, pool.pop_all(), 10);
        ledger
            .observe(
                id,
                SubmissionObservation::Dispatched {
                    block: 100,
                    timestamp: 1000,
                },
            )
            .unwrap();
        let independent = tx(2, 3);
        pool.push_contiguous(independent.clone(), 3).unwrap();
        assert_eq!(ledger.blocking_height(), Some(10));

        pool.resolve_attempt(
            id,
            block(101),
            &[SourceOutcome::Terminal(TerminalReason::SourceNonceSpent)],
            AttemptCharge::None,
            3,
            || true,
        )
        .unwrap();
        assert_eq!(ledger.blocking_height(), None, "composition resumes");
        assert!(!pool.owns(stuck.hash));
        let status = pool.transaction_status(stuck.hash).unwrap();
        assert_eq!(status["ownership"]["reason"], "SourceNonceSpent");
        assert_eq!(status["ownership"]["canonical"]["number"], 101);
        assert!(
            !ledger
                .observe(
                    id,
                    SubmissionObservation::Excluded {
                        block: 100,
                        chargeable_hash: Some(B256::ZERO),
                    },
                )
                .unwrap(),
            "a late observer verdict cannot reopen the retired attempt"
        );

        assert_eq!(pool.candidates(), vec![independent.clone()]);
        let next = begin(&ledger, pool.pop_all(), 11);
        pool.resolve_attempt(
            next,
            block(102),
            &[SourceOutcome::Applied],
            AttemptCharge::None,
            3,
            || true,
        )
        .unwrap();
        assert_eq!(
            pool.transaction_status(independent.hash).unwrap()["ownership"]["reason"],
            "Committed"
        );
        assert_eq!(ledger.blocking_height(), None);

        // The spent nonce is canonical evidence: a reorg below it reopens the
        // retired user rather than leaving a stale terminal outcome.
        pool.invalidate_after_l1(100).unwrap();
        assert_eq!(ledger.pending_attempt().unwrap().id, id);
        assert!(pool.owns(stuck.hash));
    }

    #[test]
    fn queue_status_names_the_in_flight_attempt_and_what_queued_work_waits_on() {
        let ledger = Arc::new(OptimisticallyIncluded::new());
        let pool = HeldPool::new(Arc::clone(&ledger));
        let stuck = tx(1, 400);
        pool.push_contiguous(stuck.clone(), 400).unwrap();
        let id = begin(&ledger, pool.pop_all(), 10);
        ledger
            .observe(
                id,
                SubmissionObservation::Dispatched {
                    block: 100,
                    timestamp: 1000,
                },
            )
            .unwrap();
        let independent = tx(2, 3);
        pool.push_contiguous(independent.clone(), 3).unwrap();

        let status = pool.queue_status();
        assert_eq!(status["inFlight"], 1);
        assert_eq!(status["inFlightItemsTruncated"], false);
        let item = &status["inFlightItems"][0];
        assert_eq!(item["hash"], serde_json::json!(stuck.hash));
        assert_eq!(item["nonce"], 400);
        assert_eq!(item["state"], "awaiting_evidence");
        assert_eq!(item["observation"], "dispatched");
        assert_eq!(item["targetBlock"], 100);
        assert_eq!(item["attemptGeneration"], format!("{:#x}", id.generation));
        assert!(item["ageMs"].is_u64());
        let blocking = &status["blockingAttempt"];
        assert_eq!(
            blocking["postBatchHash"],
            serde_json::json!(id.post_batch_hash)
        );
        assert_eq!(blocking["syncHeight"], 10);
        assert_eq!(blocking["awaitingEvidence"], 1);
        assert!(!status.to_string().contains("raw_tx"));

        let waiting = pool.transaction_status(independent.hash).unwrap();
        assert_eq!(waiting["lifecycle"], "queued");
        assert_eq!(
            waiting["blocking"]["condition"]["reason"],
            "attempt_unresolved"
        );
        assert_eq!(
            waiting["blocking"]["condition"]["postBatchHash"],
            serde_json::json!(id.post_batch_hash)
        );
        assert_eq!(waiting["blocking"]["current"], true);

        pool.resolve_attempt(
            id,
            block(101),
            &[SourceOutcome::Terminal(TerminalReason::SourceNonceSpent)],
            AttemptCharge::None,
            3,
            || true,
        )
        .unwrap();
        let status = pool.queue_status();
        assert!(status["blockingAttempt"].is_null());
        assert_eq!(status["inFlightItems"], serde_json::json!([]));
        assert!(
            pool.transaction_status(independent.hash).unwrap()["blocking"].is_null(),
            "nothing holds the independent sender back any more"
        );
    }

    #[test]
    fn canonically_spent_queued_source_returns_to_reconciliation() {
        let (ledger, pool, txs, id) = setup();
        ledger
            .observe(
                id,
                SubmissionObservation::Dispatched {
                    block: 100,
                    timestamp: 1000,
                },
            )
            .unwrap();
        pool.release_for_replacement(id).unwrap();
        assert_eq!(ledger.blocking_height(), None);
        assert_eq!(pool.candidates(), txs);
        let at = block(101);
        pool.retire_spent_source(
            txs[0].hash,
            Some(TerminalReason::SourceNonceSpent),
            at,
            || true,
        )
        .unwrap();
        assert_eq!(
            ledger.blocking_height(),
            None,
            "a released attempt stays nonblocking"
        );
        assert_eq!(ledger.reconciliation_attempts()[0].id, id);
        assert_eq!(pool.candidates(), txs[1..]);

        pool.resolve_attempt(
            id,
            at,
            &[
                SourceOutcome::Terminal(TerminalReason::SourceNonceSpent),
                SourceOutcome::Retryable { source_nonce: 0 },
                SourceOutcome::Retryable { source_nonce: 0 },
            ],
            AttemptCharge::None,
            3,
            || true,
        )
        .unwrap();
        assert_eq!(ledger.blocking_height(), None);
        assert_eq!(pool.candidates(), txs[1..], "no nonce gap or charge");
        assert!(pool.candidates().iter().all(|tx| tx.attempts == 0));
        let status = pool.transaction_status(txs[0].hash).unwrap();
        assert_eq!(status["ownership"]["reason"], "SourceNonceSpent");
        assert_eq!(status["ownership"]["canonical"]["number"], 101);

        pool.invalidate_after_l1(100).unwrap();
        assert_eq!(ledger.pending_attempt().unwrap().id, id);
        assert_eq!(
            pool.transaction_status(txs[0].hash).unwrap()["ownership"]["state"],
            "awaiting_evidence"
        );
    }

    #[test]
    fn pruned_membership_reopens_only_a_retained_queued_inbound() {
        let (ledger, pool, users, id) = setup();
        let retry = SourceOutcome::Retryable { source_nonce: 0 };
        pool.resolve_attempt(
            id,
            block(100),
            &[
                retry,
                SourceOutcome::AwaitingSourceReceipt,
                SourceOutcome::Applied,
            ],
            AttemptCharge::None,
            3,
            || true,
        )
        .unwrap();
        let successor = tx(1, 1);
        pool.push_contiguous(successor.clone(), 0).unwrap();
        assert!(!pool.claim(&successor));
        pool.retire_spent_source(users[0].hash, None, block(101), || true)
            .unwrap();
        assert!(pool.transaction_status(successor.hash).unwrap()["blocking"].is_null());
        assert!(pool.claim(&successor));
        assert_eq!(
            pool.transaction_status(users[0].hash).unwrap()["ownership"]["state"],
            "awaiting_evidence"
        );
        let (audit, _) = ledger.next_source_audit(&mut Default::default()).unwrap();
        assert_eq!(audit.id, id);
        pool.resolve_attempt(
            id,
            block(102),
            &[SourceOutcome::Applied; 3],
            AttemptCharge::None,
            3,
            || true,
        )
        .unwrap();
        assert_eq!(
            pool.transaction_status(users[0].hash).unwrap()["ownership"]["reason"],
            "Committed"
        );
        let fresh = tx(4, 0);
        pool.push_contiguous(fresh.clone(), 0).unwrap();
        assert_eq!(
            pool.retire_spent_source(fresh.hash, None, block(102), || true)
                .unwrap_err(),
            "fresh queued source requires a proven nonce disposition"
        );
        assert!(pool.candidates().contains(&fresh));
    }

    #[test]
    fn stale_recomposition_preserves_canonical_reorg_recovery() {
        let (ledger, pool, _, id) = setup();
        pool.resolve_attempt(
            id,
            block(100),
            &partial(),
            AttemptCharge::Settlement,
            3,
            || true,
        )
        .unwrap();
        assert!(ledger.record_capacity_failure(id));
        let drained = pool.pop_all();
        pool.push_front_batch(drained.clone());
        assert_eq!(ledger.blocking_height(), None);
        for source in drained {
            pool.retire_spent_source(
                source.hash,
                Some(TerminalReason::SourceNonceSpent),
                block(101),
                || true,
            )
            .unwrap();
        }
        assert_eq!(ledger.blocking_height(), None);
        let (audit, _) = ledger.next_source_audit(&mut Default::default()).unwrap();
        assert_eq!(audit.id, id);
        assert!(pool.is_empty());
        let mut outcomes = partial();
        outcomes[2] = SourceOutcome::Terminal(TerminalReason::SourceNonceSpent);
        pool.resolve_attempt(id, block(101), &outcomes, AttemptCharge::None, 3, || true)
            .unwrap();
        assert!(!ledger.record_capacity_failure(id));
        ledger.invalidate_after_l1(100).unwrap();
        assert_eq!(ledger.pending_attempt().unwrap().id, id);
    }

    #[test]
    fn exhausted_unspent_nonce_evicts_only_its_direction_and_sender_suffix_once() {
        let ledger = Arc::new(OptimisticallyIncluded::new());
        let pool = HeldPool::new(Arc::clone(&ledger));
        let mut exhausted = tx(1, 0);
        exhausted.attempts = u32::MAX;
        let suffix = tx(1, 1);
        let independent = tx(2, 0);
        let users = vec![exhausted.clone(), suffix.clone(), independent.clone()];
        for user in &users {
            pool.push_contiguous(user.clone(), 0).unwrap();
        }
        let id = begin(&ledger, pool.pop_all(), 10);
        let outcomes = vec![SourceOutcome::Retryable { source_nonce: 0 }; 3];
        pool.resolve_attempt(
            id,
            block(100),
            &outcomes,
            AttemptCharge::Settlement,
            3,
            || true,
        )
        .unwrap();
        // A duplicate callback cannot increment the independent retry again.
        pool.resolve_attempt(
            id,
            block(100),
            &outcomes,
            AttemptCharge::Settlement,
            3,
            || true,
        )
        .unwrap();
        let status = pool.queue_status();
        let evictions = status["recentEvictions"].as_array().unwrap();
        assert_eq!(evictions.len(), 1);
        assert_eq!(evictions[0]["hash"], serde_json::json!(exhausted.hash));
        assert_eq!(evictions[0]["reason"], "AttemptsExhausted");
        assert_eq!(evictions[0]["attempts"], u32::MAX);
        assert_eq!(evictions[0]["excludedSlots"], 0);
        let queued = pool.pop_all();
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].hash, independent.hash);
        assert_eq!(queued[0].attempts, 1);
        ledger.read(|state| {
            assert_eq!(state.users[&exhausted.hash].tx.attempts, u32::MAX);
            assert!(matches!(
                state.users[&exhausted.hash].location,
                UserLocation::Terminal {
                    reason: TerminalReason::AttemptsExhausted,
                    canonical: None
                }
            ));
            assert!(matches!(
                state.users[&suffix.hash].location,
                UserLocation::Terminal {
                    reason: TerminalReason::NonceGap,
                    canonical: None
                }
            ));
        });
    }

    #[test]
    fn committed_ownership_tracks_the_scan_even_when_inclusion_survives_a_reorg() {
        let (ledger, pool, users, id) = setup();
        let included = block(100);
        let scan = block(101);
        assert!(
            ledger
                .observe(id, SubmissionObservation::Included { block: included })
                .unwrap()
        );
        pool.resolve_attempt(
            id,
            scan,
            &[SourceOutcome::Applied; 3],
            AttemptCharge::None,
            3,
            || true,
        )
        .unwrap();

        let ownership = || pool.transaction_status(users[0].hash).unwrap()["ownership"].clone();
        assert_eq!(
            ownership()["canonical"],
            serde_json::json!({"number": scan.number, "hash": scan.hash})
        );

        // The post still exists, but the scan used to establish its effects was retracted.
        pool.invalidate_after_l1(included.number).unwrap();
        assert_eq!(ownership()["state"], "awaiting_evidence");
    }

    #[test]
    fn finalized_terminal_outcomes_remain_queryable_after_ledger_pruning() {
        let ledger = Arc::new(OptimisticallyIncluded::new());
        let pool = HeldPool::new(Arc::clone(&ledger));
        let mut exhausted = tx(1, 0);
        exhausted.attempts = u32::MAX;
        let committed = tx(2, 0);
        for user in [&exhausted, &committed] {
            pool.push_contiguous(user.clone(), 0).unwrap();
        }
        let id = begin(&ledger, pool.pop_all(), 10);
        let outcomes = [
            SourceOutcome::Retryable { source_nonce: 0 },
            SourceOutcome::Terminal(TerminalReason::Committed),
        ];
        pool.resolve_attempt(
            id,
            block(100),
            &outcomes,
            AttemptCharge::Settlement,
            3,
            || true,
        )
        .unwrap();

        // A finality audit for another block is not this attempt's
        // reconciliation and must not prune it.
        pool.forget_finalized(id, block(99)).unwrap();
        ledger.read(|state| assert_eq!(state.users.len(), 2));

        let before_pruning =
            pool.transaction_status(committed.hash).unwrap()["transactions"].clone();
        assert_eq!(before_pruning["l2"].as_array().unwrap().len(), 1);
        assert_eq!(
            before_pruning["postBatch"]["hash"],
            serde_json::json!(id.post_batch_hash)
        );
        pool.forget_finalized(id, block(100)).unwrap();
        ledger.read(|state| {
            assert!(state.users.is_empty());
            assert!(state.attempts.is_empty());
        });

        let status = pool.transaction_status(exhausted.hash).unwrap();
        assert_eq!(status["lifecycle"], "terminal");
        assert_eq!(status["ownership"]["reason"], "AttemptsExhausted");
        assert!(status["ownership"]["canonical"].is_null());
        assert_eq!(status["nonce"], 0);

        let status = pool.transaction_status(committed.hash).unwrap();
        assert_eq!(status["transactions"], before_pruning);
        assert_eq!(status["lifecycle"], "terminal");
        assert_eq!(status["ownership"]["reason"], "Committed");
        assert_eq!(status["ownership"]["canonical"]["number"], 100);
        assert_eq!(
            status["ownership"]["canonical"]["hash"],
            serde_json::json!(block(100).hash)
        );
    }

    #[test]
    fn evictions_are_bounded_and_late_inclusion_clears_them() {
        let ledger = Arc::new(OptimisticallyIncluded::new());
        let pool = HeldPool::new(Arc::clone(&ledger));
        let users = (1..=17).map(|tag| tx(tag, 0)).collect::<Vec<_>>();
        for user in &users {
            pool.push_contiguous(user.clone(), 0).unwrap();
        }
        let id = begin(&ledger, pool.pop_all(), 10);
        let retry = [SourceOutcome::Retryable { source_nonce: 0 }; 17];
        pool.resolve_attempt(id, block(100), &retry, AttemptCharge::Settlement, 1, || {
            true
        })
        .unwrap();
        let status = pool.queue_status();
        let recent = status["recentEvictions"].as_array().unwrap();
        assert_eq!(recent.len(), 16);
        assert_eq!(recent[0]["hash"], serde_json::json!(users[16].hash));
        assert_eq!(recent[15]["hash"], serde_json::json!(users[1].hash));

        pool.invalidate_after_l1(99).unwrap();
        pool.resolve_attempt(
            id,
            block(101),
            &[SourceOutcome::Applied; 17],
            AttemptCharge::None,
            1,
            || true,
        )
        .unwrap();
        assert_eq!(
            pool.queue_status()["recentEvictions"],
            serde_json::json!([])
        );
    }

    #[test]
    fn excluded_slots_and_landed_failures_use_independent_bounds() {
        const SETTLEMENT_LIMIT: u32 = 6;
        let location = |ledger: &OptimisticallyIncluded, hash: B256| {
            ledger.read(|state| {
                let user = &state.users[&hash];
                (
                    user.location.clone(),
                    user.tx.attempts,
                    user.tx.excluded_slots,
                )
            })
        };
        let exhausted = UserLocation::Terminal {
            reason: TerminalReason::AttemptsExhausted,
            canonical: None,
        };

        // Excluded slots beyond the settlement bound neither evict nor charge
        // the settlement counter.
        let ledger = Arc::new(OptimisticallyIncluded::new());
        let pool = HeldPool::new(Arc::clone(&ledger));
        let mut unlucky = tx(1, 0);
        unlucky.excluded_slots = SETTLEMENT_LIMIT + 2;
        pool.push_contiguous(unlucky.clone(), 0).unwrap();
        let id = begin(&ledger, pool.pop_all(), 10);
        let retry = [SourceOutcome::Retryable { source_nonce: 0 }];
        pool.resolve_attempt(
            id,
            block(100),
            &retry,
            AttemptCharge::ExcludedSlot,
            SETTLEMENT_LIMIT,
            || true,
        )
        .unwrap();
        assert_eq!(
            location(&ledger, unlucky.hash),
            (UserLocation::Queued, 0, SETTLEMENT_LIMIT + 3)
        );

        assert_eq!(
            pool.queue_status()["recentEvictions"],
            serde_json::json!([])
        );

        // The excluded-slot bound still evicts a bundle that keeps missing.
        let ledger = Arc::new(OptimisticallyIncluded::new());
        let pool = HeldPool::new(Arc::clone(&ledger));
        let mut missing = tx(2, 0);
        missing.excluded_slots = MAX_EXCLUDED_SLOT_ATTEMPTS - 1;
        pool.push_contiguous(missing.clone(), 0).unwrap();
        let id = begin(&ledger, pool.pop_all(), 10);
        pool.resolve_attempt(
            id,
            block(100),
            &retry,
            AttemptCharge::ExcludedSlot,
            SETTLEMENT_LIMIT,
            || true,
        )
        .unwrap();
        assert_eq!(
            location(&ledger, missing.hash),
            (exhausted.clone(), 0, MAX_EXCLUDED_SLOT_ATTEMPTS)
        );

        let eviction = &pool.queue_status()["recentEvictions"][0];
        assert_eq!(eviction["hash"], serde_json::json!(missing.hash));
        assert_eq!(eviction["direction"], "inbound");
        assert_eq!(eviction["attempts"], 0);
        assert_eq!(eviction["excludedSlots"], MAX_EXCLUDED_SLOT_ATTEMPTS);
        assert!(eviction["observedAtMs"].is_u64());

        // Landed but incomplete settlements keep the settlement bound and do
        // not touch the excluded-slot counter.
        let ledger = Arc::new(OptimisticallyIncluded::new());
        let pool = HeldPool::new(Arc::clone(&ledger));
        let mut landed = tx(3, 0);
        landed.attempts = SETTLEMENT_LIMIT - 1;
        pool.push_contiguous(landed.clone(), 0).unwrap();
        let id = begin(&ledger, pool.pop_all(), 10);
        pool.resolve_attempt(
            id,
            block(100),
            &retry,
            AttemptCharge::Settlement,
            SETTLEMENT_LIMIT,
            || true,
        )
        .unwrap();
        assert_eq!(
            location(&ledger, landed.hash),
            (exhausted, SETTLEMENT_LIMIT, 0)
        );
    }

    #[test]
    fn recovery_across_generations_keeps_lower_nonce_first() {
        let ledger = Arc::new(OptimisticallyIncluded::new());
        let pool = HeldPool::new(Arc::clone(&ledger));
        let users = (0..3).map(|nonce| tx(1, nonce)).collect::<Vec<_>>();
        for user in &users {
            pool.push_contiguous(user.clone(), 0).unwrap();
        }
        let first = begin(&ledger, pool.pop_all(), 10);
        pool.resolve_attempt(
            first,
            block(100),
            &[
                SourceOutcome::Terminal(TerminalReason::Committed),
                SourceOutcome::Retryable { source_nonce: 1 },
                SourceOutcome::Retryable { source_nonce: 1 },
            ],
            AttemptCharge::None,
            3,
            || true,
        )
        .unwrap();
        let second = begin(&ledger, pool.pop_n(1), 11);
        ledger
            .observe(
                second,
                SubmissionObservation::Excluded {
                    block: 101,
                    chargeable_hash: None,
                },
            )
            .unwrap();
        pool.invalidate_after_l1(99).unwrap();
        pool.resolve_attempt(
            first,
            block(101),
            &[SourceOutcome::Retryable { source_nonce: 0 }; 3],
            AttemptCharge::None,
            3,
            || true,
        )
        .unwrap();
        pool.resolve_attempt(
            second,
            block(101),
            &[SourceOutcome::Retryable { source_nonce: 0 }],
            AttemptCharge::None,
            3,
            || true,
        )
        .unwrap();
        let order = pool.pop_all().iter().map(|tx| tx.nonce).collect::<Vec<_>>();
        assert_eq!(
            order,
            vec![0, 1, 2],
            "recovery must preserve same-sender executable order"
        );
    }

    #[test]
    fn explicit_resubmission_survives_old_reconciliation() {
        let ledger = Arc::new(OptimisticallyIncluded::new());
        let pool = HeldPool::new(Arc::clone(&ledger));
        let original = tx(1, 0);
        pool.push_contiguous(original.clone(), 0).unwrap();
        let first = begin(&ledger, pool.pop_all(), 10);
        let outcomes = [SourceOutcome::Retryable { source_nonce: 0 }];
        pool.resolve_attempt(
            first,
            block(100),
            &outcomes,
            AttemptCharge::Settlement,
            1,
            || true,
        )
        .unwrap();
        assert!(pool.is_empty());
        pool.push_contiguous(original.clone(), 0).unwrap();
        assert_eq!(pool.len(), 1, "explicit resubmission was accepted");
        pool.resolve_attempt(
            first,
            block(100),
            &outcomes,
            AttemptCharge::Settlement,
            1,
            || true,
        )
        .unwrap();
        assert!(
            pool.owns(original.hash),
            "old accounting must not erase a new accepted submission"
        );
        let second = begin(&ledger, pool.pop_all(), 11);
        pool.resolve_attempt(
            first,
            block(100),
            &outcomes,
            AttemptCharge::Settlement,
            1,
            || true,
        )
        .unwrap();
        ledger.forget_finalized(first, block(100)).unwrap();
        assert_eq!(ledger.pending_attempt().unwrap().id, second);
        assert_eq!(
            ledger.read(|state| state.users[&original.hash].owner),
            second.generation
        );
    }

    #[test]
    fn rollback_admission_repairs_the_first_hole_in_order() {
        let pool = HeldPool::new(Default::default());
        pool.push_contiguous(tx(1, 3), 3).unwrap();
        let successor = pool.push_contiguous(tx(1, 4), 0);
        assert!(
            successor.is_err(),
            "do not extend a nonce chain across a missing predecessor"
        );
        for nonce in 0..3 {
            pool.push_contiguous(tx(1, nonce), 0).unwrap();
        }
        pool.push_contiguous(tx(1, 4), 0).unwrap();
        let order = pool.pop_all().iter().map(|tx| tx.nonce).collect::<Vec<_>>();
        assert_eq!(order, vec![0, 1, 2, 3, 4]);
    }

    #[test]
    fn explicit_replacement_retires_its_old_terminal_owner() {
        let ledger = Arc::new(OptimisticallyIncluded::new());
        let pool = HeldPool::new(Arc::clone(&ledger));
        let original = tx(1, 0);
        pool.push_contiguous(original.clone(), 0).unwrap();
        let first = begin(&ledger, pool.pop_all(), 10);
        let outcomes = [SourceOutcome::Retryable { source_nonce: 0 }];
        pool.resolve_attempt(
            first,
            block(100),
            &outcomes,
            AttemptCharge::Settlement,
            1,
            || true,
        )
        .unwrap();
        let mut lower_fee = original.clone();
        // Only cached admission fields are exercised; this synthetic identity
        // is never executed or included in a manifest.
        lower_fee.hash = B256::repeat_byte(42);
        lower_fee.max_fee_per_gas = 50;
        lower_fee.priority_fee_per_gas = 5;
        pool.push_contiguous(lower_fee, 0).unwrap();
        pool.push_contiguous(original.clone(), 0).unwrap();
        assert_eq!(pool.len(), 1);
        pool.resolve_attempt(
            first,
            block(100),
            &outcomes,
            AttemptCharge::Settlement,
            1,
            || true,
        )
        .unwrap();
        assert!(
            pool.owns(original.hash),
            "explicit replacement must establish fresh ownership too"
        );
    }

    #[test]
    fn recovery_permutations_preserve_nonce_order_in_both_directions() {
        fn permutations(
            prefix: &mut Vec<usize>,
            rest: &mut Vec<usize>,
            output: &mut Vec<Vec<usize>>,
        ) {
            if rest.is_empty() {
                output.push(prefix.clone());
                return;
            }
            for i in 0..rest.len() {
                let value = rest.remove(i);
                prefix.push(value);
                permutations(prefix, rest, output);
                prefix.pop();
                rest.insert(i, value);
            }
        }
        let mut orders = Vec::new();
        permutations(&mut Vec::new(), &mut (0..6).collect(), &mut orders);
        assert_eq!(orders.len(), 720);
        for direction in [Direction::Inbound, Direction::Outbound] {
            let users = (0..6)
                .map(|nonce| HeldTx {
                    direction,
                    ..tx(1, nonce)
                })
                .collect::<Vec<_>>();
            for order in &orders {
                let pool = HeldPool::new(Default::default());
                for user in &users {
                    pool.push_contiguous(user.clone(), 0).unwrap();
                }
                let drained = pool.pop_all();
                for &index in order {
                    pool.push_front_batch(vec![drained[index].clone()]);
                }
                let actual = pool.pop_all().iter().map(|tx| tx.nonce).collect::<Vec<_>>();
                assert_eq!(
                    actual,
                    vec![0, 1, 2, 3, 4, 5],
                    "direction={direction:?}, recover_order={order:?}"
                );
            }
        }
    }

    #[test]
    fn legacy_outer_restore_can_leave_only_untracked_successor() {
        for guarded_restore in [false, true] {
            let ledger = Arc::new(OptimisticallyIncluded::new());
            let pool = HeldPool::new(Arc::clone(&ledger));
            let users = (14_514..14_517)
                .map(|nonce| tx(1, nonce))
                .collect::<Vec<_>>();
            for user in &users {
                pool.push_contiguous(user.clone(), 14_514).unwrap();
            }
            let first = begin(&ledger, pool.pop_all(), 10);
            let outcomes = [SourceOutcome::Retryable {
                source_nonce: 14_514,
            }; 3];
            pool.resolve_attempt(first, block(100), &outcomes, AttemptCharge::None, 3, || {
                true
            })
            .unwrap();
            pool.push_contiguous(tx(1, 14_517), 14_514).unwrap();
            let original_drain = pool.pop_all();
            assert!(
                pool.evict_chain_at_or_above(users[0].sender, Direction::Inbound, 14_514)
                    .is_empty()
            );
            if guarded_restore {
                pool.requeue_composing(original_drain);
            } else {
                pool.push_front_batch(original_drain);
            }
            pool.resolve_attempt(first, block(100), &outcomes, AttemptCharge::None, 3, || {
                true
            })
            .unwrap();
            let order = pool.pop_all().iter().map(|tx| tx.nonce).collect::<Vec<_>>();
            assert_eq!(
                order,
                if guarded_restore {
                    vec![]
                } else {
                    vec![14_517]
                }
            );
        }
    }
    #[test]
    fn stale_ingress_cannot_reset_canonical_or_unresolved_ownership() {
        let ledger = Arc::new(OptimisticallyIncluded::new());
        let pool = HeldPool::new(Arc::clone(&ledger));
        let original = tx(1, 0);
        pool.push_contiguous(original.clone(), 0).unwrap();
        let id = begin(&ledger, pool.pop_all(), 10);
        // An active duplicate remains idempotent and retains its generation.
        pool.push_contiguous(original.clone(), 0).unwrap();
        assert_eq!(ledger.pending_attempt().unwrap().id, id);
        pool.resolve_attempt(
            id,
            block(100),
            &[SourceOutcome::Terminal(TerminalReason::Committed)],
            AttemptCharge::None,
            3,
            || true,
        )
        .unwrap();
        assert_eq!(
            pool.push_contiguous(original.clone(), 0),
            Err(crate::AdmissionError::ReconciliationPending)
        );
        let completion = pool.queue_status()["lastCanonicalCompletion"].clone();
        assert!(!completion.is_null());
        pool.resolve_attempt(
            id,
            block(100),
            &[SourceOutcome::Terminal(TerminalReason::Committed)],
            AttemptCharge::None,
            3,
            || true,
        )
        .unwrap();
        assert_eq!(pool.queue_status()["lastCanonicalCompletion"], completion);
        pool.invalidate_after_l1(99).unwrap();
        assert!(pool.queue_status()["lastCanonicalCompletion"].is_null());
        // Reopening preserves unresolved ownership; duplicate ingress cannot
        // make a second generation or clear its canonical-evidence requirement.
        pool.push_contiguous(original, 0).unwrap();
        assert_eq!(ledger.pending_attempt().unwrap().id, id);
    }

    #[test]
    fn unresolved_ledger_owner_cannot_be_replaced_by_a_new_pool_reservation() {
        let ledger = Arc::new(OptimisticallyIncluded::new());
        let original = tx(1, 0);
        let id = begin(&ledger, vec![original.clone()], 10);
        // Ownership remains authoritative even if a stale ingress view no
        // longer finds this identity in the pool's queue or reservation set.
        let pool = HeldPool::new(Arc::clone(&ledger));
        let status = pool.transaction_status(original.hash).unwrap();
        assert_eq!(status["lifecycle"], "awaiting_evidence");
        assert_eq!(status["ownership"]["state"], "awaiting_evidence");
        assert_eq!(
            pool.push_contiguous(original, 0),
            Err(crate::AdmissionError::ReconciliationPending)
        );
        assert!(pool.is_empty());
        assert_eq!(ledger.pending_attempt().unwrap().id, id);
    }
}
