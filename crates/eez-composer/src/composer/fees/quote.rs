//! Unsigned, advisory L2 pricing. All execution uses disposable state. A quote
//! is neither an authenticated transaction nor admission or a funding promise.

use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use alloy_consensus::transaction::Recovered;
use alloy_consensus::{Header, Transaction, TxEip1559, TxLegacy, Typed2718, TypedTransaction};
use alloy_eips::{Decodable2718, Encodable2718};
use alloy_primitives::{Address, B256, Bytes, Signature, TxKind, U256, keccak256};
use eez_l1::{BundleTarget, L1BlockRef, L2Endpoint};
use eez_payload_codec::v0::{BlockRun, PayloadSizer};
use eez_protocol::{
    ChainClient, CompositionBuilder, ExecutorErrorKind, ExecutorResult, RollupId,
    TargetExecutionSession,
    executor::{ExecutionRequest, SessionSnapshot},
    system_tx::{OutboundSourceEntry, OutboundSyncEffect, OutboundSyncGroup, SystemTxContext},
};
use evm2::ethereum::{RecoveredTxEnvelope, TxEnvelope};
use reth_primitives_traits::{Block, BlockBody, SealedHeader, SignerRecoverable};
use reth_storage_api::{BlockReader, BlockSource, StateProviderFactory};
use serde_json::{Value, json};

use super::super::{Composer, l1_target_gas, posting::PostingQuote};
use crate::composer::estimate::EstimateError;
use crate::local::{L1SlotState, L1TargetSession, LocalChainClient};

mod diagnostics;

pub(super) const MAX_SOURCE_GAS: u64 = revm::primitives::eip7825::TX_GAS_LIMIT_CAP;
const MAX_CALLDATA: usize = 64 * 1024;
const MAX_ITERATIONS: usize = 4;
const MAX_FRAMES_PER_TYPE: usize = 32;
const MAX_DEPTH: usize = 8;
const MAX_DA_BYTES: usize = 2 * 1024 * 1024;
const QUOTE_LIFETIME_SECONDS: u64 = 30;
const MAX_CONTEXT_AGE_SECONDS: u64 = 60;
const MAX_QUOTE_PREDECESSORS: usize = 8;

/// Stable error categories and measured funding details for application quotes.
/// Backend/provider errors stay in local diagnostics.
#[derive(Debug, thiserror::Error)]
pub enum FeeQuoteError {
    #[error("invalid transaction: {0}")]
    Invalid(&'static str),
    #[error(transparent)]
    InsufficientFunds(crate::SourceBalanceError),
    #[error(transparent)]
    PosterFunds(Box<crate::PosterBalanceError>),
    /// A traced operational failure remains a failure of the entire quote.
    #[error("{source}")]
    WithTrace {
        source: Box<Self>,
        trace: Box<Value>,
    },
    #[error("unsupported quote: {0}")]
    Unsupported(&'static str),
    /// Execution details are exposed only by the debug quote projection.
    #[error("unsupported quote: {summary}")]
    Execution {
        summary: &'static str,
        stage: &'static str,
        cause: Box<EstimateError>,
    },
    #[error("quote unavailable: {0}")]
    Unavailable(&'static str),
    #[error("quote work limit: {0}")]
    Limit(&'static str),
    #[error("quote context expired or changed")]
    Stale,
    #[error(
        "completed L1 snapshot has source nonce {sampled_nonce}, current source nonce is {current_nonce}"
    )]
    SourceSnapshot {
        sampled: L1BlockRef,
        current: L1BlockRef,
        sampled_nonce: u64,
        current_nonce: u64,
        /// Internal refresh is allowed only before native replay has spent any
        /// of the request's execution/frame budget.
        before_execution: bool,
    },
    #[error("fee quote policy is not configured")]
    Disabled,
    #[error("signed L2 priority payment does not cover the configured settlement tariff")]
    Underfunded(Box<crate::FundingDiagnostic>),
    #[error("signed L1 priority payment does not cover the configured refund tariff")]
    L1Underfunded(Box<crate::FundingDiagnostic>),
    #[error("signed source fee cap {cap} is below source base fee {base}")]
    SourceFeeCap {
        cap: u128,
        base: u128,
        chain_id: u64,
    },
}

impl FeeQuoteError {
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Invalid(_) => "invalid_transaction",
            Self::InsufficientFunds(_) => "insufficient_funds",
            Self::PosterFunds(_) => "poster_insufficient_funds",
            Self::WithTrace { source, .. } => source.code(),
            Self::Unsupported(_) | Self::Execution { .. } => "unsupported_transaction",
            Self::Unavailable(_) => "quote_unavailable",
            Self::Limit(_) => "quote_limit",
            Self::Stale | Self::SourceSnapshot { .. } => "stale_context",
            Self::Disabled => "quotes_disabled",
            Self::Underfunded(_) => "l2_tip_underfunded",
            Self::L1Underfunded(_) => "l1_tip_underfunded",
            Self::SourceFeeCap { .. } => "source_fee_cap_below_base_fee",
        }
    }

    pub fn diagnostics(&self) -> Option<Value> {
        match self {
            Self::SourceSnapshot {
                sampled,
                current,
                sampled_nonce,
                current_nonce,
                ..
            } => Some(json!({
                "reason":"source_nonce_changed",
                "sampledBlock":{"number":format!("{:#x}",sampled.number),"hash":sampled.hash},
                "currentBlock":{"number":format!("{:#x}",current.number),"hash":current.hash},
                "sampledNonce":format!("{sampled_nonce:#x}"),
                "currentNonce":format!("{current_nonce:#x}"),
            })),
            Self::InsufficientFunds(balance) => Some(balance.json()),
            Self::PosterFunds(balance) => Some(balance.json()),
            Self::WithTrace { source, .. } => source.diagnostics(),
            Self::Underfunded(detail) | Self::L1Underfunded(detail) => Some(detail.json()),
            Self::SourceFeeCap {
                cap,
                base,
                chain_id,
            } => Some(json!({
                "reason":"source_base_fee", "sourceChainId":format!("{chain_id:#x}"),
                "maxFeePerGas":format!("{cap:#x}"), "sourceBaseFeePerGas":format!("{base:#x}"),
            })),
            _ => None,
        }
    }

    /// Underlying category, unaffected by optional diagnostic capture.
    pub fn untraced(&self) -> &Self {
        match self {
            Self::WithTrace { source, .. } => source.untraced(),
            error => error,
        }
    }

    pub fn trace(&self) -> Option<&Value> {
        match self {
            Self::WithTrace { trace, .. } => Some(trace),
            _ => None,
        }
    }

    pub(crate) fn with_trace(self, mut trace: Value) -> Self {
        trace["partial"] = json!(true);
        trace["failure"] = json!({"code":self.code(),"message":self.to_string()});
        if let Some(details) = self.debug_diagnostics() {
            trace["failure"]["details"] = details;
        }
        Self::WithTrace {
            source: Box::new(self),
            trace: Box::new(trace),
        }
    }

    fn execution(summary: &'static str, stage: &'static str, cause: EstimateError) -> Self {
        Self::Execution {
            summary,
            stage,
            cause: Box::new(cause),
        }
    }

    fn at_stage(self, stage: &'static str) -> Self {
        match self {
            Self::Unsupported(summary) => {
                Self::execution(summary, stage, EstimateError::Unsupported(summary.into()))
            }
            error => error,
        }
    }

    fn debug_diagnostics(&self) -> Option<Value> {
        match self {
            Self::Execution { stage, cause, .. } => diagnostics::execution(stage, cause),
            _ => self.diagnostics(),
        }
    }
}

fn unavailable(context: &'static str, error: impl std::fmt::Display) -> FeeQuoteError {
    tracing::debug!(%error, context, "advisory fee quote unavailable");
    FeeQuoteError::Unavailable(context)
}

fn source_simulation_error(chain_id: u64, error: eez_protocol::ExecutorError) -> FeeQuoteError {
    if let Some(balance) = crate::SourceBalanceError::from_executor(chain_id, &error) {
        FeeQuoteError::InsufficientFunds(balance)
    } else if matches!(error.kind(), ExecutorErrorKind::SourceBlocked(_)) {
        FeeQuoteError::Unsupported("source validation failed")
    } else {
        unavailable("source simulation", error)
    }
}

/// Explicit legacy or type-2 call request. No fee fields are accepted: the service finds
/// and replays them. The gas limit is fixed throughout this search.
#[derive(Clone, Debug)]
pub struct L2FeeRequest {
    pub(super) sender: Address,
    pub(super) tx: TypedTransaction,
    signed_fees: bool,
    /// Signed envelope hash; admission records its difficulty under it.
    signed_hash: Option<B256>,
}

