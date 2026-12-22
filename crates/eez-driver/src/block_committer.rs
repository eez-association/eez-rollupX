//! Single-task actor that serializes every engine-API call to reth.
//!
//! Owns the `ConsensusEngineHandle`, the `PayloadBuilderHandle`,
//! `last_header`, and the unsafe / safe / finalized hash cursors.
//! [`BlockCommitterHandle`] is a clone-cheap `mpsc::Sender` wrapper —
//! both the Sequencer and the Deriver hold clones, so all engine
//! traffic stays strictly ordered.
//!
//! Commands:
//! - `Sequence` — parent-bound Sequencer FCU+attrs → resolve payload → newPayload.
//! - `RefreshForkchoice` — bare FCU to keep reth's view alive during quiet periods.
//! - `AdvanceSafeFinalized` — Deriver pushes safe/finalized cursors forward.
//! - `AdvanceHead` — follower points unsafe head at a sequencer-served block.
//! - `Derive` — Deriver submits a pre-built `ExecutionPayload` via newPayload + head-FCU.
//!
//! Until the Deriver speaks, `safe` and `finalized` stay at the boot anchors
//! (reth's persisted safe/finalized, or genesis on a fresh chain).

use core::fmt;
use std::sync::{Arc, RwLock};

use alloy_consensus::BlockHeader as _;
use alloy_primitives::B256;
use alloy_rpc_types_engine::{ForkchoiceState, ForkchoiceUpdateError, ForkchoiceUpdated};
use eez_primitives::engine::EezPayloadAttributes as EthPayloadAttributes;
use reth_engine_primitives::{BeaconForkChoiceUpdateError, ConsensusEngineHandle};
use reth_payload_builder::PayloadBuilderHandle;
use reth_payload_primitives::{BuiltPayload, ExecutionPayload, PayloadKind, PayloadTypes};
use reth_primitives_traits::{
    BlockBody as _, HeaderTy, NodePrimitives, SealedHeader, SealedHeaderFor,
};
use reth_storage_api::{BlockIdReader, BlockReader};
use tokio::sync::{mpsc, oneshot};
use tracing::{Level, event};

use crate::error::{DriverError, DriverResult};

/// Command-channel capacity. Small — both Sequencer and Deriver issue at
/// most one command per L1/L2 cycle and wait for the response; queueing
/// more than a couple at a time would indicate the engine is wedged
/// anyway.
const COMMAND_BUFFER: usize = 16;

/// Successful result of [`BlockCommitterHandle::commit_sequenced`].
pub struct CommitOutcome<T: PayloadTypes> {
    /// The newly canonical header.
    pub header: SealedHeaderFor<<T::BuiltPayload as BuiltPayload>::Primitives>,
}

impl<T: PayloadTypes> fmt::Debug for CommitOutcome<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CommitOutcome")
            .field("header", &self.header)
            .finish()
    }
}

/// Follower unsafe-head forkchoice result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForkchoiceOutcome {
    /// Reth accepted the forkchoice as canonical.
    Valid,
    /// Reth accepted the target as a sync target and still needs to
    /// backfill/import blocks.
    Syncing,
    /// Reth rejected the forkchoice state as internally inconsistent.
    InvalidState,
}

enum CommitCommand<T: PayloadTypes> {
    Barrier {
        response: oneshot::Sender<()>,
    },
    Sequence {
        parent_hash: B256,
        attrs: EthPayloadAttributes,
        response: oneshot::Sender<DriverResult<CommitOutcome<T>>>,
    },
    RefreshForkchoice {
        response: oneshot::Sender<DriverResult<()>>,
    },
    AdvanceSafeFinalized {
        safe: SealedHeaderFor<<T::BuiltPayload as BuiltPayload>::Primitives>,
        finalized: B256,
        response: oneshot::Sender<DriverResult<()>>,
    },
    AdvanceHead {
        header: SealedHeaderFor<<T::BuiltPayload as BuiltPayload>::Primitives>,
        response: oneshot::Sender<DriverResult<ForkchoiceOutcome>>,
    },
    Derive {
        payload: <T as PayloadTypes>::ExecutionData,
        header: SealedHeaderFor<<T::BuiltPayload as BuiltPayload>::Primitives>,
        /// Emit this block to the prover witness feed. TRUE only for a PRODUCED
        /// Sync block (`commit_one_prebuilt`); FALSE for a follower / L1-reconcile
        /// re-derive, so the prover is never double-fed the same block.
        feed_witness: bool,
        response: oneshot::Sender<DriverResult<DeriveOutcome>>,
    },
    /// Roll the canonical head back to `target_header`. Used by the
    /// composer when a Sync block's bundle didn't settle on L1: per the
    /// "L1 stored root is the finality oracle" model that block is
    /// unfinalized and must be rebuilt.
    ReorgTo {
        target_header: SealedHeaderFor<<T::BuiltPayload as BuiltPayload>::Primitives>,
        response: oneshot::Sender<DriverResult<()>>,
    },
}

/// Successful result of [`BlockCommitterHandle::commit_derived`].
#[derive(Debug, Clone, Copy)]
pub struct DeriveOutcome {
    /// Hash of the block reth accepted as the new canonical head.
    pub block_hash: B256,
    /// Block number of the new canonical head.
    pub block_number: u64,
}

/// Clone-cheap handle to the spawned block-committer actor. Carries
/// an `Arc<RwLock<SealedHeader>>` head mirror the actor writes on every
/// Sequence/Derive — fixes the `invalid payload attributes` race
/// (Sequencer reads the post-Derive head without `CanonStateNotification`
/// lag).
pub struct BlockCommitterHandle<T: PayloadTypes> {
    sender: mpsc::Sender<CommitCommand<T>>,
    last_header: Arc<RwLock<SealedHeaderFor<<T::BuiltPayload as BuiltPayload>::Primitives>>>,
    /// Held by Deriver across a whole batch reconcile; blocks
    /// `commit_sequenced` so sequencer ticks can't interleave
    reconcile_lock: Arc<tokio::sync::Mutex<()>>,
}