impl L2FeeRequest {
    /// Recover a signed source and retain its exact fees for one admission replay.
    /// The unsigned quote profile also bounds signed admission; no placeholder
    /// signature is accepted as authorization or forwarded to the queue.
    pub fn from_signed(envelope: &alloy_consensus::TxEnvelope) -> Result<Self, FeeQuoteError> {
        match envelope {
            alloy_consensus::TxEnvelope::Legacy(_) if envelope.chain_id().is_none() => {
                return Err(FeeQuoteError::Unsupported(
                    "legacy source requires EIP-155 replay protection",
                ));
            }
            alloy_consensus::TxEnvelope::Legacy(_) | alloy_consensus::TxEnvelope::Eip1559(_) => {}
            _ => {
                return Err(FeeQuoteError::Unsupported(
                    "tariff admission requires legacy or type 2",
                ));
            }
        }
        if envelope.access_list().is_some_and(|list| !list.is_empty()) {
            return Err(FeeQuoteError::Unsupported(
                "access lists are outside the quote profile",
            ));
        }
        let TxKind::Call(to) = envelope.kind() else {
            return Err(FeeQuoteError::Unsupported("contract creation"));
        };
        let sender = envelope
            .recover_signer()
            .map_err(|_| FeeQuoteError::Invalid("signature recovery"))?;
        let mut request = Self::parse(&json!({
            "type":format!("{:#x}",envelope.ty()), "chainId":format!("{:#x}",envelope.chain_id().expect("admitted envelope is replay protected")),
            "from":sender,"to":to,"nonce":format!("{:#x}",envelope.nonce()),
            "gas":format!("{:#x}",envelope.gas_limit()),"value":format!("{:#x}",envelope.value()),"data":envelope.input()
        }))?;
        request.tx = envelope.clone().into();
        request.signed_fees = true;
        request.signed_hash = Some(*envelope.tx_hash());
        Ok(request)
    }

    /// Parse the strict transaction schema. All numbers are canonical JSON-RPC
    /// hex quantities, avoiding JavaScript precision loss and ambiguous defaults.
    pub fn parse(value: &Value) -> Result<Self, FeeQuoteError> {
        const FIELDS: &[&str] = &[
            "type", "chainId", "from", "to", "nonce", "gas", "value", "data",
        ];
        let fields = value
            .as_object()
            .ok_or(FeeQuoteError::Invalid("expected object"))?;
        if fields.len() != FIELDS.len() || fields.keys().any(|k| !FIELDS.contains(&k.as_str())) {
            return Err(FeeQuoteError::Invalid(
                "all eight transaction fields are required; unknown fields are rejected",
            ));
        }
        let quantity = |key: &str| -> Result<U256, FeeQuoteError> {
            let raw = value[key]
                .as_str()
                .and_then(|s| s.strip_prefix("0x"))
                .ok_or(FeeQuoteError::Invalid("expected hex quantity"))?;
            if raw.is_empty()
                || raw.len() > 64
                || (raw.len() > 1 && raw.starts_with('0'))
                || !raw.bytes().all(|b| b.is_ascii_hexdigit())
            {
                return Err(FeeQuoteError::Invalid("noncanonical hex quantity"));
            }
            U256::from_str_radix(raw, 16).map_err(|_| FeeQuoteError::Invalid("quantity overflow"))
        };
        let small = |key| {
            u64::try_from(quantity(key)?)
                .map_err(|_| FeeQuoteError::Invalid("quantity exceeds u64"))
        };
        let tx_type = small("type")?;
        if !matches!(tx_type, 0 | 2) {
            return Err(FeeQuoteError::Unsupported(
                "only legacy or type 2 contract calls",
            ));
        }
        let address = |key: &str| {
            value[key]
                .as_str()
                .ok_or(FeeQuoteError::Invalid("expected address"))?
                .parse::<Address>()
                .map_err(|_| FeeQuoteError::Invalid("invalid address"))
        };
        let sender = address("from")?;
        if sender.is_zero() || sender == eez_primitives::SYSTEM_ADDRESS {
            return Err(FeeQuoteError::Unsupported("reserved sender"));
        }
        let data = value["data"]
            .as_str()
            .filter(|s| s.starts_with("0x") && s.len() <= 2 + 2 * MAX_CALLDATA)
            .ok_or(FeeQuoteError::Invalid(
                "calldata must be hex and at most 64 KiB",
            ))?
            .parse::<Bytes>()
            .map_err(|_| FeeQuoteError::Invalid("invalid calldata"))?;
        let gas_limit = small("gas")?;
        if !(21_000..=MAX_SOURCE_GAS).contains(&gas_limit) {
            return Err(FeeQuoteError::Invalid("gas must be 21000..16777216"));
        }
        let chain_id = small("chainId")?;
        if chain_id == 0 {
            return Err(FeeQuoteError::Invalid("chainId must be positive"));
        }
        Ok(Self {
            sender,
            signed_fees: false,
            signed_hash: None,
            tx: if tx_type == 0 {
                TxLegacy {
                    chain_id: Some(chain_id),
                    nonce: small("nonce")?,
                    gas_limit,
                    to: TxKind::Call(address("to")?),
                    value: quantity("value")?,
                    input: data,
                    ..Default::default()
                }
                .into()
            } else {
                TxEip1559 {
                    chain_id,
                    nonce: small("nonce")?,
                    gas_limit,
                    to: TxKind::Call(address("to")?),
                    value: quantity("value")?,
                    input: data,
                    ..Default::default()
                }
                .into()
            },
        })
    }

    /// Fee cap of an unsigned quote for a candidate `tip`. A legacy `gasPrice`
    /// is charged in full, so it is exactly `base + tip`. A type-2
    /// `maxFeePerGas` scales `base` by `base_fee_percent` (at least 100,
    /// rounded up) so the source base fee can rise before admission and
    /// inclusion without clipping the tip, while the charged price remains
    /// `base + tip`.
    pub(super) fn quoted_fee_cap(
        &self,
        base: u128,
        tip: u128,
        base_fee_percent: u16,
    ) -> Result<u128, FeeQuoteError> {
        let scaled = if self.tx.ty() == 0 {
            Some(base)
        } else {
            base.checked_mul(u128::from(base_fee_percent))
                .map(|scaled| scaled.div_ceil(100))
        };
        scaled
            .and_then(|cap| cap.checked_add(tip))
            .ok_or(FeeQuoteError::Limit("fee cap overflow"))
    }

    pub(super) fn fields(&self, tip: u128, cap: u128) -> Value {
        let mut fields = json!({"type":format!("{:#x}",self.tx.ty()), "chainId":format!("{:#x}",self.tx.chain_id().expect("parser requires chain ID")), "from":self.sender,
            "to":self.tx.to().expect("parser admits calls only"), "nonce":format!("{:#x}",self.tx.nonce()),
            "gas":format!("{:#x}",self.tx.gas_limit()), "value":format!("{:#x}",self.tx.value()), "data":self.tx.input()});
        if self.tx.ty() == 0 {
            fields["gasPrice"] = json!(format!("{cap:#x}"));
        } else {
            fields["maxPriorityFeePerGas"] = json!(format!("{tip:#x}"));
            fields["maxFeePerGas"] = json!(format!("{cap:#x}"));
        }
        fields
    }

    pub(super) fn env(&self, tip: u128, cap: u128) -> RecoveredTxEnvelope {
        // Both constructors admit only legacy/type-2 calls with empty access lists.
        let tx = match &self.tx {
            TypedTransaction::Legacy(tx) => {
                let mut tx = tx.clone();
                tx.gas_price = cap;
                TxEnvelope::Legacy(tx)
            }
            TypedTransaction::Eip1559(tx) => {
                let mut tx = tx.clone();
                tx.max_fee_per_gas = cap;
                tx.max_priority_fee_per_gas = tip;
                TxEnvelope::Eip1559(tx)
            }
            _ => unreachable!("fee request constructors admit only legacy/type-2"),
        };
        Recovered::new_unchecked(tx, self.sender)
    }

    /// Signature bytes are solely an upper bound for DA encoding length. This
    /// envelope is never executed, recovered, proved, queued or submitted.
    fn sizing_bytes(&self, tip: u128, cap: u128) -> Result<Bytes, FeeQuoteError> {
        let mut tx = self.tx.clone();
        match &mut tx {
            TypedTransaction::Legacy(tx) => tx.gas_price = cap,
            TypedTransaction::Eip1559(tx) => {
                tx.max_priority_fee_per_gas = tip;
                tx.max_fee_per_gas = cap;
            }
            _ => return Err(FeeQuoteError::Unsupported("unsupported sizing envelope")),
        }
        Ok(tx
            .into_envelope(Signature::new(U256::MAX, U256::MAX, true))
            .encoded_2718()
            .into())
    }
}

/// Prepared network inputs; opaque to the HTTP front. Expensive synchronous
/// work must run through its bounded blocking worker, never on an async thread.
#[derive(Debug)]
pub struct PreparedL2FeeQuote {
    direction: crate::Direction,
    request: L2FeeRequest,
    rollup_id: u64,
    posting: PostingQuote,
    escrow: U256,
    endpoint: L2Endpoint,
    expires_at: u64,
}

impl<L2> Composer<L2>
where
    L2: BlockReader<Block = eez_primitives::Block, Header = Header>
        + StateProviderFactory
        + Send
        + Sync
        + 'static,
{
    /// Whether new outbound admission and final dispatch enforce the tariff.
    /// This does not attest to treasury realization of the configured conversion.
    pub fn enforces_l2_fee_tariff(&self) -> bool {
        self.inner.posting.collection.l2_to_l1_enabled
    }

    pub fn enforces_fee_tariff(&self, direction: crate::Direction) -> bool {
        match direction {
            crate::Direction::Inbound => self.inner.posting.collection.l1_refund.is_some(),
            crate::Direction::Outbound => self.enforces_l2_fee_tariff(),
        }
    }

    /// Pin the target and fee sample without signing or invoking a prover.
    pub async fn prepare_fee_quote(
        &self,
        direction: crate::Direction,
        rollup_id: u64,
        request: L2FeeRequest,
    ) -> Result<PreparedL2FeeQuote, FeeQuoteError> {
        let posting = &self.inner.posting;
        let policy = posting
            .collection
            .pricing
            .as_ref()
            .ok_or(FeeQuoteError::Disabled)?;
        let chain_id = match direction {
            crate::Direction::Inbound => {
                let refund = posting
                    .collection
                    .l1_refund
                    .as_ref()
                    .ok_or(FeeQuoteError::Disabled)?;
                if request.sender == refund.recipient {
                    return Err(FeeQuoteError::Unsupported(
                        "refund recipient cannot fund its own recovery",
                    ));
                }
                posting.ctx.l1_chain_id
            }
            crate::Direction::Outbound => posting.ctx.l2_chain_id,
        };
        if request.tx.chain_id() != Some(chain_id) || !self.inner.rollups.contains_key(&rollup_id) {
            return Err(FeeQuoteError::Invalid("wrong chain or rollup"));
        }
        let (sample, endpoint) = self.inner.rollups[&rollup_id]
            .l1_head
            .estimation_anchor()
            .ok_or(FeeQuoteError::Unavailable(
                "completed settlement snapshot unavailable",
            ))?;
        let issued = unix_now()?;
        if !policy.quote_eligible(request.sender, posting.ctx.l1_poster_signer.address()) {
            return Err(FeeQuoteError::Unsupported("excluded sender"));
        }
        let quote = posting
            .advisory_quote(sample, self.inner.emission.timing.l1_block_time().as_secs())
            .await
            .map_err(|e| unavailable("L1 pricing", e))?;
        let escrow = super::super::read_anchored_escrow(
            &posting.ctx.l1_provider,
            posting.registry,
            rollup_id,
            quote.quote.sample.hash,
        )
        .await
        .map_err(|e| unavailable("L1 escrow", e))?;
        Ok(PreparedL2FeeQuote {
            direction,
            request,
            rollup_id,
            posting: quote,
            escrow,
            endpoint,
            expires_at: issued.saturating_add(QUOTE_LIFETIME_SECONDS),
        })
    }

    /// Simulate a single unsigned transaction and price its whole settlement. The
    /// caller owns cancellation and must retain its work permit until return.
    /// Only disposable caches are mutated; no queue or chain writes occur.
    pub fn quote_signed_fee(
        &self,
        prepared: PreparedL2FeeQuote,
        cancelled: Arc<AtomicBool>,
    ) -> Result<Value, FeeQuoteError> {
        let budget = Arc::new(Budget::new(cancelled, 1));
        let mut snapshot = self.fee_snapshot(&prepared, &budget)?;
        let result = (|| {
            let (_, predecessors) = self.replay_quote_predecessors(
                &prepared,
                &mut snapshot,
                &budget,
                Some(prepared.request.tx.nonce()),
            )?;
            let result = self.quote_in_context(&prepared, &snapshot, &budget)?;
            self.validate_quote_predecessors(prepared.rollup_id, &predecessors)?;
            Ok(result)
        })();
        // A source mined during calculation can also cause a misleading error.
        // Revalidate failures as well as successful quotes before publishing them.
        self.validate_fee_context(&prepared, &snapshot.l2_parent)?;
        if let (Ok(document), Some(hash)) = (&result, prepared.request.signed_hash) {
            self.record_admitted_difficulty(hash, document);
        }
        result
    }

    fn validate_quote_predecessors(
        &self,
        rollup_id: u64,
        prefix: &[crate::held_pool::HeldTx],
    ) -> Result<(), FeeQuoteError> {
        let pool = &self.inner.rollups[&rollup_id].held_pool;
        if prefix.iter().any(|tx| !pool.owns(tx.hash)) {
            return Err(FeeQuoteError::Stale);
        }
        Ok(())
    }

    /// Pending L1 nonces require an owned contiguous prefix and complete native
    /// replay. No nonce or balance is fabricated to make a future source pass.
    /// Prefix work shares the original deadline, frame budget and worker permit.
    fn replay_quote_predecessors(
        &self,
        prepared: &PreparedL2FeeQuote,
        snapshot: &mut super::super::estimate::Snapshot,
        budget: &Arc<Budget>,
        requested: Option<u64>,
    ) -> Result<(u64, Vec<crate::held_pool::HeldTx>), FeeQuoteError> {
        let estimator = self
            .gas_estimator(prepared.rollup_id)
            .map_err(compact::estimate_error)?;
        let canonical = estimator
            .source_account(prepared.direction, snapshot, prepared.request.sender)
            .map_err(compact::estimate_error)?
            .nonce;
        if prepared.direction != crate::Direction::Inbound {
            if requested.unwrap_or(canonical) == canonical {
                return Ok((canonical, Vec::new()));
            }
            return Err(FeeQuoteError::Invalid(
                "queued L2 predecessors are outside the quote profile",
            ));
        }
        // Preserve an omitted nonce so the pool can select the first available
        // nonce and copy its owned predecessors under the same lock. Selecting
        // the canonical nonce here would reject bursts after their first send.
        let rollup = &self.inner.rollups[&prepared.rollup_id];
        let (nonce, prefix) = rollup
            .held_pool
            .quote_predecessors(
                prepared.request.sender,
                prepared.direction,
                canonical,
                requested,
                MAX_QUOTE_PREDECESSORS,
            )
            .map_err(|error| match error {
                crate::held_pool::QuotePrefixError::Invalid(message) => {
                    FeeQuoteError::Invalid(message)
                }
                crate::held_pool::QuotePrefixError::Composing => {
                    FeeQuoteError::Unavailable("queued predecessor is entering composition")
                }
            })?;
        if prefix.is_empty() {
            return Ok((nonce, prefix));
        }
        let operations = history_size(
            rollup.l2_provider.as_ref(),
            &snapshot.l2_parent,
            prepared.endpoint,
            self.inner.fee_recipient,
            self.inner.emission.max_blocks.saturating_sub(1),
            budget,
        )?;
        let maximum_blobs = self
            .remaining_posting_blob_allowance(prepared.posting.quote.target, 0)
            .map_err(|e| unavailable("blob allowance", e))?;
        for held in &prefix {
            budget.check()?;
            let mut raw = held.raw_tx.as_ref();
            let envelope = alloy_consensus::TxEnvelope::decode_2718(&mut raw)
                .map_err(|e| unavailable("queued source envelope", e))?;
            let request = L2FeeRequest::from_signed(&envelope)?;
            if !raw.is_empty()
                || keccak256(&held.raw_tx) != held.hash
                || request.sender != held.sender
                || request.tx.nonce() != held.nonce
                || request.tx.chain_id() != Some(prepared.posting.quote.chain_id)
            {
                return Err(FeeQuoteError::Unavailable("queued source identity changed"));
            }
            let cap = request.tx.max_fee_per_gas();
            let tip = request.tx.max_priority_fee_per_gas().unwrap_or(cap);
            estimator
                .advance_inbound(
                    snapshot,
                    request.env(tip, cap),
                    budget.deadline,
                    super::super::estimate::InboundPricing {
                        runtime: &self.inner.posting,
                        posting: &prepared.posting,
                        operations,
                        maximum_blobs,
                        budget: Arc::clone(budget),
                    },
                )
                .map_err(compact::estimate_error)?;
        }
        Ok((nonce, prefix))
    }

    fn fee_snapshot(
        &self,
        prepared: &PreparedL2FeeQuote,
        budget: &Budget,
    ) -> Result<super::super::estimate::Snapshot, FeeQuoteError> {
        let rollup = &self.inner.rollups[&prepared.rollup_id];
        let parent = advisory_parent(
            rollup.l2_provider.as_ref(),
            prepared.endpoint,
            self.inner.emission.max_blocks.saturating_sub(1),
            budget,
        )?;
        self.validate_fee_context(prepared, &parent)
            .map_err(|mut error| {
                if let FeeQuoteError::SourceSnapshot {
                    before_execution, ..
                } = &mut error
                {
                    *before_execution = true;
                }
                error
            })?;
        let source = self.inner.cross_chain.local.l2_entry.chain_provider();
        let best = source
            .headers
            .best_block_number()
            .map_err(|e| unavailable("L2 head", e))?;
        if prepared.direction == crate::Direction::Outbound && best > parent.number {
            let latest = source
                .headers
                .header_by_number(best)
                .map_err(|e| unavailable("L2 head", e))?
                .ok_or(FeeQuoteError::Unavailable("L2 head missing"))?;
            let current = source
                .provider
                .state_by_block_hash(latest.hash_slow())
                .map_err(|e| unavailable("pending source state", e))?;
            let pinned = source
                .provider
                .state_by_block_hash(parent.hash())
                .map_err(|e| unavailable("quote source state", e))?;
            let sender = prepared.request.sender;
            if current
                .account_nonce(&sender)
                .map_err(|e| unavailable("pending source nonce", e))?
                != pinned
                    .account_nonce(&sender)
                    .map_err(|e| unavailable("quote source nonce", e))?
            {
                return Err(FeeQuoteError::Unavailable(
                    "source nonce depends on unsettled state",
                ));
            }
            let to = prepared
                .request
                .tx
                .to()
                .ok_or(FeeQuoteError::Unsupported("contract creation"))?;
            if current
                .account_code(&to)
                .map_err(|e| unavailable("pending destination code", e))?
                != pinned
                    .account_code(&to)
                    .map_err(|e| unavailable("quote destination code", e))?
            {
                return Err(FeeQuoteError::Unavailable(
                    "destination code depends on unsettled state",
                ));
            }
        }
        self.gas_estimator(prepared.rollup_id)
            .map_err(compact::estimate_error)?
            .quote_snapshot(&prepared.posting, parent, prepared.endpoint)
            .map_err(compact::estimate_error)
    }

    /// Advisory freshness is bounded age and canonical ancestry, not equality
    /// with the latest height or a scheduling/ownership generation.
    fn validate_fee_context(
        &self,
        prepared: &PreparedL2FeeQuote,
        parent: &SealedHeader<Header>,
    ) -> Result<(), FeeQuoteError> {
        let l1 = self.inner.cross_chain.local.l1_entry.chain_provider();
        let l2 = self.inner.cross_chain.local.l2_entry.chain_provider();
        for (inbound_source, chain, number, hash, timestamp) in [
            (
                true,
                &l1,
                prepared.posting.parent.number,
                prepared.posting.quote.sample.hash,
                prepared.posting.parent.timestamp,
            ),
            (false, &l2, parent.number, parent.hash(), parent.timestamp),
        ] {
            if chain
                .headers
                .header_by_number(number)
                .map_err(|e| unavailable("snapshot canonicality", e))?
                .is_none_or(|header| header.hash_slow() != hash)
            {
                return Err(FeeQuoteError::Stale);
            }
            let best = chain
                .headers
                .best_block_number()
                .map_err(|e| unavailable("snapshot head", e))?;
            let latest = chain
                .headers
                .header_by_number(best)
                .map_err(|e| unavailable("snapshot age", e))?
                .ok_or(FeeQuoteError::Unavailable("snapshot head missing"))?;
            if inbound_source && prepared.direction == crate::Direction::Inbound {
                validate_source_nonce(
                    chain.provider.as_ref(),
                    prepared.request.sender,
                    L1BlockRef { number, hash },
                    L1BlockRef {
                        number: best,
                        hash: latest.hash_slow(),
                    },
                )?;
            }
            if latest.timestamp.saturating_sub(timestamp) > MAX_CONTEXT_AGE_SECONDS {
                return Err(FeeQuoteError::Unavailable("completed snapshot is too old"));
            }
        }
        if unix_now()?.saturating_sub(prepared.posting.parent.timestamp) > MAX_CONTEXT_AGE_SECONDS {
            return Err(FeeQuoteError::Unavailable("L1 fee sample is too old"));
        }
        Ok(())
    }

    fn quote_in_context(
        &self,
        prepared: &PreparedL2FeeQuote,
        snapshot: &super::super::estimate::Snapshot,
        budget: &Arc<Budget>,
    ) -> Result<Value, FeeQuoteError> {
        match prepared.direction {
            crate::Direction::Inbound => self.quote_l1_fee_in_context(prepared, snapshot, budget),
            crate::Direction::Outbound => self.quote_l2_fee_in_context(prepared, snapshot, budget),
        }
    }

    fn quote_l2_fee_in_context(
        &self,
        prepared: &PreparedL2FeeQuote,
        snapshot: &super::super::estimate::Snapshot,
        budget: &Arc<Budget>,
    ) -> Result<Value, FeeQuoteError> {
        let PreparedL2FeeQuote {
            request,
            rollup_id,
            posting,
            escrow,
            endpoint,
            expires_at,
            ..
        } = prepared;
        let rollup_id = *rollup_id;
        let escrow = *escrow;
        let endpoint = *endpoint;
        let runtime = &self.inner.posting;
        let policy = runtime
            .collection
            .pricing
            .as_ref()
            .ok_or(FeeQuoteError::Disabled)?;
        let rollup = self
            .inner
            .rollups
            .get(&rollup_id)
            .ok_or(FeeQuoteError::Invalid("unknown rollup"))?;
        let cc = &self.inner.cross_chain;
        let gas_estimator = self
            .gas_estimator(rollup_id)
            .map_err(compact::estimate_error)?;
        let parent = snapshot.l2_parent.clone();
        let terminal_number = parent
            .number
            .checked_add(1)
            .ok_or(FeeQuoteError::Limit("L2 height overflow"))?;
        self.inner
            .emission
            .checked_window_span(endpoint.number, terminal_number)
            .map_err(|e| unavailable("settlement history capacity", e))?;
        let operations = history_size(
            rollup.l2_provider.as_ref(),
            &parent,
            endpoint,
            self.inner.fee_recipient,
            self.inner.emission.max_blocks.saturating_sub(1),
            budget,
        )?;
        let timestamp = snapshot.l2_timestamp;
        let maximum_blobs = self
            .remaining_posting_blob_allowance(posting.quote.target, 0)
            .map_err(|e| unavailable("blob allowance", e))?;
        let BundleTarget::Exact {
            block: target_block,
            timestamp: target_timestamp,
        } = posting.quote.target
        else {
            return Err(FeeQuoteError::Unavailable("unresolved target"));
        };
        let issued = unix_now()?;
        let expiry = *expires_at;
        let document = |tip, cap, estimate: Value| {
            let transaction = request.fields(tip, cap);
            let mut request_fields = transaction.clone();
            request_fields
                .as_object_mut()
                .expect("constructed object")
                .remove("maxFeePerGas");
            request_fields
                .as_object_mut()
                .expect("constructed object")
                .remove("maxPriorityFeePerGas");
            request_fields
                .as_object_mut()
                .expect("constructed object")
                .remove("gasPrice");
            json!({
                "version":1, "mode":"advisory", "request":request_fields, "requestHash":keccak256(request_fields.to_string()), "transaction":transaction,
                "issuedAt":issued, "expiresAt":expiry, "policy":policy.details(),
                "context":{"rollupId":rollup_id, "l1ChainId":runtime.ctx.l1_chain_id, "l2ChainId":runtime.ctx.l2_chain_id,
                    "l1ParentHash":posting.quote.sample.hash, "l1ParentNumber":posting.quote.sample.number,
                    "l1TargetNumber":target_block, "l1TargetTimestamp":target_timestamp,
                    "l2ParentHash":parent.hash(), "l2ParentNumber":parent.number, "l2Timestamp":timestamp,
                    "settledL2Hash":endpoint.hash, "settledL2Number":endpoint.number},
                "estimate":estimate
            })
        };
        let mut tip = if request.signed_fees {
            request
                .tx
                .max_priority_fee_per_gas()
                .unwrap_or_else(|| request.tx.max_fee_per_gas())
        } else {
            0
        };
        let mut settlement = super::settlement::Estimator::new(runtime, posting);
        for iteration in 1..=MAX_ITERATIONS {
            budget.check()?;
            // Gas and fee probes use the same recorded choice even if fresh
            // L1 evidence arrives while the fixed-point calculation is running.
            let mut draft = gas_estimator
                .l2_draft(snapshot)
                .map_err(compact::estimate_error)?;
            let base = draft.base_fee();
            let cap = if request.signed_fees {
                request.tx.max_fee_per_gas()
            } else {
                request.quoted_fee_cap(
                    u128::from(base),
                    tip,
                    self.inner.posting.collection.quote_base_fee_percent,
                )?
            };
            let effective_tip = tip.min(cap.checked_sub(u128::from(base)).ok_or(
                FeeQuoteError::SourceFeeCap {
                    cap,
                    base: u128::from(base),
                    chain_id: runtime.ctx.l2_chain_id,
                },
            )?);
            let tx_env = request.env(tip, cap);
            let mut fork = draft
                .fork()
                .map_err(|e| unavailable("L2 simulation state", e))?;
            let (sim_state, sim_env) = fork.state_and_env();
            let sim_env = sim_env.clone();
            let l2 = cc.local.l2_entry.isolated(parent.hash(), sim_env.clone());
            let l1 = cc
                .local
                .l1_entry
                .isolated(posting.quote.sample.hash, posting.env.clone());
            let slot = L1SlotState {
                anchor: SealedHeader::new(posting.parent.clone(), posting.quote.sample.hash),
                cache: Default::default(),
                posting: Some((
                    posting.env.clone(),
                    runtime.ctx.l1_poster_signer.address(),
                    posting.quote.estimated_effective_gas_price,
                )),
            };
            let session = L1TargetSession::new(&slot, Arc::clone(&l1))
                .map_err(|e| unavailable("L1 session", e))?;
            let mut rollups = HashMap::new();
            for (id, client) in [
                (RollupId::MAINNET, l1),
                (RollupId(rollup_id), Arc::clone(&l2)),
            ] {
                let (_, config) = cc
                    .rollups
                    .get(&id)
                    .ok_or(FeeQuoteError::Unavailable("rollup wiring"))?;
                rollups.insert(
                    id,
                    eez_protocol::composition::Rollup {
                        client: Arc::new(BoundedClient {
                            client,
                            budget: Arc::clone(budget),
                        }),
                        session: None,
                        config: config.clone(),
                    },
                );
            }
            let mut builder = CompositionBuilder::new(RollupId(rollup_id), rollups).with_sessions(
                HashMap::from([(
                    RollupId::MAINNET,
                    Box::new(BoundedSession {
                        inner: Box::new(session),
                        budget: Arc::clone(budget),
                    }) as Box<dyn TargetExecutionSession + Send>,
                )]),
            );
            // Retain typed balance conditions from validation. This isolated
            // quote reports them to its caller; it never queues or retries work.
            let difficulty_scope = self.difficulty_scope();
            let simulated = l2.simulate_source_env_on(
                tx_env.clone().map(eez_evm::EezEvmTx::Ethereum),
                &mut builder,
                sim_state,
                sim_env,
                true,
            );
            let observation = difficulty_scope.map(crate::difficulty::Scope::finish);
            budget.check()?;
            let simulated =
                simulated.map_err(|e| source_simulation_error(runtime.ctx.l2_chain_id, e))?;
            if !simulated.success {
                return Err(FeeQuoteError::execution(
                    "source validation or execution failed",
                    "source_execution",
                    EstimateError::Revert(simulated.output),
                ));
            }
            if builder.recorded_count() == 0 {
                let outcome = draft
                    .preview_unsigned(tx_env.map(eez_evm::EezEvmTx::Ethereum))
                    .map_err(|e| unavailable("ordinary L2 replay", e))?;
                if !outcome.success {
                    return Err(FeeQuoteError::execution(
                        "ordinary L2 replay reverted",
                        "native_replay",
                        EstimateError::Revert(outcome.output),
                    ));
                }
                if outcome.output != simulated.output {
                    return Err(FeeQuoteError::execution(
                        "ordinary L2 replay output changed",
                        "native_replay",
                        EstimateError::Effects("ordinary replay output changed".into()),
                    ));
                }
                return Ok(document(
                    tip,
                    cap,
                    json!({
                        "basis":"ordinary_l2", "sourceGasUsed":outcome.gas_used,
                        "l2BaseFeePerGas":base.to_string(), "iterations":iteration,
                        "requiredL2Tip":"0", "grossL2Tip":(U256::from(effective_tip)*U256::from(outcome.gas_used)).to_string(),
                        "qualifiedRecoveryL1":null
                    }),
                ));
            }
            let composition = builder
                .finalize()
                .map_err(|e| unavailable("unsupported composition", e))?;
            let raw_size = request.sizing_bytes(tip, cap)?;
            let (group, l1_entries) = outbound_group(&composition, rollup_id, raw_size.clone())?;
            let l1_target = composition
                .targets
                .iter()
                .find(|target| target.rollup_id.is_mainnet())
                .ok_or(FeeQuoteError::Unsupported("missing L1 target"))?;
            let sources = group
                .effects
                .iter()
                .map(|effect| &effect.source_entry)
                .collect::<Vec<_>>();
            // Match admission: failed calls still need funding to reproduce their result.
            let required_escrow = l1_entries
                .iter()
                .zip(&l1_target.entry_traces)
                .try_fold(U256::ZERO, |total, (entry, trace)| {
                    eez_protocol::entries::project_outbound_value(
                        entry,
                        trace,
                        &sources,
                        eez_protocol::RollupId(rollup_id),
                    )
                    .ok()
                    .and_then(|value| total.checked_add(value.l2_to_l1_executed_value))
                })
                .ok_or(FeeQuoteError::Unsupported("withdrawal shape"))?;
            if required_escrow > escrow {
                return Err(FeeQuoteError::Unavailable("insufficient L1 escrow"));
            }
            let pairs = eez_protocol::system_tx::build_cross_chain_sync_groups(
                std::slice::from_ref(&group),
                &[],
                &SystemTxContext {
                    eezl2_address: runtime.ctx.eezl2_address,
                    l2_chain_id: runtime.ctx.l2_chain_id,
                    this_rollup_id: rollup_id,
                },
            )
            .map_err(|e| unavailable("native group", e))?;
            // Price the same replay that validates the composed effects. A
            // separate final probe would repeat composition, table setup and
            // source execution at exactly these fees and this snapshot.
            let mut native = draft
                .fork()
                .map_err(|e| unavailable("native L2 replay state", e))?;
            let remaining = native.remaining_gas();
            let mut observer = super::super::posting::EffectInspector::for_actions(
                runtime.ctx.eezl2_address,
                rollup_id,
                0,
                eez_protocol::EEZL2_AUTHORIZED_PROXIES_SLOT,
                &composition.actions,
            )
            .map_err(|e| unavailable("native effect inspector", e))?;
            let mut source_gas = None;
            let mut source_output_matches = false;
            let mut logs = Vec::new();
            for plan in eez_protocol::system_tx::interleave_sync_block_txs(&pairs) {
                let raw = native
                    .encode_plan(&plan, B256::ZERO)
                    .map_err(|e| unavailable("native gas position", e))?;
                budget.check()?;
                let is_source = raw == raw_size;
                let outcome = if is_source {
                    if source_gas.is_some() {
                        return Err(FeeQuoteError::Unsupported("duplicate source"));
                    }
                    native.execute_unsigned(
                        tx_env.clone().map(eez_evm::EezEvmTx::Ethereum),
                        &mut observer,
                    )
                } else if raw.first() == Some(&eez_primitives::SYSTEM_TX_TYPE) {
                    if source_gas.is_some() {
                        native.execute_committed_inspected(&raw, &mut observer)
                    } else {
                        native.execute_committed(&raw)
                    }
                } else {
                    return Err(FeeQuoteError::Unsupported("unexpected group member"));
                }
                .map_err(|e| unavailable("native L2 replay", e))?;
                if !outcome.success {
                    return Err(FeeQuoteError::execution(
                        "native L2 replay reverted",
                        "native_replay",
                        EstimateError::Revert(outcome.output),
                    ));
                }
                if is_source {
                    source_gas = Some(outcome.gas_used);
                    source_output_matches = outcome.output == simulated.output;
                }
                if source_gas.is_some() {
                    logs.extend(outcome.logs);
                }
            }
            let effects_error = |error| {
                FeeQuoteError::execution(
                    "native L2 replay differs from composition",
                    "native_replay",
                    EstimateError::Effects(error),
                )
            };
            let calls_match = observer
                .verify()
                .map_err(|error| effects_error(error.to_string()));
            let observed = eez_protocol::outbound_gate::observations_from_logs(
                &logs,
                runtime.ctx.eezl2_address,
            );
            let hashes_match = eez_protocol::outbound_gate::verify_expected_outbound_hashes(
                &composition.source.outbound_event_hashes,
                &observed,
            )
            .map_err(effects_error);
            let gas = source_gas
                .filter(|gas| *gas > 0)
                .ok_or(FeeQuoteError::Unavailable("source gas"))?;
            let native_gas = remaining - native.remaining_gas() - gas;
            let semantic = eez_protocol::blob_semantics::SemanticTransaction {
                operations_version: Default::default(),
                origin_chain: RollupId(rollup_id),
                tx_data: raw_size,
                actions: composition.actions.clone(),
            };
            let semantics =
                Self::cross_chain_da_overhead(rollup_id, std::slice::from_ref(&semantic))
                    .map_err(|e| unavailable("semantic DA", e))?
                    .semantic_bytes;
            let da = da_estimate(
                operations,
                semantics,
                self.inner.fee_recipient,
                maximum_blobs,
            )?;
            let da_bytes = da.bytes;
            if da_bytes > MAX_DA_BYTES {
                return Err(FeeQuoteError::Limit("DA bytes"));
            }
            let blobs = da.blobs;
            let traces = &composition
                .targets
                .iter()
                .find(|target| target.rollup_id.is_mainnet())
                .ok_or(FeeQuoteError::Unsupported("no L1 settlement traces"))?
                .entry_traces;
            budget.check()?;
            let (l1_gas, cost, payment) =
                settlement.measured_payment(super::settlement::SettlementInput {
                    rollup_id,
                    settled_root: endpoint.hash,
                    entries: l1_entries,
                    traces,
                    groups: &[group],
                    semantics: &[semantic],
                    blobs,
                })?;
            let difficulty = self.assess_difficulty(observation, posting.quote.sample.hash)?;
            let payment = self.difficulty_payment(payment, difficulty.as_ref())?;
            let next_tip = required_tip(
                if request.signed_fees {
                    payment.minimum_l2
                } else {
                    payment.l2
                },
                gas,
            )?;
            if next_tip > effective_tip {
                if request.signed_fees {
                    return Err(FeeQuoteError::Underfunded(Box::new(
                        crate::FundingDiagnostic::measured(
                            posting.quote,
                            L1BlockRef {
                                number: parent.number,
                                hash: parent.hash(),
                            },
                            runtime.ctx.l2_chain_id,
                            payment.minimum_l2,
                            U256::from(effective_tip) * U256::from(gas),
                            gas,
                            u128::from(base),
                        ),
                    )));
                }
                tip = next_tip;
                continue;
            }
            // A provisional price may take a different path. As with the old
            // final probe, require matching effects at the converged price.
            calls_match?;
            hashes_match?;
            if !source_output_matches {
                return Err(effects_error(
                    "native source output differs from composition".into(),
                ));
            }
            budget.check()?;
            if unix_now()? >= expiry {
                return Err(FeeQuoteError::Stale);
            }
            self.validate_fee_context(prepared, &parent)?;
            return Ok(self.with_difficulty(document(
                tip,
                cap,
                json!({"basis":"isolated_native_l2_and_l1_settlement", "proof":"metered_assumed_valid", "iterations":iteration,
                    "sourceGasUsed":gas, "nativeL2GasUsed":native_gas, "l2BaseFeePerGas":base.to_string(),
                    "l1Gas":l1_gas, "l1SettlementReuses":settlement.reuses(), "l1TargetGas":l1_target_gas(&composition.actions), "blobs":blobs, "daBytes":da_bytes, "historyDeferred":da.history_deferred,
                    "l1PriorityFeePerGas":posting.quote.max_priority_fee_per_gas.to_string(),
                    "l1ExecutionPrice":posting.quote.estimated_effective_gas_price.to_string(), "l1BlobPrice":posting.quote.estimated_blob_gas_price.to_string(),
                    "l1ExecutionCost":cost.execution.to_string(), "l1BlobCost":cost.blobs.to_string(), "l1PostingCost":cost.total.to_string(),
                    "l1Subtotal":payment.subtotal.to_string(), "l1Risk":payment.risk.to_string(), "l1Profit":payment.profit.to_string(),
                    "requiredL1":payment.l1.to_string(), "requiredL2Tip":payment.l2.to_string(), "grossL2Tip":(U256::from(effective_tip)*U256::from(gas)).to_string(),
                    "minimumL1":payment.minimum_l1.to_string(), "minimumL2Tip":payment.minimum_l2.to_string(),
                    "qualifiedRecoveryL1":null}),
            ), difficulty.as_ref()));
        }
        Err(FeeQuoteError::Limit(
            "fee-dependent execution did not converge in four simulations",
        ))
    }
}