/// Small test engine at the existing command boundary. Sequenced commands
/// include a nonempty pool marker; derived commands preserve the supplied block.
#[cfg(test)]
pub(crate) fn test_committer(
    initial: SealedHeader<alloy_consensus::Header>,
) -> (
    BlockCommitterHandle<eez_primitives::engine::EezEngineTypes>,
    Arc<std::sync::Mutex<Vec<&'static str>>>,
) {
    let (sender, mut receiver) =
        mpsc::channel::<CommitCommand<eez_primitives::engine::EezEngineTypes>>(COMMAND_BUFFER);
    let last_header = Arc::new(RwLock::new(initial));
    let head = Arc::clone(&last_header);
    let commands = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = Arc::clone(&commands);
    tokio::spawn(async move {
        while let Some(command) = receiver.recv().await {
            match command {
                CommitCommand::Barrier { response } => {
                    let _ = response.send(());
                }
                CommitCommand::RefreshForkchoice { response } => {
                    let _ = response.send(Ok(()));
                }
                CommitCommand::Sequence {
                    parent_hash,
                    attrs,
                    response,
                } => {
                    let current = head.read().unwrap().hash();
                    if parent_hash != current {
                        let _ = response.send(Err(DriverError::stale_parent(parent_hash, current)));
                        continue;
                    }
                    recorded.lock().unwrap().push(if attrs.no_tx_pool {
                        "ordinary_sync"
                    } else {
                        "pool"
                    });
                    let parent = head.read().unwrap().clone();
                    let header = SealedHeader::seal_slow(alloy_consensus::Header {
                        parent_hash: parent.hash(),
                        number: parent.number + 1,
                        timestamp: attrs.timestamp,
                        transactions_root: if attrs.no_tx_pool {
                            alloy_consensus::constants::EMPTY_ROOT_HASH
                        } else {
                            B256::with_last_byte(1)
                        },
                        mix_hash: attrs.prev_randao,
                        ..Default::default()
                    });
                    *head.write().unwrap() = header.clone();
                    let _ = response.send(Ok(CommitOutcome { header }));
                }
                CommitCommand::Derive {
                    header, response, ..
                } => {
                    recorded.lock().unwrap().push("prebuilt");
                    let result = DeriveOutcome {
                        block_hash: header.hash(),
                        block_number: header.number,
                    };
                    *head.write().unwrap() = header;
                    let _ = response.send(Ok(result));
                }
                _ => panic!("unexpected engine command in sequencer boundary test"),
            }
        }
    });
    (
        BlockCommitterHandle {
            sender,
            last_header,
            reconcile_lock: Arc::new(tokio::sync::Mutex::new(())),
        },
        commands,
    )
}

impl<T: PayloadTypes> Clone for BlockCommitterHandle<T> {
    fn clone(&self) -> Self {
        Self {
            sender: self.sender.clone(),
            last_header: Arc::clone(&self.last_header),
            reconcile_lock: Arc::clone(&self.reconcile_lock),
        }
    }
}

impl<T: PayloadTypes> fmt::Debug for BlockCommitterHandle<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BlockCommitterHandle")
            .finish_non_exhaustive()
    }
}