impl<L2> Composer<L2>
where
    L2: BlockReader<Block = eez_primitives::Block, Header = Header>
        + StateProviderFactory
        + Send
        + Sync
        + 'static,
{
    /// Open request-local L1 evidence collection when the experimental
    /// difficulty assessment is enabled.
    pub(super) fn difficulty_scope(&self) -> Option<crate::difficulty::Scope> {
        self.inner
            .difficulty
            .as_ref()
            .map(|_| crate::difficulty::Scope::begin(self.inner.posting.ctx.l1_chain_id))
    }

    /// Judge the observed L1 execution against the warm window, reading the
    /// whitelist (implementations, registered proxies) at the quote's L1 state.
    pub(super) fn assess_difficulty(
        &self,
        observation: Option<crate::difficulty::Observation>,
        l1_hash: B256,
    ) -> Result<Option<crate::difficulty::Difficulty>, FeeQuoteError> {
        let (Some(tracker), Some(observation)) = (&self.inner.difficulty, observation) else {
            return Ok(None);
        };
        let state = self
            .inner
            .posting
            .chain
            .provider
            .state_by_block_hash(l1_hash)
            .map_err(|e| unavailable("difficulty state", e))?;
        let read = |address: Address, slot: B256| state.storage(address, slot).ok().flatten();
        let difficulty = tracker.assess(&observation, &read);
        tracing::debug!(
            tier = difficulty.tier.as_str(),
            score = difficulty.score,
            warm_slots = difficulty.warm_slots,
            opcode_sites = difficulty.opcodes.len(),
            "cross-chain request difficulty assessed"
        );
        Ok(Some(difficulty))
    }

    /// Apply the difficulty premium to every required amount, so the quoted
    /// payment and the signed-admission minimum scale together.
    pub(super) fn difficulty_payment(
        &self,
        payment: super::pricing::RequiredPayment,
        difficulty: Option<&crate::difficulty::Difficulty>,
    ) -> Result<super::pricing::RequiredPayment, FeeQuoteError> {
        premium_payment(self.inner.difficulty.as_deref(), payment, difficulty)
    }

    /// L1-origin counterpart of [`Self::difficulty_payment`].
    pub(super) fn difficulty_l1_payment(
        &self,
        payment: super::pricing::RequiredL1Payment,
        difficulty: Option<&crate::difficulty::Difficulty>,
    ) -> Result<super::pricing::RequiredL1Payment, FeeQuoteError> {
        premium_l1_payment(self.inner.difficulty.as_deref(), payment, difficulty)
    }

    /// Add `estimate.difficulty` only when the feature is enabled and the
    /// request executed on L1, so disabled responses are unchanged.
    pub(super) fn with_difficulty(
        &self,
        mut document: Value,
        difficulty: Option<&crate::difficulty::Difficulty>,
    ) -> Value {
        if let (Some(tracker), Some(difficulty)) = (&self.inner.difficulty, difficulty) {
            document["estimate"]["difficulty"] = difficulty.json(tracker.config().fee_percent);
        }
        document
    }

    /// Signed admission records the verdict its fee already paid for, so
    /// composition can order without re-simulating.
    fn record_admitted_difficulty(&self, hash: B256, document: &Value) {
        let Some(tracker) = &self.inner.difficulty else {
            return;
        };
        let score = document["estimate"]["difficulty"]["score"]
            .as_u64()
            .and_then(|score| u32::try_from(score).ok())
            .unwrap_or(0);
        tracker.record_score(hash, score);
    }
}

/// Scale the required L2-origin payment for a difficult request: the quoted
/// (`l1`, `l2`) and admission (`minimum_*`) amounts use the same multiplier.
pub(super) fn premium_payment(
    tracker: Option<&crate::difficulty::DifficultyTracker>,
    mut payment: super::pricing::RequiredPayment,
    difficulty: Option<&crate::difficulty::Difficulty>,
) -> Result<super::pricing::RequiredPayment, FeeQuoteError> {
    let (Some(tracker), Some(difficulty)) = (tracker, difficulty) else {
        return Ok(payment);
    };
    for amount in [
        &mut payment.l1,
        &mut payment.l2,
        &mut payment.minimum_l1,
        &mut payment.minimum_l2,
    ] {
        *amount = tracker
            .premium(difficulty, *amount)
            .ok_or(FeeQuoteError::Limit("difficulty premium overflow"))?;
    }
    Ok(payment)
}

/// L1-origin counterpart of [`premium_payment`].
pub(super) fn premium_l1_payment(
    tracker: Option<&crate::difficulty::DifficultyTracker>,
    mut payment: super::pricing::RequiredL1Payment,
    difficulty: Option<&crate::difficulty::Difficulty>,
) -> Result<super::pricing::RequiredL1Payment, FeeQuoteError> {
    let (Some(tracker), Some(difficulty)) = (tracker, difficulty) else {
        return Ok(payment);
    };
    for amount in [&mut payment.l1, &mut payment.minimum_l1] {
        *amount = tracker
            .premium(difficulty, *amount)
            .ok_or(FeeQuoteError::Limit("difficulty premium overflow"))?;
    }
    Ok(payment)
}