impl<T> BlockCommitterHandle<T>
where
    T: PayloadTypes<PayloadAttributes = EthPayloadAttributes> + Send + Sync + 'static,
    <T::BuiltPayload as BuiltPayload>::Primitives: Send + Sync + 'static,
    SealedHeaderFor<<T::BuiltPayload as BuiltPayload>::Primitives>: Send,
{
    /// Spawn the actor. `safe_header` / `finalized_hash` seed the forkchoice
    /// anchors until the Deriver advances them; they must be durable canonical
    /// blocks (persisted safe/finalized or genesis), never the speculative
    /// head, which L1-derived replays can displace into a rejected FCU.
    #[must_use]
    pub fn spawn(
        initial_header: SealedHeaderFor<<T::BuiltPayload as BuiltPayload>::Primitives>,
        safe_header: SealedHeaderFor<<T::BuiltPayload as BuiltPayload>::Primitives>,
        finalized_hash: B256,
        to_engine: ConsensusEngineHandle<T>,
        payload_builder: PayloadBuilderHandle<T>,
        witness_sender: Option<mpsc::UnboundedSender<eez_l1::L2Endpoint>>,
    ) -> Self {
        let (sender, receiver) = mpsc::channel(COMMAND_BUFFER);
        let initial_hash = initial_header.hash();
        let last_header = Arc::new(RwLock::new(initial_header));
        let actor = Actor {
            receiver,
            to_engine,
            payload_builder,
            last_header: Arc::clone(&last_header),
            unsafe_head_hash: initial_hash,
            safe_header,
            finalized_hash,
            witness_sender,
        };
        tokio::spawn(actor.run());
        Self {
            sender,
            last_header,
            reconcile_lock: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    /// [`Self::spawn`] with anchors read from `provider`: head from the best
    /// block, safe/finalized from reth's persisted forkchoice state, falling
    /// back to genesis when none is recorded yet.
    ///
    /// # Errors
    ///
    /// `provider` (lookup failure), `missing_header` (a referenced
    /// header is absent — brief startup race).
    pub fn spawn_from_provider<P>(
        provider: &P,
        to_engine: ConsensusEngineHandle<T>,
        payload_builder: PayloadBuilderHandle<T>,
        witness_sender: Option<mpsc::UnboundedSender<eez_l1::L2Endpoint>>,
    ) -> DriverResult<Self>
    where
        <T::BuiltPayload as BuiltPayload>::Primitives: NodePrimitives,
        P: BlockReader<Header = HeaderTy<<T::BuiltPayload as BuiltPayload>::Primitives>>
            + BlockIdReader,
    {
        let best = provider
            .best_block_number()
            .map_err(DriverError::provider)?;
        let initial_header = provider
            .sealed_header(best)
            .map_err(DriverError::provider)?
            .ok_or_else(|| DriverError::missing_header(best))?;
        let genesis =
            || -> DriverResult<SealedHeaderFor<<T::BuiltPayload as BuiltPayload>::Primitives>> {
                provider
                    .sealed_header(0)
                    .map_err(DriverError::provider)?
                    .ok_or_else(|| DriverError::missing_header(0))
            };
        let safe_header = match provider
            .safe_block_num_hash()
            .map_err(DriverError::provider)?
        {
            Some(safe) => provider
                .header(safe.hash)
                .map_err(DriverError::provider)?
                .map(|header| SealedHeader::new(header, safe.hash))
                .ok_or_else(|| DriverError::missing_header(safe.number))?,
            None => genesis()?,
        };
        let finalized_hash = match provider
            .finalized_block_num_hash()
            .map_err(DriverError::provider)?
        {
            Some(finalized) => finalized.hash,
            None => genesis()?.hash(),
        };
        Ok(Self::spawn(
            initial_header,
            safe_header,
            finalized_hash,
            to_engine,
            payload_builder,
            witness_sender,
        ))
    }

    /// Completes when the engine actor stops accepting work.
    pub async fn closed(&self) {
        self.sender.closed().await;
    }

    /// Exclude new sequencing and wait for previously dispatched engine work.
    /// The caller can then inspect the completed sequence's head; taking only
    /// the mutex leaves an already-issued payload free to finish
    /// after the caller has inspected descendants or published a new seed.
    pub async fn begin_reconcile(&self) -> DriverResult<tokio::sync::OwnedMutexGuard<()>> {
        let guard = Arc::clone(&self.reconcile_lock).lock_owned().await;
        let (response, completed) = oneshot::channel();
        self.sender
            .send(CommitCommand::Barrier { response })
            .await
            .map_err(|_| DriverError::committer_closed())?;
        completed
            .await
            .map_err(|_| DriverError::committer_closed())?;
        Ok(guard)
    }

    /// Clone of the actor's current canonical head mirror. Reflects the
    /// most recent successful Sequence or Derive — no broadcast lag.
    ///
    /// # Panics
    ///
    /// If the mirror's `RwLock` is poisoned.
    #[must_use]
    pub fn last_header(&self) -> SealedHeaderFor<<T::BuiltPayload as BuiltPayload>::Primitives>
    where
        SealedHeaderFor<<T::BuiltPayload as BuiltPayload>::Primitives>: Clone,
    {
        self.last_header.read().unwrap().clone()
    }

    /// Captures payload attributes while reconciliation is excluded, provided
    /// the completed head still matches `parent_hash`, then commits via `newPayload` and
    /// advances the head cursor. `safe` / `finalized` are unaffected —
    /// only [`Self::advance_safe_finalized`] moves those.
    ///
    /// `build_attributes` reads the authenticated execution context under the
    /// reconciliation lock. A stale parent is rejected before invoking it.
    ///
    /// # Errors
    ///
    /// - [`DriverError::is_stale_candidate`] on snapshot mismatch.
    /// - Engine-API failures or `committer_closed`.
    ///
    /// # Panics
    ///
    /// If the `last_header` lock is poisoned (a prior holder panicked
    /// while writing). The `BlockCommitter` actor is the only writer; a
    /// poisoned lock means the actor itself has died and the node
    /// should shut down anyway.
    pub async fn commit_sequenced(
        &self,
        parent_hash: B256,
        build_attributes: impl FnOnce() -> DriverResult<EthPayloadAttributes>,
    ) -> DriverResult<CommitOutcome<T>> {
        let (response_tx, response_rx) = oneshot::channel();
        {
            // Capture the seed and enqueue while reconciliation is excluded.
            // Release before awaiting execution: the actor's barrier lets a
            // reconciler await this issued payload without admitting another.
            let _guard = self.reconcile_lock.lock().await;
            let current_head = self.last_header.read().unwrap().hash();
            if current_head != parent_hash {
                return Err(DriverError::stale_parent(parent_hash, current_head));
            }
            let attrs = build_attributes()?;
            self.sender
                .send(CommitCommand::Sequence {
                    parent_hash,
                    attrs,
                    response: response_tx,
                })
                .await
                .map_err(|_| DriverError::committer_closed())?;
        }
        response_rx
            .await
            .map_err(|_| DriverError::committer_closed())?
    }

    /// Re-publishes the current forkchoice state without attaching
    /// payload attributes. Used by the Sequencer's slow refresh timer
    /// to keep reth's engine view alive during quiet periods.
    ///
    /// # Errors
    ///
    /// Same shape as [`Self::commit_sequenced`].
    pub async fn refresh_forkchoice(&self) -> DriverResult<()> {
        let (response_tx, response_rx) = oneshot::channel();
        self.sender
            .send(CommitCommand::RefreshForkchoice {
                response: response_tx,
            })
            .await
            .map_err(|_| DriverError::committer_closed())?;
        response_rx
            .await
            .map_err(|_| DriverError::committer_closed())?
    }

    /// Updates the `safe` and `finalized` cursors and sends a fresh FCU
    /// with the same head reth currently has. Used by the Deriver
    /// (stage 3) to push L1-derived safe/finalized advances into reth.
    /// Takes the full safe header so a head demotion triggered by the
    /// update can repair the `last_header` parenting mirror too.
    ///
    /// # Errors
    ///
    /// Same shape as [`Self::commit_sequenced`]. If reth rejects the
    /// updated triplet (e.g., the safe / finalized hashes aren't on its
    /// canonical chain), returns [`DriverError::is_invalid_forkchoice`].
    pub async fn advance_safe_finalized(
        &self,
        safe: SealedHeaderFor<<T::BuiltPayload as BuiltPayload>::Primitives>,
        finalized: B256,
    ) -> DriverResult<()> {
        let (response_tx, response_rx) = oneshot::channel();
        self.sender
            .send(CommitCommand::AdvanceSafeFinalized {
                safe,
                finalized,
                response: response_tx,
            })
            .await
            .map_err(|_| DriverError::committer_closed())?;
        response_rx
            .await
            .map_err(|_| DriverError::committer_closed())?
    }

    /// Roll the canonical L2 head back to `target_header` (FCU with
    /// this hash, dropping any blocks past it). Two callers:
    ///
    /// - **L1 reorg retreat (`Deriver::on_l1_reorg`).** L1 rolled out a
    ///   confirmed postBatch, so the L2 head must follow. The caller
    ///   advances safe/finalized FIRST, then calls `reorg_to` — the
    ///   reverse order yields an FCU where safe ≠ ancestor(head), which
    ///   reth rejects.
    /// - **Bundle-failure retreat (Composer).** A just-committed Sync
    ///   block's L1 bundle didn't settle, so the block is rebuilt.
    ///   `safe`/`finalized` stay put — a dropped-bundle reorg never
    ///   invalidates an L1-confirmed block.
    ///
    /// # Errors
    ///
    /// - an engine-RPC error on transport failure.
    /// - an invalid-forkchoice error if reth rejects the
    ///   target hash (not on its canonical chain).
    /// - `committer_closed` if the actor is gone.
    pub async fn reorg_to(
        &self,
        target_header: SealedHeaderFor<<T::BuiltPayload as BuiltPayload>::Primitives>,
    ) -> DriverResult<()> {
        let (response_tx, response_rx) = oneshot::channel();
        self.sender
            .send(CommitCommand::ReorgTo {
                target_header,
                response: response_tx,
            })
            .await
            .map_err(|_| DriverError::committer_closed())?;
        response_rx
            .await
            .map_err(|_| DriverError::committer_closed())?
    }

    /// Advances the unsafe head mirror through a bare FCU. Safe and
    /// finalized stay exactly where the committer last accepted them.
    ///
    /// This is used by follower nodes whose unsafe head comes from a
    /// sequencer RPC. A `SYNCING` response is returned as a successful
    /// [`ForkchoiceOutcome::Syncing`]; the engine has accepted the target
    /// and will backfill it through normal sync.
    ///
    /// # Errors
    ///
    /// Transport failures or `committer_closed`.
    pub async fn advance_unsafe_head(
        &self,
        header: SealedHeaderFor<<T::BuiltPayload as BuiltPayload>::Primitives>,
    ) -> DriverResult<ForkchoiceOutcome> {
        let (response_tx, response_rx) = oneshot::channel();
        self.sender
            .send(CommitCommand::AdvanceHead {
                header,
                response: response_tx,
            })
            .await
            .map_err(|_| DriverError::committer_closed())?;
        response_rx
            .await
            .map_err(|_| DriverError::committer_closed())?
    }

    /// Commit a Deriver-built [`ExecutionData`] via `newPayloadV3` +
    /// head-FCU. `safe` / `finalized` are unchanged; move them via
    /// [`Self::advance_safe_finalized`].
    ///
    /// # Errors
    ///
    /// `invalid_payload`, `invalid_forkchoice`, or `committer_closed`.
    ///
    /// [`ExecutionData`]: reth_payload_primitives::PayloadTypes::ExecutionData
    pub async fn commit_derived(
        &self,
        payload: <T as PayloadTypes>::ExecutionData,
        header: SealedHeaderFor<<T::BuiltPayload as BuiltPayload>::Primitives>,
        feed_witness: bool,
    ) -> DriverResult<DeriveOutcome> {
        let (response_tx, response_rx) = oneshot::channel();
        self.sender
            .send(CommitCommand::Derive {
                payload,
                header,
                feed_witness,
                response: response_tx,
            })
            .await
            .map_err(|_| DriverError::committer_closed())?;
        response_rx
            .await
            .map_err(|_| DriverError::committer_closed())?
    }
}

struct Actor<T: PayloadTypes> {
    receiver: mpsc::Receiver<CommitCommand<T>>,
    to_engine: ConsensusEngineHandle<T>,
    payload_builder: PayloadBuilderHandle<T>,
    /// Shared with the `BlockCommitterHandle`. The actor is the sole writer;
    /// Updated synchronously inside `process_sequence` and `process_derive`
    last_header: Arc<RwLock<SealedHeaderFor<<T::BuiltPayload as BuiltPayload>::Primitives>>>,
    /// Last head accepted by forkchoice. May point at a syncing unsafe head
    /// before reth has imported the canonical header.
    unsafe_head_hash: B256,
    /// Current safe anchor. The full header (not just the hash) so a
    /// head demotion can rewrite `last_header` to a valid parent.
    safe_header: SealedHeaderFor<<T::BuiltPayload as BuiltPayload>::Primitives>,
    finalized_hash: B256,
    /// Prover-feed trigger (prover-chain P1): after a PRODUCED block
    /// canonicalizes, the actor hands its hash here so the out-of-loop witness
    /// task can re-execute it on parent state for the proof feed. `None` outside
    /// composer mode. The heavy re-exec is NOT done inline — that would stall the
    /// actor loop; only the trigger is emitted. Fired by `process_sequence` (live
    /// blocks) and by `process_derive` ONLY when `feed_witness` is set (a produced
    /// Sync block via `commit_one_prebuilt`); a follower / L1-reconcile re-derive
    /// passes `feed_witness=false` so the prover isn't double-fed the same block.
    witness_sender: Option<mpsc::UnboundedSender<eez_l1::L2Endpoint>>,
}

impl<T> Actor<T>
where
    T: PayloadTypes<PayloadAttributes = EthPayloadAttributes> + Send + Sync + 'static,
    <T::BuiltPayload as BuiltPayload>::Primitives: Send + Sync + 'static,
    SealedHeaderFor<<T::BuiltPayload as BuiltPayload>::Primitives>: Send,
{
    async fn run(mut self) {
        while let Some(cmd) = self.receiver.recv().await {
            match cmd {
                CommitCommand::Barrier { response } => {
                    let _ = response.send(());
                }
                CommitCommand::Sequence {
                    parent_hash,
                    attrs,
                    response,
                } => {
                    let result = self.process_sequence(parent_hash, attrs).await;
                    let _ = response.send(result);
                }
                CommitCommand::RefreshForkchoice { response } => {
                    let result = self.process_refresh_forkchoice().await;
                    let _ = response.send(result);
                }
                CommitCommand::AdvanceSafeFinalized {
                    safe,
                    finalized,
                    response,
                } => {
                    let result = self.process_advance_safe_finalized(safe, finalized).await;
                    let _ = response.send(result);
                }
                CommitCommand::AdvanceHead { header, response } => {
                    let result = self.process_advance_head(header).await;
                    let _ = response.send(result);
                }
                CommitCommand::Derive {
                    payload,
                    header,
                    feed_witness,
                    response,
                } => {
                    let result = self.process_derive(payload, header, feed_witness).await;
                    let _ = response.send(result);
                }
                CommitCommand::ReorgTo {
                    target_header,
                    response,
                } => {
                    let result = self.process_reorg_to(target_header).await;
                    let _ = response.send(result);
                }
            }
        }
    }

    async fn process_reorg_to(
        &mut self,
        target_header: SealedHeaderFor<<T::BuiltPayload as BuiltPayload>::Primitives>,
    ) -> DriverResult<()> {
        let target_hash = target_header.hash();
        // safe/finalized unchanged — only L1 advances them, and a
        // dropped-bundle reorg can't invalidate an L1-confirmed block.
        let state = ForkchoiceState {
            head_block_hash: target_hash,
            safe_block_hash: self.safe_header.hash(),
            finalized_block_hash: self.finalized_hash,
        };
        let res = self
            .to_engine
            .fork_choice_updated(state, None)
            .await
            .map_err(DriverError::engine_rpc)?;
        if !res.is_valid() {
            return Err(DriverError::invalid_forkchoice(format!(
                "reorg_to({target_hash}): {res:?}"
            )));
        }
        // Mirror the head only AFTER reth accepted the FCU — writing it
        // first then erroring would leave every later compose building
        // on a head reth never adopted (permanent stale-parent loop).
        // Keep `unsafe_head_hash` in lockstep with `last_header`: a bare
        // FCU (forkchoice_state reads `unsafe_head_hash`) fires on every
        // BatchPosted via `process_advance_safe_finalized`, and a stale
        // `unsafe_head_hash` would re-canonicalize the orphan we just
        // reorged away — silently undoing this recovery.
        self.unsafe_head_hash = target_hash;
        *self.last_header.write().unwrap() = target_header;
        Ok(())
    }

    fn forkchoice_state(&self) -> ForkchoiceState {
        ForkchoiceState {
            head_block_hash: self.unsafe_head_hash,
            safe_block_hash: self.safe_header.hash(),
            finalized_block_hash: self.finalized_hash,
        }
    }

    /// Sends `state` via FCU; on an inconsistent-forkchoice rejection where
    /// the unsafe head (≠ safe) is the suspect, demote it to the safe anchor
    /// and retry once, rewriting both `unsafe_head_hash` and `last_header` so
    /// later ticks don't re-send the same bad triplet. `safe_header`'s hash
    /// must equal `state.safe_block_hash`.
    ///
    /// # Panics
    ///
    /// If the `last_header` lock is poisoned.
    async fn forkchoice_or_demote_head(
        &mut self,
        mut state: ForkchoiceState,
        safe_header: &SealedHeaderFor<<T::BuiltPayload as BuiltPayload>::Primitives>,
    ) -> DriverResult<ForkchoiceUpdated> {
        match self.to_engine.fork_choice_updated(state, None).await {
            Ok(res) => Ok(res),
            Err(BeaconForkChoiceUpdateError::ForkchoiceUpdateError(
                ForkchoiceUpdateError::InvalidState,
            )) if state.head_block_hash != state.safe_block_hash => {
                event!(
                    name: "eez.committer.unsafe_head.demoted",
                    Level::WARN,
                    head = %state.head_block_hash,
                    safe = %state.safe_block_hash,
                    "engine rejected forkchoice as inconsistent; demoting unsafe head to the safe anchor",
                );
                debug_assert_eq!(safe_header.hash(), state.safe_block_hash);
                self.unsafe_head_hash = state.safe_block_hash;
                *self.last_header.write().unwrap() = safe_header.clone();
                state.head_block_hash = state.safe_block_hash;
                self.to_engine
                    .fork_choice_updated(state, None)
                    .await
                    .map_err(DriverError::engine_rpc)
            }
            Err(err) => Err(DriverError::engine_rpc(err)),
        }
    }

    async fn process_refresh_forkchoice(&mut self) -> DriverResult<()> {
        let state = self.forkchoice_state();
        let safe_header = self.safe_header.clone();
        let res = self.forkchoice_or_demote_head(state, &safe_header).await?;
        if !res.is_valid() && !res.is_syncing() {
            return Err(DriverError::invalid_forkchoice(format!("{res:?}")));
        }
        Ok(())
    }

    async fn process_advance_safe_finalized(
        &mut self,
        safe: SealedHeaderFor<<T::BuiltPayload as BuiltPayload>::Primitives>,
        finalized: B256,
    ) -> DriverResult<()> {
        let mut state = self.forkchoice_state();
        state.safe_block_hash = safe.hash();
        state.finalized_block_hash = finalized;
        let res = self.forkchoice_or_demote_head(state, &safe).await?;
        if !res.is_valid() && !res.is_syncing() {
            return Err(DriverError::invalid_forkchoice(format!("{res:?}")));
        }
        self.safe_header = safe;
        self.finalized_hash = finalized;
        Ok(())
    }

    async fn process_advance_head(
        &mut self,
        header: SealedHeaderFor<<T::BuiltPayload as BuiltPayload>::Primitives>,
    ) -> DriverResult<ForkchoiceOutcome> {
        let mut state = self.forkchoice_state();
        state.head_block_hash = header.hash();
        let res = match self.to_engine.fork_choice_updated(state, None).await {
            Ok(res) => res,
            Err(BeaconForkChoiceUpdateError::ForkchoiceUpdateError(
                ForkchoiceUpdateError::InvalidState,
            )) => return Ok(ForkchoiceOutcome::InvalidState),
            Err(err) => return Err(DriverError::engine_rpc(err)),
        };
        let outcome = classify_advance_head_response(&res)?;
        if matches!(
            outcome,
            ForkchoiceOutcome::Valid | ForkchoiceOutcome::Syncing
        ) {
            self.unsafe_head_hash = header.hash();
        }
        if outcome == ForkchoiceOutcome::Valid {
            *self.last_header.write().unwrap() = header;
        }
        Ok(outcome)
    }

    async fn process_derive(
        &mut self,
        payload: <T as PayloadTypes>::ExecutionData,
        header: SealedHeaderFor<<T::BuiltPayload as BuiltPayload>::Primitives>,
        feed_witness: bool,
    ) -> DriverResult<DeriveOutcome> {
        let block_hash = payload.block_hash();
        let block_number = payload.block_number();

        let np = self
            .to_engine
            .new_payload(payload)
            .await
            .map_err(DriverError::engine_rpc)?;
        if !np.is_valid() {
            return Err(DriverError::invalid_payload(format!("{np:?}")));
        }

        // Advance reth's canonical head to the derived block. Safe /
        // finalized stay put; `advance_safe_finalized` is the only
        // thing that moves them.
        let mut state = self.forkchoice_state();
        state.head_block_hash = block_hash;
        let fcu = self
            .to_engine
            .fork_choice_updated(state, None)
            .await
            .map_err(DriverError::engine_rpc)?;
        if !fcu.is_valid() {
            return Err(DriverError::invalid_forkchoice(format!("{fcu:?}")));
        }
        // Mirror the new head into the shared `RwLock`.
        self.unsafe_head_hash = block_hash;
        *self.last_header.write().unwrap() = header;

        // Prover-feed (prover-chain P1): a PRODUCED Sync/settling block reaches
        // canonicalization via this path (commit_one_prebuilt → commit_derived),
        // not process_sequence. Emit ONLY when the caller is the producer
        // (`feed_witness`) — a follower / L1-reconcile re-derive passes
        // `feed_witness=false` so the prover isn't double-fed the same block.
        // The block is already canonical (the FCU above), so the witness task's
        // `recovered_block(hash)` resolves on the first try.
        if feed_witness && let Some(sender) = &self.witness_sender {
            let _ = sender.send(eez_l1::L2Endpoint {
                number: block_number,
                hash: block_hash,
            });
        }

        Ok(DeriveOutcome {
            block_hash,
            block_number,
        })
    }

    async fn process_sequence(
        &mut self,
        parent_hash: B256,
        mut attrs: EthPayloadAttributes,
    ) -> DriverResult<CommitOutcome<T>> {
        let head_block_hash = self.last_header.read().unwrap().hash();
        // Another producer can enqueue against the same completed head while
        // its predecessor is still executing. Admission's lock only covers
        // enqueueing; fence again at execution before touching the Engine.
        if parent_hash != head_block_hash {
            return Err(DriverError::stale_parent(parent_hash, head_block_hash));
        }
        let state = ForkchoiceState {
            head_block_hash,
            safe_block_hash: self.safe_header.hash(),
            finalized_block_hash: self.finalized_hash,
        };
        let publication = attrs.midpoint.as_mut().and_then(|m| m.publication.take());
        // An attributes job can survive a reorg back to the same parent. If a
        // sibling won in the meantime, rebuild from the now-published list.
        if publication
            .as_ref()
            .is_some_and(|slot| slot.get().is_some())
        {
            return Err(DriverError::stale_context(parent_hash));
        }
        let fcu = self
            .to_engine
            .fork_choice_updated(state, Some(attrs))
            .await
            .map_err(DriverError::engine_rpc)?;
        if !fcu.is_valid() {
            return Err(DriverError::invalid_forkchoice(format!("{fcu:?}")));
        }
        let payload_id = fcu.payload_id.ok_or_else(DriverError::payload_missing)?;

        let payload = self
            .payload_builder
            .resolve_kind(payload_id, PayloadKind::WaitForPending)
            .await
            .ok_or_else(DriverError::payload_missing)?
            .map_err(DriverError::engine_rpc)?;

        let header: SealedHeader<_> = payload.block().sealed_header().clone();
        let exec_payload = T::block_to_payload(payload.block().clone(), None);

        let np = self
            .to_engine
            .new_payload(exec_payload)
            .await
            .map_err(DriverError::engine_rpc)?;
        if !np.is_valid() {
            return Err(DriverError::invalid_payload(format!("{np:?}")));
        }

        // Canonicalize the just-built block immediately (head-FCU, mirroring
        // process_derive) so it is queryable BEFORE we emit to the prover feed.
        // Without this the block is only `new_payload`'d here and becomes canonical
        // at the NEXT slot's opening FCU, so a `recovered_block(hash)` in the
        // witness task would transiently miss it.
        let mut state = self.forkchoice_state();
        state.head_block_hash = header.hash();
        let fcu = self
            .to_engine
            .fork_choice_updated(state, None)
            .await
            .map_err(DriverError::engine_rpc)?;
        if !fcu.is_valid() {
            return Err(DriverError::invalid_forkchoice(format!("{fcu:?}")));
        }

        if let Some(record) = publication {
            record.get_or_init(|| payload.block().body().encoded_2718_transactions());
        }
        self.unsafe_head_hash = header.hash();
        *self.last_header.write().unwrap() = header.clone();
        // Prover-feed trigger (prover-chain P1): the block is now canonical, so
        // the witness task's `recovered_block(hash)` resolves on the first try.
        // The exact height/hash identity survives reorgs and permits skipping
        // queued work only after its height is strictly below finalized.
        if let Some(sender) = &self.witness_sender {
            let _ = sender.send(eez_l1::L2Endpoint {
                number: header.number(),
                hash: header.hash(),
            });
        }
        Ok(CommitOutcome { header })
    }
}

fn classify_advance_head_response(res: &ForkchoiceUpdated) -> DriverResult<ForkchoiceOutcome> {
    if res.is_valid() {
        Ok(ForkchoiceOutcome::Valid)
    } else if res.is_syncing() {
        Ok(ForkchoiceOutcome::Syncing)
    } else {
        Err(DriverError::invalid_forkchoice(format!("{res:?}")))
    }
}

#[cfg(test)]
mod reconciliation_tests {
    use super::*;

    #[tokio::test]
    async fn execution_inputs_are_captured_after_reconciliation_releases_the_same_parent() {
        use std::sync::atomic::{AtomicU64, Ordering};
        let initial = SealedHeader::seal_slow(alloy_consensus::Header::default());
        let (sender, mut receiver) =
            mpsc::channel::<CommitCommand<eez_primitives::engine::EezEngineTypes>>(COMMAND_BUFFER);
        let handle = BlockCommitterHandle {
            sender,
            last_header: Arc::new(RwLock::new(initial.clone())),
            reconcile_lock: Arc::new(tokio::sync::Mutex::new(())),
        };
        let seed = AtomicU64::new(1);
        let guard = handle.reconcile_lock.lock().await;
        let mut sequence = std::pin::pin!(handle.commit_sequenced(initial.hash(), || {
            Ok(alloy_rpc_types_engine::PayloadAttributes {
                timestamp: 1,
                prev_randao: B256::with_last_byte(seed.load(Ordering::Relaxed) as u8),
                ..Default::default()
            }
            .into())
        }));
        let ready = std::future::poll_fn(|cx| {
            std::task::Poll::Ready(std::future::Future::poll(sequence.as_mut(), cx).is_ready())
        })
        .await;
        assert!(!ready);
        seed.store(2, Ordering::Relaxed);
        drop(guard);
        // Poll through admission into the command queue, without executing it.
        let ready = std::future::poll_fn(|cx| {
            std::task::Poll::Ready(std::future::Future::poll(sequence.as_mut(), cx).is_ready())
        })
        .await;
        assert!(!ready);
        let CommitCommand::Sequence {
            attrs, response, ..
        } = receiver.recv().await.unwrap()
        else {
            panic!("expected a dispatched sequence");
        };
        assert_eq!(attrs.prev_randao, B256::with_last_byte(2));
        response
            .send(Ok(CommitOutcome { header: initial }))
            .unwrap();
        sequence.await.unwrap();
    }

    #[tokio::test]
    async fn queued_sequence_rechecks_parent_before_any_engine_call() {
        type Types = eez_primitives::engine::EezEngineTypes;
        let initial = SealedHeader::seal_slow(alloy_consensus::Header::default());
        let (sender, mut receiver) = mpsc::channel::<CommitCommand<Types>>(COMMAND_BUFFER);
        let head = Arc::new(RwLock::new(initial.clone()));
        let handle = BlockCommitterHandle {
            sender,
            last_header: Arc::clone(&head),
            reconcile_lock: Arc::new(tokio::sync::Mutex::new(())),
        };
        let mut sequence = std::pin::pin!(handle.commit_sequenced(initial.hash(), || {
            Ok(alloy_rpc_types_engine::PayloadAttributes {
                timestamp: 1,
                ..Default::default()
            }
            .into())
        }));
        let ready = std::future::poll_fn(|cx| {
            std::task::Poll::Ready(std::future::Future::poll(sequence.as_mut(), cx).is_ready())
        })
        .await;
        assert!(!ready);
        let CommitCommand::Sequence {
            parent_hash,
            attrs,
            response,
        } = receiver.recv().await.unwrap()
        else {
            panic!("expected a dispatched sequence");
        };
        assert_eq!(parent_hash, initial.hash());
        // The earlier producer finishes after this request was admitted.
        let advanced = SealedHeader::seal_slow(alloy_consensus::Header {
            parent_hash: initial.hash(),
            number: 1,
            timestamp: 1,
            ..Default::default()
        });
        *head.write().unwrap() = advanced.clone();
        let (engine, engine_rx) = mpsc::unbounded_channel();
        let (payloads, payload_rx) = mpsc::unbounded_channel();
        drop(engine_rx);
        drop(payload_rx);
        let mut actor = Actor::<Types> {
            receiver,
            to_engine: ConsensusEngineHandle::new(engine),
            payload_builder: PayloadBuilderHandle::new(payloads),
            last_header: head,
            unsafe_head_hash: advanced.hash(),
            safe_header: initial.clone(),
            finalized_hash: initial.hash(),
            witness_sender: None,
        };
        let result = actor.process_sequence(parent_hash, attrs).await;
        // Calling the closed Engine would yield EngineRpc, not StaleParent.
        assert!(matches!(&result, Err(error) if error.is_stale_candidate()));
        response.send(result).unwrap();
        assert!(sequence.await.unwrap_err().is_stale_candidate());
        assert_eq!(handle.last_header().hash(), advanced.hash());
    }

    #[tokio::test]
    async fn reconciliation_waits_for_an_already_dispatched_sequence() {
        let initial = SealedHeader::seal_slow(alloy_consensus::Header::default());
        let (sender, mut receiver) =
            mpsc::channel::<CommitCommand<eez_primitives::engine::EezEngineTypes>>(COMMAND_BUFFER);
        let handle = BlockCommitterHandle {
            sender,
            last_header: Arc::new(RwLock::new(initial.clone())),
            reconcile_lock: Arc::new(tokio::sync::Mutex::new(())),
        };
        let producer = handle.clone();
        let parent = initial.hash();
        let sequence = tokio::spawn(async move {
            producer
                .commit_sequenced(parent, || {
                    Ok(alloy_rpc_types_engine::PayloadAttributes {
                        timestamp: 1,
                        prev_randao: B256::ZERO,
                        suggested_fee_recipient: Default::default(),
                        withdrawals: None,
                        parent_beacon_block_root: None,
                        slot_number: None,
                        target_gas_limit: None,
                    }
                    .into())
                })
                .await
        });
        let CommitCommand::Sequence { response, .. } = receiver.recv().await.unwrap() else {
            panic!("expected a dispatched sequence");
        };
        // The engine owns the request but has not returned its header. A live
        // anchor must not inspect/prune descendants from the old head mirror.
        let mut reconciliation = std::pin::pin!(handle.begin_reconcile());
        let ready = std::future::poll_fn(|cx| {
            std::task::Poll::Ready(
                std::future::Future::poll(reconciliation.as_mut(), cx).is_ready(),
            )
        })
        .await;
        assert!(
            !ready,
            "reconciliation started before the issued sequence completed"
        );
        response
            .send(Ok(CommitOutcome { header: initial }))
            .unwrap();
        sequence.await.unwrap().unwrap();
        let CommitCommand::Barrier { response } = receiver.recv().await.unwrap() else {
            panic!("expected the reconciliation barrier");
        };
        response.send(()).unwrap();
        let _guard = reconciliation.await.unwrap();
    }
}

#[cfg(test)]
mod witness_receiver_tests {
    use super::*;
    use alloy_rpc_types_engine::{PayloadId, PayloadStatus, PayloadStatusEnum};
    use eez_primitives::engine::{EezBuiltPayload, EezEngineTypes};
    use reth_engine_primitives::{BeaconEngineMessage, OnForkChoiceUpdated};
    use reth_payload_builder::PayloadServiceCommand;
    use reth_primitives_traits::RecoveredBlock;

    // Exercise the real committer with only Engine/payload-builder responses mocked.
    // A live receiver is the control: it must receive the exact canonical identity.
    async fn commit_with_receiver(sequence: bool, feed_witness: bool, closed: bool) {
        let initial = SealedHeader::seal_slow(alloy_consensus::Header::default());
        let block = eez_primitives::Block {
            header: alloy_consensus::Header {
                number: 1,
                timestamp: 1,
                parent_hash: initial.hash(),
                ..Default::default()
            },
            ..Default::default()
        };
        let built = EezBuiltPayload::new(
            Arc::new(RecoveredBlock::new_unhashed(block, vec![])),
            Default::default(),
            None,
            None,
        );
        let header = built.block().sealed_header().clone();
        let payload = EezEngineTypes::block_to_payload(built.block().clone(), None);
        let (sender, mut witness) = mpsc::unbounded_channel();
        if closed {
            witness.close();
        }
        let (_commands, receiver) = mpsc::channel(COMMAND_BUFFER);
        let (engine, mut engine_rx) = mpsc::unbounded_channel();
        let (payloads, mut payload_rx) = mpsc::unbounded_channel();
        let mut actor = Actor::<EezEngineTypes> {
            receiver,
            to_engine: ConsensusEngineHandle::new(engine),
            payload_builder: PayloadBuilderHandle::new(payloads),
            last_header: Arc::new(RwLock::new(initial.clone())),
            unsafe_head_hash: initial.hash(),
            safe_header: initial.clone(),
            finalized_hash: initial.hash(),
            witness_sender: Some(sender),
        };
        let publication = Arc::new(std::sync::OnceLock::new());
        let commit = async {
            if sequence {
                let mut attrs =
                    EthPayloadAttributes::from(alloy_rpc_types_engine::PayloadAttributes {
                        timestamp: 1,
                        ..Default::default()
                    });
                attrs
                    .midpoint
                    .get_or_insert_with(Default::default)
                    .publication = Some(Arc::clone(&publication));
                let result = actor.process_sequence(initial.hash(), attrs).await.unwrap();
                assert_eq!(publication.get(), Some(&Vec::new()));
                assert_eq!(result.header, header);
            } else {
                let result = actor
                    .process_derive(payload, header.clone(), feed_witness)
                    .await
                    .unwrap();
                assert_eq!(result.block_hash, header.hash());
                assert_eq!(result.block_number, 1);
            }
            assert_eq!(*actor.last_header.read().unwrap(), header);
            assert_eq!(actor.unsafe_head_hash, header.hash());
            assert_eq!(actor.safe_header, initial);
            assert_eq!(actor.finalized_hash, initial.hash());
            // Failed delivery neither returns an error nor blocks a subsequent refresh.
            actor.process_refresh_forkchoice().await.unwrap();
        };
        let services = async {
            let mut calls = Vec::new();
            for _ in 0..if sequence { 4 } else { 3 } {
                let valid = PayloadStatus::from_status(PayloadStatusEnum::Valid);
                match engine_rx.recv().await.unwrap() {
                    BeaconEngineMessage::NewPayload {
                        payload,
                        tx,
                        cause: _,
                    } => {
                        assert_eq!(payload.block_hash(), header.hash());
                        calls.push("new_payload");
                        tx.send(Ok(valid)).unwrap();
                    }
                    BeaconEngineMessage::ForkchoiceUpdated {
                        state,
                        payload_attrs,
                        tx,
                        cause: _,
                    } => {
                        assert_eq!(state.safe_block_hash, initial.hash());
                        assert_eq!(state.finalized_block_hash, initial.hash());
                        if payload_attrs.is_some() {
                            assert_eq!(state.head_block_hash, initial.hash());
                            calls.push("build");
                            let (id_tx, id_rx) = oneshot::channel();
                            id_tx.send(Ok(PayloadId::default())).unwrap();
                            tx.send(Ok(OnForkChoiceUpdated::updated_with_pending_payload_id(
                                valid, id_rx,
                            )))
                            .unwrap();
                            let PayloadServiceCommand::Resolve(_, _, response) =
                                payload_rx.recv().await.unwrap()
                            else {
                                panic!("expected payload resolution");
                            };
                            let built = built.clone();
                            assert!(
                                response
                                    .send(Some(Box::pin(async move { Ok(built) })))
                                    .is_ok()
                            );
                        } else {
                            assert_eq!(state.head_block_hash, header.hash());
                            if calls.last() == Some(&"new_payload") {
                                assert!(publication.get().is_none());
                                assert!(
                                    witness.is_empty(),
                                    "witness notification preceded canonicalization"
                                );
                            }
                            calls.push("canonicalize_or_refresh");
                            tx.send(Ok(OnForkChoiceUpdated::valid(valid))).unwrap();
                        }
                    }
                    _ => panic!("unexpected Engine request"),
                }
            }
            let expected = if sequence {
                vec![
                    "build",
                    "new_payload",
                    "canonicalize_or_refresh",
                    "canonicalize_or_refresh",
                ]
            } else {
                vec![
                    "new_payload",
                    "canonicalize_or_refresh",
                    "canonicalize_or_refresh",
                ]
            };
            assert_eq!(calls, expected);
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(commit, services);
        })
        .await
        .unwrap();
        if !closed && (sequence || feed_witness) {
            assert_eq!(
                witness.try_recv().unwrap(),
                eez_l1::L2Endpoint {
                    number: 1,
                    hash: header.hash()
                }
            );
        }
        assert!(witness.try_recv().is_err());
    }

    #[tokio::test]
    async fn produced_commit_survives_closed_witness_receiver() {
        for closed in [false, true] {
            commit_with_receiver(true, true, closed).await;
        }
    }

    #[tokio::test]
    async fn derived_commit_survives_closed_witness_receiver() {
        for feed in [false, true] {
            for closed in [false, true] {
                commit_with_receiver(false, feed, closed).await;
            }
        }
    }
}