/// Blob pricing for a complete candidate; actual encoding/admission remains authoritative.
pub(in crate::composer) struct DaEstimate {
    /// Complete unsplit range, including ordinary history.
    pub bytes: usize,
    pub blobs: usize,
    pub history_deferred: bool,
}

pub(in crate::composer) fn da_estimate(
    operations: usize,
    semantics: usize,
    beneficiary: Address,
    maximum_blobs: usize,
) -> Result<DaEstimate, FeeQuoteError> {
    let terminal = PayloadSizer::run(&BlockRun {
        blocks: 1,
        beneficiary,
        extra_data: eez_driver::BUILDER_EXTRA_DATA,
        transactions: &[],
    })
    .and_then(|size| size.encoded_len())
    .map_err(|e| unavailable("terminal sizing", e))?;
    let bytes = eez_blob_codec::native_stream_len(operations, semantics)
        .map_err(|e| unavailable("native DA", e))?;
    let terminal_bytes = eez_blob_codec::native_stream_len(terminal, semantics)
        .map_err(|e| unavailable("terminal DA", e))?;
    if terminal_bytes
        .div_ceil(eez_blob_codec::DATA_BYTES_PER_BLOB)
        .max(1)
        > maximum_blobs
    {
        return Err(FeeQuoteError::Limit("blob allowance"));
    }
    let required = bytes.div_ceil(eez_blob_codec::DATA_BYTES_PER_BLOB).max(1);
    let history_deferred = required > maximum_blobs;
    // Posting retains the group and settles a historical predecessor first.
    // Reserve the full allowed post, rather than guessing the residual history
    // or pricing an impossible oversized transaction. This sizes fees only;
    // canonical history, encoded payloads and final admission are unchanged.
    let blobs = required.min(maximum_blobs);
    Ok(DaEstimate {
        bytes,
        blobs,
        history_deferred,
    })
}

/// Head advancement alone is harmless for an advisory quote. A consumed source
/// nonce is different: prefix selection and EVM execution must move together to
/// a new completed snapshot. Read both accounts by hash, never by a moving tag.
fn validate_source_nonce(
    provider: &dyn crate::local::provider::StateSnapshotProvider,
    sender: Address,
    sampled: L1BlockRef,
    current: L1BlockRef,
) -> Result<(), FeeQuoteError> {
    if sampled == current {
        return Ok(());
    }
    let nonce = |block: L1BlockRef| {
        provider
            .state_by_block_hash(block.hash)
            .and_then(|state| state.account_nonce(&sender))
            .map(Option::unwrap_or_default)
            .map_err(|e| unavailable("L1 source nonce freshness", e))
    };
    let sampled_nonce = nonce(sampled)?;
    let current_nonce = nonce(current)?;
    if sampled_nonce != current_nonce {
        return Err(FeeQuoteError::SourceSnapshot {
            sampled,
            current,
            sampled_nonce,
            current_nonce,
            before_execution: false,
        });
    }
    Ok(())
}

fn unix_now() -> Result<u64, FeeQuoteError> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|time| time.as_secs())
        .map_err(|_| FeeQuoteError::Unavailable("clock"))
}

pub(in crate::composer) fn tariff_history_size<L2: BlockReader<Header = Header>>(
    provider: &L2,
    parent: &SealedHeader<Header>,
    endpoint: L2Endpoint,
    beneficiary: Address,
    max_history: u64,
) -> Result<usize, FeeQuoteError> {
    history_size(
        provider,
        parent,
        endpoint,
        beneficiary,
        max_history,
        &Budget::new(Arc::new(AtomicBool::new(false)), 1),
    )
}

fn required_tip(cost: U256, gas: u64) -> Result<u128, FeeQuoteError> {
    if gas == 0 {
        return Err(FeeQuoteError::Unavailable("zero source gas"));
    }
    u128::try_from(cost.div_ceil(U256::from(gas)))
        .map_err(|_| FeeQuoteError::Limit("priority fee exceeds u128"))
}

/// Retain ordinary history, but never price a new independent request on top
/// of native effects whose L1 settlement has not been reconciled. Those effects
/// can disappear. Stopping before them preserves their users' queue ownership
/// and lets unrelated users quote against a consistent older state.
fn advisory_parent<L2: BlockReader<Header = Header>>(
    provider: &L2,
    endpoint: L2Endpoint,
    max_history: u64,
    budget: &Budget,
) -> Result<SealedHeader<Header>, FeeQuoteError> {
    let number = provider
        .best_block_number()
        .map_err(|e| unavailable("L2 head", e))?;
    let mut parent = SealedHeader::seal_slow(
        provider
            .header_by_number(endpoint.number)
            .map_err(|e| unavailable("L2 endpoint", e))?
            .ok_or(FeeQuoteError::Unavailable("L2 endpoint"))?,
    );
    if number < endpoint.number || parent.hash() != endpoint.hash {
        return Err(FeeQuoteError::Stale);
    }
    // Walk forward and stop at the first native block. A long speculative
    // suffix must not exhaust the budget for a short, usable ordinary prefix.
    // Read at most max_history + 1 blocks, allowing the next block to be native.
    while parent.number < number {
        budget.check()?;
        let height = parent.number + 1;
        let header = provider
            .header_by_number(height)
            .map_err(|e| unavailable("quote history", e))?
            .ok_or(FeeQuoteError::Unavailable("quote history missing"))?;
        if header.number != height || header.parent_hash != parent.hash() {
            return Err(FeeQuoteError::Stale);
        }
        let hash = header.hash_slow();
        let block = provider
            .find_block_by_hash(hash, BlockSource::Any)
            .map_err(|e| unavailable("quote history", e))?
            .ok_or(FeeQuoteError::Unavailable("quote history missing"))?;
        if block.header().hash_slow() != hash {
            return Err(FeeQuoteError::Stale);
        }
        for tx in block.body().transactions() {
            if tx.ty() == eez_primitives::SYSTEM_TX_TYPE
                || (!eez_primitives::is_native_type(tx.ty())
                    && tx
                        .recover_signer()
                        .map_err(|e| unavailable("history signer", e))?
                        == eez_primitives::SYSTEM_ADDRESS)
            {
                return Ok(parent);
            }
        }
        if height - endpoint.number > max_history {
            return Err(FeeQuoteError::Limit(
                "ordinary history exceeds posting window",
            ));
        }
        parent = SealedHeader::new(header, hash);
    }
    Ok(parent)
}

fn history_size<L2: BlockReader<Header = Header>>(
    provider: &L2,
    parent: &SealedHeader<Header>,
    endpoint: L2Endpoint,
    beneficiary: Address,
    max_history: u64,
    budget: &Budget,
) -> Result<usize, FeeQuoteError> {
    if endpoint.number > parent.number {
        return Err(FeeQuoteError::Stale);
    }
    if parent.number - endpoint.number > max_history {
        return Err(FeeQuoteError::Limit(
            "ordinary history exceeds posting window",
        ));
    }
    let mut hash = parent.hash();
    let mut history = Vec::new();
    let mut raw_bytes = 0_usize;
    for number in (endpoint.number + 1..=parent.number).rev() {
        budget.check()?;
        let block = provider
            .find_block_by_hash(hash, BlockSource::Any)
            .map_err(|e| unavailable("history lookup", e))?
            .ok_or(FeeQuoteError::Unavailable("missing history"))?;
        if block.header().number != number || block.header().hash_slow() != hash {
            return Err(FeeQuoteError::Stale);
        }
        let mut txs = Vec::new();
        for tx in block.body().transactions() {
            if tx.ty() == eez_primitives::SYSTEM_TX_TYPE
                || (!eez_primitives::is_native_type(tx.ty())
                    && tx
                        .recover_signer()
                        .map_err(|e| unavailable("history signer", e))?
                        == eez_primitives::SYSTEM_ADDRESS)
            {
                return Err(FeeQuoteError::Unavailable(
                    "unsettled native history requires reconciliation",
                ));
            }
            let raw = tx.encoded_2718();
            raw_bytes = raw_bytes
                .checked_add(raw.len())
                .ok_or(FeeQuoteError::Limit("history bytes"))?;
            if raw_bytes > MAX_DA_BYTES {
                return Err(FeeQuoteError::Limit("history bytes"));
            }
            txs.push(Bytes::from(raw));
        }
        history.push(
            PayloadSizer::run(&BlockRun {
                blocks: 1,
                beneficiary: block.header().beneficiary,
                extra_data: &block.header().extra_data,
                transactions: &txs,
            })
            .map_err(|e| unavailable("history encoding", e))?,
        );
        hash = block.header().parent_hash;
    }
    if hash != endpoint.hash {
        return Err(FeeQuoteError::Stale);
    }
    let mut size = PayloadSizer::default();
    for entry in history.iter().rev() {
        size = size
            .combine(entry)
            .map_err(|e| unavailable("history sizing", e))?;
    }
    let terminal = PayloadSizer::run(&BlockRun {
        blocks: 1,
        beneficiary,
        extra_data: eez_driver::BUILDER_EXTRA_DATA,
        transactions: &[],
    })
    .map_err(|e| unavailable("terminal sizing", e))?;
    size.combine(&terminal)
        .and_then(|size| size.encoded_len())
        .map_err(|e| unavailable("operations sizing", e))
}

fn outbound_group(
    composition: &eez_protocol::Composition,
    rollup_id: u64,
    raw: Bytes,
) -> Result<(OutboundSyncGroup, &[eez_protocol::abi::ExecutionEntrySol]), FeeQuoteError> {
    if composition
        .targets
        .iter()
        .any(|t| !t.rollup_id.is_mainnet() && t.rollup_id.0 != rollup_id)
    {
        return Err(FeeQuoteError::Unsupported("foreign rollup"));
    }
    let entries = &composition
        .targets
        .iter()
        .find(|t| t.rollup_id.is_mainnet())
        .ok_or(FeeQuoteError::Unsupported("no L1 execution"))?
        .batch
        .entries;
    if entries.is_empty() {
        return Err(FeeQuoteError::Unsupported("no L1 settlement entries"));
    }
    let source = &composition.source;
    eez_protocol::system_tx::outbound_settlement_source_counts(
        entries,
        [(
            source.batch.entries.len() + source.l2_static_entries.len(),
            !source.l2_static_entries.is_empty(),
        )]
        .into_iter(),
    )
    .map_err(|e| unavailable("settlement roots", e))?;
    let mut effects = source
        .batch
        .entries
        .iter()
        .cloned()
        .map(|entry| OutboundSyncEffect {
            source_entry: OutboundSourceEntry::Mutable(entry),
        })
        .collect::<Vec<_>>();
    effects.extend(
        source
            .l2_static_entries
            .iter()
            .cloned()
            .map(|entry| OutboundSyncEffect {
                source_entry: OutboundSourceEntry::Static(entry),
            }),
    );
    Ok((
        OutboundSyncGroup {
            effects,
            user_tx: raw,
        },
        entries,
    ))
}

pub(in crate::composer) struct Budget {
    cancelled: Arc<AtomicBool>,
    deadline: Instant,
    frames: AtomicUsize,
    frame_limit: usize,
    depth: AtomicUsize,
    exhausted: AtomicBool,
}
impl Budget {
    fn new(cancelled: Arc<AtomicBool>, transaction_types: usize) -> Self {
        // CompactFeeRequest::parse admits one or two distinct types. Signed
        // admission and history-only callers always request one. Keep one
        // aggregate budget: iterations and predecessor replay never reset it.
        assert!(
            (1..=2).contains(&transaction_types),
            "validated quote type count"
        );
        Self {
            cancelled,
            deadline: Instant::now() + Duration::from_secs(10),
            frames: AtomicUsize::new(0),
            frame_limit: MAX_FRAMES_PER_TYPE * transaction_types,
            depth: AtomicUsize::new(0),
            exhausted: AtomicBool::new(false),
        }
    }
    fn check(&self) -> Result<(), FeeQuoteError> {
        if self.cancelled.load(Ordering::Relaxed) || Instant::now() >= self.deadline {
            return Err(FeeQuoteError::Limit("cancelled or timed out"));
        }
        if self.exhausted.load(Ordering::Relaxed) {
            return Err(FeeQuoteError::Limit("nested frame budget"));
        }
        Ok(())
    }
    fn executor_check(&self) -> ExecutorResult<()> {
        self.check()
            .map_err(|e| ExecutorErrorKind::Unavailable(e.to_string()).into())
    }
}
pub(in crate::composer) fn bounded_client(
    client: Arc<LocalChainClient>,
    budget: Arc<Budget>,
) -> Arc<dyn ChainClient> {
    Arc::new(BoundedClient { client, budget })
}
pub(in crate::composer) fn bounded_session(
    inner: Box<dyn TargetExecutionSession + Send>,
    budget: Arc<Budget>,
) -> Box<dyn TargetExecutionSession + Send> {
    Box::new(BoundedSession { inner, budget })
}

struct BoundedClient {
    client: Arc<LocalChainClient>,
    budget: Arc<Budget>,
}
impl ChainClient for BoundedClient {
    fn begin_execution_session(&self) -> ExecutorResult<Box<dyn TargetExecutionSession + Send>> {
        self.budget.executor_check()?;
        Ok(Box::new(BoundedSession {
            inner: self.client.begin_execution_session()?,
            budget: Arc::clone(&self.budget),
        }))
    }
}
struct BoundedSession {
    inner: Box<dyn TargetExecutionSession + Send>,
    budget: Arc<Budget>,
}
impl TargetExecutionSession for BoundedSession {
    fn execute(
        &mut self,
        req: ExecutionRequest,
        dispatcher: &mut CompositionBuilder,
    ) -> ExecutorResult<eez_protocol::ExecutionOutcome> {
        self.budget.executor_check()?;
        if self.budget.frames.fetch_add(1, Ordering::Relaxed) >= self.budget.frame_limit
            || self.budget.depth.load(Ordering::Relaxed) >= MAX_DEPTH
        {
            self.budget.exhausted.store(true, Ordering::Relaxed);
            return Err(ExecutorErrorKind::Unavailable("quote nested frame budget".into()).into());
        }
        self.budget.depth.fetch_add(1, Ordering::Relaxed);
        let result = self.inner.execute(req, dispatcher);
        self.budget.depth.fetch_sub(1, Ordering::Relaxed);
        self.budget.executor_check()?;
        result
    }
    fn checkpoint(&mut self) -> ExecutorResult<SessionSnapshot> {
        self.budget.executor_check()?;
        self.inner.checkpoint()
    }
    fn rollback(&mut self, snapshot: &SessionSnapshot) -> ExecutorResult<()> {
        self.inner.rollback(snapshot)
    }
}

mod compact;
mod inbound;

pub use compact::{CompactFeeRequest, PreparedCompactFeeQuote};

#[cfg(test)]
mod tests;
