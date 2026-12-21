//! Polls L1 for new heads, `BatchPosted` events, and finalized-head
//! advances. Emits [`L1Event`]s on a [`broadcast::Sender`] for the
//! Deriver and Composer to consume.
//!
//! The watcher never picks its own baseline: [`L1Watcher::polling`] takes
//! a block the caller already scanned (the Deriver's finalized-clamped
//! catch-up endpoint) and seeds the canonical ring with it. Every poll
//! path scans `BatchPosted` logs before advancing the ring forward or
//! emitting heads, so a failed cycle retries the identical range next
//! tick. A reorg retreat (Reorg + rewind) still precedes its scan.
//!
//! HTTP polling (reuses `EEZ_L1_RPC_URL`) remains the fallback. An embedded
//! node can wake the same scan loop on canonical changes, avoiding a polling
//! delay inside short proof windows. Notifications are hints, never evidence.
//!
//! Reorg detection walks back via `parent_hash` against a ring of recent
//! canonical hashes (length ≤ `reorg_max_depth`). Past
//! `reorg_max_depth`: halt with [`L1Error::ReorgTooDeep`]. Multi-block
//! gaps between polls fill forward by the same walk. Catch-up gaps
//! wider than `reorg_max_depth` verify the old tip is still canonical
//! at its height before reseeding; a mismatch is a reorg across the
//! gap — common ancestor is found against the ring and
//! [`L1Event::Reorg`] is emitted, never swallowed (invariant 7).

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use alloy_eips::{BlockNumHash, BlockNumberOrTag};
use alloy_primitives::{Address, B256, Bytes};
use alloy_provider::{Provider, ProviderBuilder};
use alloy_rpc_types_eth::Filter;
use alloy_transport_http::reqwest as rpc_http;
use tokio::sync::{broadcast, watch};
use tokio::time::{Instant, Interval, MissedTickBehavior, interval_at};
use tracing::{Level, event};
use url::Url;

use crate::blob_source::{BeaconBlobSource, ScanBlobs};
use crate::diagnostics::{endpoint_host, rpc_error};
use crate::error::{L1Error, L1Result};
use crate::scan::{BatchEventLogs, ScannedBatch};

/// [`L1Watcher`] polling cadence. 2s gives prompt detection without
/// burning RPC quota — half of gnosis's 5s L1 block time, a sixth of
/// Ethereum mainnet's 12s.
const POLL_INTERVAL: Duration = Duration::from_secs(2);

/// Every Nth poll tick we additionally call
/// `eth_getBlockByNumber("finalized")` and emit a `Finalized` event if
/// the result changed. 6 ticks × 2s = 12s — matches L1 mainnet block
/// time, fine-grained enough that consumers see finality move promptly.
const FINALIZED_REFRESH_TICKS: u64 = 6;

/// Broadcast channel capacity for [`L1Event`]s. 256 events ≈ several
/// minutes of L1 activity — plenty for any subscriber that processes
/// events promptly. Lagged subscribers see `RecvError::Lagged` and miss
/// events; downstream design must tolerate this (e.g., resync by
/// reading on-chain state).
const EVENT_BUFFER: usize = 256;

/// Attempts to read the seed block and its ancestors before the watcher gives
/// up — ~5 min at `POLL_INTERVAL`. Long enough to outlast a restarting L1,
/// short enough to surface one that stopped serving a block it just served.
const MAX_SEED_ATTEMPTS: u32 = 150;

/// Event emitted by the [`L1Watcher`].
#[derive(Debug, Clone)]
// BatchPosted intentionally carries the authenticated payload and settlement
// metadata by value across the broadcast channel; boxing one small field would
// add per-event allocation without reducing the payload itself.
#[allow(clippy::large_enum_variant)]
pub enum L1Event {
    /// Canonical L1 chain extended to a new head.
    NewHead {
        /// L1 block number.
        block_number: u64,
        /// L1 block hash.
        block_hash: B256,
        /// L1 block unix timestamp. Used by the Scheduler to anchor
        /// the proof-window trigger (`L1_ts + proof_window_open`).
        timestamp: u64,
    },
    /// Every batch through this canonical L1 block has been emitted. This
    /// follows BatchPosted, including for scans containing no batches.
    ScanComplete { block_number: u64, block_hash: B256 },
    /// Canonical L1 chain rewound. `common_ancestor_*` is the most
    /// recent block still in canon; everything strictly above it on
    /// the old chain is invalidated. The new canonical head follows.
    Reorg {
        common_ancestor_number: u64,
        common_ancestor_hash: B256,
        old_head_hash: B256,
        new_head_number: u64,
        new_head_hash: B256,
    },
    /// `EEZ.BatchPosted` log observed. `operations_payload` is the authenticated
    /// operations payload recovered from the originating transaction's native
    /// blobs; the Deriver decodes it via `eez-payload-codec`. The Composer
    /// typically uses only the metadata.
    BatchPosted {
        l1_block_number: u64,
        l1_block_hash: B256,
        tx_hash: B256,
        /// Position of the posting transaction in its L1 block.
        tx_index: u64,
        /// Tx originator — the address that sent the postBatch.
        /// Composer uses this to detect external batches (based mode).
        submitter: Address,
        operations_payload: Bytes,
        /// Immutable actions authenticated by the same blob carrier as operations.
        semantic_transactions: Arc<[eez_protocol::blob_semantics::SemanticTransaction]>,
        /// The originating postBatch tx's full `postAndVerifyBatch` input,
        /// captured from the tx fetched by (block, index) during the scan.
        /// The Deriver's reconcile fallback decodes `batch.entries`
        /// from these bytes instead of re-fetching the tx by hash (which
        /// fails on a pruned or still-resyncing embedded L1).
        post_batch_input: Bytes,
        /// `true` iff the same L1 tx emitted `L2ExecutionPerformed` —
        /// the contract's state delta applied. `false` = loser
        /// (`ImmediateEntrySkipped`). Deriver reads this directly.
        state_applied: bool,
        /// Which of this batch's claimed steps L1 actually ran, attributed
        /// from the `L2ExecutionPerformed` events in the batch's own window
        /// (its postBatch tx up to the next postBatch verifying our rollup).
        /// `is_empty()` = nothing settled → Deriver skips the batch.
        settlement: crate::scan::Settlement,
        /// FIRST stateDelta's `currentRoot` for our rollup. Despite the ABI
        /// name, this is a block hash. Deriver compares it to the local block
        /// hash at `from_block - 1` to catch claimed-vs-derived divergence.
        claimed_current_root: Option<B256>,
        /// LAST stateDelta's `newRoot` for our rollup — the claimed terminal
        /// block hash. Diagnostics only; see `settlement.final_state`.
        claimed_new_root: Option<B256>,
        /// `true` for the LAST batch of its L1 block. The Deriver waits for it to
        /// move safe: two batches in one L1 block can rewrite the same L2 height.
        last_in_l1_block: bool,
    },
    /// L1 finalized head advanced.
    Finalized { block_number: u64, block_hash: B256 },
}

/// Configuration for the [`L1Watcher`].
#[derive(Clone)]
pub struct L1WatcherConfig {
    /// L1 RPC endpoint (HTTP / HTTPS). Uses the same `EEZ_L1_RPC_URL` as
    /// [`L1ReaderConfig`](crate::L1ReaderConfig).
    pub rpc_url: Url,
    /// Consensus-layer REST endpoint used for mandatory native blob sidecars.
    /// Environment construction always populates this value.
    pub beacon_url: Option<Url>,
    /// Deployed `EEZ` (rollups registry) address. Used to filter
    /// `BatchPosted` log events.
    pub eez: Address,
    /// Our rollup's id. Used to filter `L2ExecutionPerformed`
    /// by topic so each `BatchPosted` can be tagged winner / loser.
    pub rollup_id: u64,
    /// Max L1 reorg depth tolerated before halting with
    /// [`L1Error::ReorgTooDeep`]. Default 62 — Ethereum's finality
    /// bound. Configurable so dev / testnet operators can tighten or
    /// loosen.
    pub reorg_max_depth: usize,
}

impl std::fmt::Debug for L1WatcherConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("L1WatcherConfig")
            .field("rpc_url", &endpoint_host(&self.rpc_url))
            .field("beacon_url", &self.beacon_url.as_ref().map(endpoint_host))
            .field("eez", &self.eez)
            .field("rollup_id", &self.rollup_id)
            .field("reorg_max_depth", &self.reorg_max_depth)
            .finish()
    }
}

impl L1WatcherConfig {
    /// Read from `EEZ_*` env vars. Shares `EEZ_L1_RPC_URL` +
    /// `EEZ_REGISTRY_ADDRESS` with the other configs;
    /// `EEZ_L1_REORG_MAX_DEPTH_BLOCKS` is L1Watcher-specific (default
    /// 62).
    ///
    /// # Errors
    ///
    /// Returns [`L1Error::Config`] for any missing required var or
    /// malformed value.
    pub fn from_env() -> L1Result<Self> {
        use std::env;
        use std::str::FromStr;

        let rpc_url_raw = env::var("EEZ_L1_RPC_URL")
            .map_err(|_| L1Error::Config("EEZ_L1_RPC_URL is required (see .env.example)".into()))?;
        let rpc_url = Url::parse(&rpc_url_raw)
            .map_err(|e| L1Error::Config(format!("EEZ_L1_RPC_URL: {e}")))?;
        let beacon_url_raw = env::var("EEZ_L1_BEACON_URL").map_err(|_| {
            L1Error::Config("EEZ_L1_BEACON_URL is required for native blob DA".into())
        })?;
        let beacon_url = Some(
            Url::parse(&beacon_url_raw)
                .map_err(|e| L1Error::Config(format!("EEZ_L1_BEACON_URL: {e}")))?,
        );

        let eez_raw = env::var("EEZ_REGISTRY_ADDRESS").map_err(|_| {
            L1Error::Config("EEZ_REGISTRY_ADDRESS is required (see .env.example)".into())
        })?;
        let eez = Address::from_str(&eez_raw)
            .map_err(|e| L1Error::Config(format!("EEZ_REGISTRY_ADDRESS: {e}")))?;

        let rollup_id_raw = env::var("EEZ_ROLLUP_ID")
            .map_err(|_| L1Error::Config("EEZ_ROLLUP_ID is required (see .env.example)".into()))?;
        let rollup_id = rollup_id_raw
            .parse::<u64>()
            .map_err(|e| L1Error::Config(format!("EEZ_ROLLUP_ID: {e}")))?;

        let reorg_max_depth = match env::var("EEZ_L1_REORG_MAX_DEPTH_BLOCKS") {
            Ok(v) => v
                .parse::<usize>()
                .map_err(|e| L1Error::Config(format!("EEZ_L1_REORG_MAX_DEPTH_BLOCKS: {e}")))?,
            Err(env::VarError::NotPresent) => 62,
            Err(_) => {
                return Err(L1Error::Config(
                    "EEZ_L1_REORG_MAX_DEPTH_BLOCKS contains non-UTF-8 bytes".into(),
                ));
            }
        };

        if reorg_max_depth == 0 {
            return Err(L1Error::Config(
                "EEZ_L1_REORG_MAX_DEPTH_BLOCKS must be >= 1 (0 tolerates no reorg at all)".into(),
            ));
        }
        Ok(Self {
            rpc_url,
            beacon_url,
            eez,
            rollup_id,
            reorg_max_depth,
        })
    }
}

/// [`L1Watcher`] handle. Cheaply [`Clone`]able — clones share the same
/// background polling task via `Arc<Inner>`.
#[derive(Clone)]
pub struct L1Watcher {
    inner: Arc<Inner>,
    wakes: watch::Receiver<Option<BlockSnapshot>>,
}

struct Inner {
    config: L1WatcherConfig,
    blob_source: BeaconBlobSource,
    event_tx: broadcast::Sender<L1Event>,
    rescan: watch::Sender<Option<BlockSnapshot>>,
    embedded: Option<EmbeddedListener>,
}

struct EmbeddedListener {
    client: rpc_http::Client,
    current_tip: Box<dyn Fn() -> Option<(u64, B256)> + Send + Sync>,
}

fn owns_endpoint(listener: Option<SocketAddr>, url: &Url) -> bool {
    listener.is_some_and(|addr| {
        addr.ip().is_loopback()
            && addr.port() != 0
            && Url::parse(&format!("http://{addr}/")).is_ok_and(|direct| direct == *url)
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScanTrigger {
    Timer,
    Notification(Option<BlockSnapshot>),
}

impl std::fmt::Debug for L1Watcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("L1Watcher")
            .field("config", &self.inner.config)
            .field("subscribers", &self.inner.event_tx.receiver_count())
            .finish()
    }
}

impl L1Watcher {
    /// Constructs a handle. Spawns nothing — call [`Self::polling`] once
    /// all subscribers exist.
    #[must_use]
    pub fn new(config: L1WatcherConfig) -> Self {
        Self::new_inner(config, None, None)
    }

    /// Apply the same containing-fork rules to live events as boot catch-up.
    #[must_use]
    pub fn new_with_blob_rules(config: L1WatcherConfig, rules: crate::BlobRuleSource) -> Self {
        Self::new_inner(config, Some(rules), None)
    }

    /// Qualify notification headers only for the literal loopback HTTP listener
    /// of the same running node that supplies `current_tip` and the notifications.
    /// Other endpoints retain the ordinary wake-and-poll behavior.
    pub fn with_embedded_listener(
        config: L1WatcherConfig,
        rules: crate::BlobRuleSource,
        listener: Option<SocketAddr>,
        current_tip: impl Fn() -> Option<(u64, B256)> + Send + Sync + 'static,
    ) -> L1Result<Self> {
        let embedded = if owns_endpoint(listener, &config.rpc_url) {
            // A proxy or redirect would invalidate the ownership check for later reads.
            let client = rpc_http::Client::builder()
                .no_proxy()
                .redirect(rpc_http::redirect::Policy::none())
                .build()
                .map_err(|e| L1Error::Config(format!("build embedded watcher HTTP client: {e}")))?;
            Some(EmbeddedListener {
                client,
                current_tip: Box::new(current_tip),
            })
        } else {
            None
        };
        Ok(Self::new_inner(config, Some(rules), embedded))
    }

    fn new_inner(
        config: L1WatcherConfig,
        rules: Option<crate::BlobRuleSource>,
        embedded: Option<EmbeddedListener>,
    ) -> Self {
        let (event_tx, _) = broadcast::channel(EVENT_BUFFER);
        let mut blob_source = BeaconBlobSource::new(config.beacon_url.clone());
        if let Some(rules) = rules {
            blob_source = blob_source.with_rules(rules);
        }
        let (rescan, wakes) = watch::channel(None);
        Self {
            wakes,
            inner: Arc::new(Inner {
                config,
                blob_source,
                event_tx,
                rescan,
                embedded,
            }),
        }
    }

    /// The polling loop, seeded at
    /// `seed_number`/`seed_hash` — a block the caller already scanned
    /// (the Deriver's finalized-clamped catch-up endpoint). The watcher
    /// owns and scans everything strictly after it. Call once, after all
    /// subscribers exist.
    pub fn polling(&self, seed_number: u64, seed_hash: B256) -> impl Future<Output = ()> + use<> {
        let runner = self.clone();
        async move {
            runner.run(seed_number, seed_hash).await;
        }
    }

    /// Returns a new receiver subscribed to all future [`L1Event`]s.
    /// Each call creates an independent receiver; events broadcast to
    /// all of them.
    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<L1Event> {
        self.inner.event_tx.subscribe()
    }

    /// Wake the scanner without supplying a header. The HTTP read selects the head.
    pub async fn wake_on_canonical_changes<T: Clone>(self, changes: broadcast::Receiver<T>) {
        self.wake_on_canonical_headers(changes, |_| None).await;
    }

    /// Coalesce wakes into one pending scan. Only a commit from the qualified
    /// listener can supply a candidate header. Reorgs and lag use HTTP.
    pub async fn wake_on_canonical_headers<T: Clone>(
        self,
        mut changes: broadcast::Receiver<T>,
        header: impl Fn(&T) -> Option<BlockSnapshot>,
    ) {
        loop {
            let hint = match changes.recv().await {
                Ok(change) => self.inner.embedded.as_ref().and_then(|_| header(&change)),
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    // The full poll covers the buffered backlog, including reorgs.
                    changes = changes.resubscribe();
                    None
                }
                Err(broadcast::error::RecvError::Closed) => {
                    self.inner
                        .rescan
                        .send_if_modified(|hint| hint.take().is_some());
                    event!(name: "eez.l1_watcher.notifications.closed", Level::WARN,
                        "canonical notifications closed; continuing periodic L1 scans");
                    return;
                }
            };
            self.inner.rescan.send_replace(hint);
        }
    }

    /// Only timer wakes count toward the periodic finalized-head refresh.
    async fn wait_for_scan(&mut self, ticker: &mut Interval) -> ScanTrigger {
        tokio::select! {
            _ = ticker.tick() => ScanTrigger::Timer,
            // Inner owns the sender throughout polling.
            Ok(()) = self.wakes.changed() => ScanTrigger::Notification(*self.wakes.borrow_and_update()),
        }
    }

    fn rpc_provider(&self) -> impl Provider + use<> {
        let url = self.inner.config.rpc_url.clone();
        match &self.inner.embedded {
            Some(listener) => ProviderBuilder::new().connect_reqwest(listener.client.clone(), url),
            None => ProviderBuilder::new().connect_http(url),
        }
    }

    async fn run(mut self, seed_number: u64, seed_hash: B256) {
        let provider = self.rpc_provider();
        let mut state = WatcherState::new(self.inner.config.reorg_max_depth);
        // Seed fully before polling: a one-entry ring can't walk back a
        // reorg, trading a retryable error now for ReorgTooDeep later.
        let mut seed_attempts = 0_u32;
        let seed_ts = loop {
            if seed_attempts >= MAX_SEED_ATTEMPTS {
                event!(
                    name: "eez.l1_watcher.seed.exhausted",
                    Level::ERROR,
                    seed_number,
                    seed_attempts,
                    "L1 never served the seed block and its ancestors; stopping the node",
                );
                // Panic, not return: see the poll loop below. Returning here is
                // worse still — no NewHead has been emitted, so the scheduler
                // would never arm and the node would idle forever.
                panic!(
                    "L1 watcher could not seed at block {seed_number} after {seed_attempts} attempts"
                );
            }
            match fetch_block_by_hash(&provider, seed_hash).await {
                Ok(seed) => {
                    match fetch_ancestor_window(&provider, seed, self.inner.config.reorg_max_depth)
                        .await
                    {
                        Ok(window) => {
                            for (number, hash) in window {
                                state.push_canonical(number, hash);
                            }
                            break seed.timestamp;
                        }
                        Err(err) => event!(
                            name: "eez.l1_watcher.seed.ancestors_unavailable",
                            Level::WARN,
                            seed_number,
                            error = %err,
                            "seed ancestors unavailable; retrying before polling",
                        ),
                    }
                }
                Err(err) => event!(
                    name: "eez.l1_watcher.seed.unreadable",
                    Level::WARN,
                    seed_number,
                    error = %err,
                    "seed block unreadable; retrying before polling",
                ),
            }
            seed_attempts += 1;
            tokio::time::sleep(POLL_INTERVAL).await;
        };
        // The seed's NewHead arms the scheduler and is REQUIRED — without it a
        // quiet L1 never produces one.
        self.emit(L1Event::NewHead {
            block_number: seed_number,
            block_hash: seed_hash,
            timestamp: seed_ts,
        });
        let mut ticker = interval_at(Instant::now() + POLL_INTERVAL, POLL_INTERVAL);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut tick_count: u64 = 0;
        let mut timer_ticks: u64 = 0;
        let mut retry = false;

        event!(
            name: "eez.l1_watcher.started",
            Level::INFO,
            eez = %self.inner.config.eez,
            embedded_header_hints = self.inner.embedded.is_some(),
            poll_interval_secs = POLL_INTERVAL.as_secs(),
            reorg_max_depth = self.inner.config.reorg_max_depth,
            seed_number,
            ring_entries = state.recent.len(),
            "L1 watcher polling started",
        );

        loop {
            let trigger = self.wait_for_scan(&mut ticker).await;
            let periodic = trigger == ScanTrigger::Timer;
            tick_count += 1;
            if periodic {
                timer_ticks += 1;
            }
            let refresh_finalized = periodic && timer_ticks.is_multiple_of(FINALIZED_REFRESH_TICKS);
            let result = self
                .scan_on_trigger(
                    &provider,
                    &mut state,
                    tick_count,
                    refresh_finalized,
                    trigger,
                    retry,
                )
                .await;
            retry = result.is_err();
            if let Err(err) = result {
                // Retrying a deterministic error is an infinite silent stall.
                // PANIC, don't return: reth's critical-task wrapper reports
                // only panics, so a return exits just as quietly.
                if err.is_terminal() {
                    event!(
                        name: "eez.l1_watcher.poll.terminal",
                        Level::ERROR,
                        error = %err,
                        tick = tick_count,
                        "L1 poll cycle failed unrecoverably; stopping the node",
                    );
                    panic!("L1 watcher stopped at tick {tick_count}: {err}");
                }
                event!(
                    name: "eez.l1_watcher.poll.failed",
                    Level::WARN,
                    error = %err,
                    tick = tick_count,
                    "L1 poll cycle failed; will retry next tick",
                );
            }
        }
    }

    async fn scan_on_trigger(
        &self,
        provider: &impl Provider,
        state: &mut WatcherState,
        tick: u64,
        refresh_finalized: bool,
        trigger: ScanTrigger,
        retry: bool,
    ) -> L1Result<()> {
        if let ScanTrigger::Notification(Some(head)) = trigger
            && !retry
            && let Some(listener) = &self.inner.embedded
            && state.tip().is_some_and(|(n, h)| {
                n.checked_add(1) == Some(head.number) && h == head.parent_hash
            })
            && (listener.current_tip)() == Some((head.number, head.hash))
        {
            // Pin both log queries to the notified fork. Hydration may take long
            // enough for the head to change; publish only after rechecking it.
            match self
                .read_block_logs(
                    provider,
                    head.number,
                    Filter::new().at_block_hash(head.hash),
                )
                .await
            {
                Ok(logs) => {
                    let mut blobs = ScanBlobs::new(BlockNumHash::new(head.number, head.hash));
                    let scanned = self.hydrate_block(provider, logs, Some(&mut blobs)).await;
                    if (listener.current_tip)() == Some((head.number, head.hash)) {
                        // Retry incomplete transaction or blob data on the next wake.
                        self.commit_extension(state, head, scanned?);
                        return Ok(());
                    }
                    event!(name: "eez.l1_watcher.hint.superseded", Level::DEBUG,
                        number = head.number, hash = %head.hash, "head changed during scan; polling the current head");
                    return self
                        .poll_cycle(provider, state, tick, refresh_finalized, Some(&mut blobs))
                        .await;
                }
                Err(error) => {
                    event!(name: "eez.l1_watcher.hash_query.failed", Level::DEBUG,
                        block = head.number, error = %error, "hash-scoped log query failed; polling the current head");
                }
            }
        }
        self.poll_cycle(provider, state, tick, refresh_finalized, None)
            .await
    }

    /// One poll cycle. Idempotent on retry: far-behind catch-up advances
    /// the ring one scanned chunk at a time, so a transient failure
    /// costs at most one chunk and the next tick resumes from the ring
    /// tip.
    async fn poll_cycle(
        &self,
        provider: &impl Provider,
        state: &mut WatcherState,
        tick_count: u64,
        refresh_finalized: bool,
        reuse: Option<&mut ScanBlobs>,
    ) -> L1Result<()> {
        let latest = fetch_block_by_tag(provider, BlockNumberOrTag::Latest).await?;
        let latest_number = latest.number;
        let latest_hash = latest.hash;
        let latest_parent = latest.parent_hash;
        let (tip_number, tip_hash) = state
            .tip()
            .expect("ring is seeded at start and never emptied");
        event!(
            name: "eez.l1_watcher.poll.tick",
            Level::INFO,
            tick = tick_count,
            latest_number,
            tip = tip_number,
            "poll cycle: fetched latest L1 block",
        );

        if tip_hash == latest_hash {
            // No change since last poll.
        } else if tip_hash == latest_parent && latest_number == tip_number + 1 {
            // Normal extension by exactly one block — scan before the
            // ring advances so a failed scan retries this block.
            let logs = self
                .read_block_logs(provider, latest_number, Filter::new().select(latest_number))
                .await?;
            let scanned = self.hydrate_block(provider, logs, reuse).await?;
            self.commit_extension(state, latest, scanned);
        } else {
            // Either a reorg, a multi-block gap, or a far-behind tip.
            let (old_tip_number, old_tip_hash) = (tip_number, tip_hash);
            // Far-behind first: when the gap exceeds the ring's
            // depth, the parent-hash walk below is provably futile
            // (it cannot descend to ring heights before exhausting
            // reorg_max_depth), so skip straight to chunked
            // catch-up instead of burning the walk's RPCs per tick.
            let depth = state.reorg_max_depth as u64;
            if latest_number > old_tip_number.saturating_add(depth) {
                // "Far behind" doesn't prove the old tip is
                // still canonical — swallowing a reorg across
                // the gap is the silent fallback invariant 7
                // forbids. Verify by height first.
                let at_old_height =
                    fetch_block_by_tag(provider, BlockNumberOrTag::Number(old_tip_number)).await?;
                let reorged_across_gap = at_old_height.hash != old_tip_hash;
                if reorged_across_gap {
                    // Old tip reorged out. Find the common
                    // ancestor against the ring (bounded by
                    // ≤ reorg_max_depth); none in bounds →
                    // loud halt, not benign catch-up.
                    let common = find_common_ancestor_by_height(provider, state)
                        .await?
                        .ok_or(L1Error::ReorgTooDeep {
                            walked: state.reorg_max_depth,
                            max: state.reorg_max_depth,
                        })?;
                    event!(
                        name: "eez.l1_watcher.poll.catchup_reorg",
                        Level::WARN,
                        tick = tick_count,
                        old_tip_number,
                        old_tip_hash = %old_tip_hash,
                        hash_at_old_height = %at_old_height.hash,
                        common_ancestor_number = common.number,
                        common_ancestor_hash = %common.hash,
                        latest_number,
                        "chain reorged across catch-up gap — old tip no \
                         longer canonical; emitting Reorg and reseeding \
                         at the ancestor before chunked catch-up",
                    );
                    self.emit(L1Event::Reorg {
                        common_ancestor_number: common.number,
                        common_ancestor_hash: common.hash,
                        old_head_hash: old_tip_hash,
                        new_head_number: latest_number,
                        new_head_hash: latest_hash,
                    });
                    // Retreat so later ticks re-enter as plain catch-up.
                    // `common` is from the ring, so this KEEPS its ancestors —
                    // clearing them would leave a ring that can't walk back.
                    state.rewind_to(common.number);
                    return Ok(());
                }

                // Still-canonical catch-up: advance ONE chunk per
                // tick. Progress commits via the ring tip, so a
                // failed chunk costs nothing — the next tick
                // recomputes the same range from the tip.
                //
                // Reorg tolerance here is boundary-only: a reorg above it
                // needs no retraction, since the next chunk re-scans and
                // re-delivered batches dedup by tx hash downstream.
                let scan_from = old_tip_number + 1;
                let chunk_to = scan_from
                    .saturating_add(crate::scan::LOG_SCAN_CHUNK_BLOCKS - 1)
                    .min(latest_number);
                let boundary = if chunk_to == latest_number {
                    BlockSnapshot {
                        number: latest_number,
                        hash: latest_hash,
                        parent_hash: latest_parent,
                        timestamp: latest.timestamp,
                    }
                } else {
                    fetch_block_by_tag(provider, BlockNumberOrTag::Number(chunk_to)).await?
                };
                event!(
                    name: "eez.l1_watcher.poll.catchup",
                    Level::INFO,
                    tick = tick_count,
                    old_tip_number,
                    scan_from,
                    chunk_to,
                    latest_number,
                    reorg_max_depth = state.reorg_max_depth,
                    "tip is far behind latest — scanning one \
                     BatchPosted chunk and reseeding ring at the \
                     chunk boundary",
                );
                // Narrowing may cover LESS than `chunk_to` when the range
                // matches more logs than the provider serves; the ring must
                // then be reseeded at the block actually reached, or we'd
                // claim to have scanned blocks we never read.
                let (scanned, reached) = self
                    .scan_batch_logs_range_adaptive(provider, scan_from, chunk_to, reuse)
                    .await?;
                let boundary = if reached == chunk_to {
                    boundary
                } else {
                    fetch_block_by_tag(provider, BlockNumberOrTag::Number(reached)).await?
                };
                // Refill whenever the boundary is within reorg reach of the
                // tip; a lone entry there can't walk back a one-block reorg.
                // Narrowing and a short final chunk both land there.
                let window = if latest_number.saturating_sub(boundary.number)
                    < state.reorg_max_depth as u64
                {
                    fetch_ancestor_window(provider, boundary, state.reorg_max_depth).await?
                } else {
                    vec![(boundary.number, boundary.hash)]
                };
                // INFO, not WARN: fires once per chunk during
                // routine catch-up progress; the reorg reseed
                // below keeps its WARN.
                event!(
                    name: "eez.l1_watcher.ring.rewind",
                    Level::INFO,
                    tick = tick_count,
                    old_tip_number,
                    old_tip_hash = %old_tip_hash,
                    new_tip_number = boundary.number,
                    new_tip_hash = %boundary.hash,
                    window_len = window.len(),
                    "reseeding ring at chunk boundary — dropping all \
                     prior ring entries",
                );
                state.rewind_to(0);
                for (number, hash) in window {
                    state.push_canonical(number, hash);
                }
                self.emit(L1Event::NewHead {
                    block_number: boundary.number,
                    block_hash: boundary.hash,
                    timestamp: boundary.timestamp,
                });
                self.emit_scanned_batches(scan_from, reached, scanned);
                self.emit(L1Event::ScanComplete {
                    block_number: reached,
                    block_hash: boundary.hash,
                });
                return Ok(());
            }

            // Walk back via parent_hash links until we hit a hash
            // in our ring (common ancestor) or exceed
            // reorg_max_depth.
            let walked = walk_back_to_common(
                provider,
                latest_parent,
                latest_number.saturating_sub(1),
                state,
            )
            .await?;
            let Some(common) = walked else {
                // Walk-back exhausted reorg_max_depth without a
                // common ancestor while the gap is within the
                // ring's depth — genuine deep reorg → loud halt.
                return Err(L1Error::ReorgTooDeep {
                    walked: state.reorg_max_depth,
                    max: state.reorg_max_depth,
                });
            };

            let was_reorg = old_tip_number > common.number || old_tip_hash != common.hash;
            if was_reorg {
                // Reorg event first, then the ring rewind it
                // explains — every rewind below the old tip is
                // preceded by a Reorg emission.
                self.emit(L1Event::Reorg {
                    common_ancestor_number: common.number,
                    common_ancestor_hash: common.hash,
                    old_head_hash: old_tip_hash,
                    new_head_number: latest_number,
                    new_head_hash: latest_hash,
                });
                event!(
                    name: "eez.l1_watcher.reorg.detected",
                    Level::WARN,
                    event_name = "eez.l1_watcher.reorg.detected",
                    tick = tick_count,
                    old_tip_number,
                    old_tip_hash = %old_tip_hash,
                    common_ancestor_number = common.number,
                    common_ancestor_hash = %common.hash,
                    new_head_number = latest_number,
                    new_head_hash = %latest_hash,
                    "reorg — rewinding ring to common ancestor",
                );
                state.rewind_to(common.number);
            }
            // Walk forward from common+1 to latest, emitting NewHead
            // for each missed block and scanning its BatchPosted
            // logs.
            let scan_from = common.number + 1;
            let (scanned, reached) = self
                .scan_batch_logs_range_adaptive(provider, scan_from, latest_number, reuse)
                .await?;
            // Narrowed: commit only what was read; the next tick resumes there.
            let (to, to_hash) = if reached == latest_number {
                (latest_number, latest_hash)
            } else {
                let boundary =
                    fetch_block_by_tag(provider, BlockNumberOrTag::Number(reached)).await?;
                (reached, boundary.hash)
            };
            self.fill_forward(provider, scan_from, to, to_hash, state)
                .await?;
            self.emit_scanned_batches(scan_from, to, scanned);
            self.emit(L1Event::ScanComplete {
                block_number: to,
                block_hash: to_hash,
            });
        }

        if refresh_finalized {
            self.refresh_finalized(provider, state).await?;
        }

        Ok(())
    }

    fn commit_extension(
        &self,
        state: &mut WatcherState,
        head: BlockSnapshot,
        scanned: Vec<ScannedBatch>,
    ) {
        state.push_canonical(head.number, head.hash);
        self.emit(L1Event::NewHead {
            block_number: head.number,
            block_hash: head.hash,
            timestamp: head.timestamp,
        });
        self.emit_scanned_batches(head.number, head.number, scanned);
        self.emit(L1Event::ScanComplete {
            block_number: head.number,
            block_hash: head.hash,
        });
    }

    /// Walks blocks `from..=to` forward by hash chain (latest's
    /// ancestor at each height), emitting `NewHead` for each and
    /// extending the canonical ring buffer. `to_hash` is the known hash
    /// at height `to`; ancestors are resolved via `parent_hash` links.
    async fn fill_forward(
        &self,
        provider: &impl Provider,
        from: u64,
        to: u64,
        to_hash: B256,
        state: &mut WatcherState,
    ) -> L1Result<()> {
        if from > to {
            return Ok(());
        }
        // Collect (number, hash, timestamp) for from..=to by walking
        // back from (to, to_hash) via parent_hash. We need each
        // block's timestamp for downstream Scheduler trigger anchoring,
        // so unlike the earlier hash-only walk, fetch every step.
        let span = usize::try_from(to - from + 1).unwrap_or(usize::MAX);
        let mut collected: Vec<(u64, B256, u64)> = Vec::with_capacity(span);
        let mut cursor_hash = to_hash;
        let mut cursor_number = to;
        loop {
            let block = fetch_block_by_hash(provider, cursor_hash).await?;
            collected.push((cursor_number, cursor_hash, block.timestamp));
            if cursor_number == from {
                break;
            }
            cursor_hash = block.parent_hash;
            cursor_number = block.number.saturating_sub(1);
            if collected.len() >= span {
                break;
            }
        }
        // Emit oldest to newest.
        for (n, h, ts) in collected.iter().rev() {
            state.push_canonical(*n, *h);
            self.emit(L1Event::NewHead {
                block_number: *n,
                block_hash: *h,
                timestamp: *ts,
            });
        }
        Ok(())
    }

    async fn read_block_logs(
        &self,
        provider: &impl Provider,
        number: u64,
        scope: Filter,
    ) -> L1Result<BatchEventLogs> {
        event!(
            name: "eez.l1_watcher.scan_batch_posted",
            Level::INFO,
            from = number,
            to = number,
            "scanning L1 range for BatchPosted logs",
        );
        crate::scan::read_batch_event_logs(provider, self.inner.config.eez, scope).await
    }

    async fn hydrate_block(
        &self,
        provider: &impl Provider,
        logs: BatchEventLogs,
        reuse: Option<&mut ScanBlobs>,
    ) -> L1Result<Vec<ScannedBatch>> {
        let mut scanned =
            crate::scan::scan_observed_batch_logs(provider, self.inner.config.rollup_id, logs)
                .await?;
        self.inner
            .blob_source
            .hydrate_for_scan(provider, self.inner.config.rollup_id, &mut scanned, reuse)
            .await?;
        Ok(scanned)
    }

    async fn scan_batch_logs_range_adaptive(
        &self,
        provider: &impl Provider,
        from: u64,
        to: u64,
        reuse: Option<&mut ScanBlobs>,
    ) -> L1Result<(Vec<ScannedBatch>, u64)> {
        let (mut scanned, reached) = crate::scan::scan_batch_logs_range_adaptive(
            provider,
            self.inner.config.eez,
            self.inner.config.rollup_id,
            from,
            to,
        )
        .await?;
        self.inner
            .blob_source
            .hydrate_for_scan(provider, self.inner.config.rollup_id, &mut scanned, reuse)
            .await?;
        Ok((scanned, reached))
    }

    fn emit_scanned_batches(&self, from: u64, to: u64, scanned: Vec<ScannedBatch>) {
        if !scanned.is_empty() {
            event!(
                name: "eez.l1_watcher.scan_batch_posted.found",
                Level::INFO,
                from,
                to,
                count = scanned.len(),
                "emitting BatchPosted events to subscribers",
            );
        }
        // A scan range never splits an L1 block and `get_logs` returns ascending by
        // (block, tx index), so a block's batches are adjacent and peeking is enough.
        let mut batches = scanned.into_iter().peekable();
        while let Some(b) = batches.next() {
            let last_in_l1_block = batches
                .peek()
                .is_none_or(|next| next.l1_block_number != b.l1_block_number);
            self.emit(L1Event::BatchPosted {
                l1_block_number: b.l1_block_number,
                l1_block_hash: b.l1_block_hash,
                tx_hash: b.tx_hash,
                tx_index: b.tx_index,
                submitter: b.submitter,
                operations_payload: b.operations_payload,
                semantic_transactions: b.semantic_transactions,
                post_batch_input: b.post_batch_input,
                state_applied: b.state_applied,
                settlement: b.settlement,
                claimed_current_root: b.claimed_current_root,
                claimed_new_root: b.claimed_new_root,
                last_in_l1_block,
            });
        }
    }

    async fn refresh_finalized(
        &self,
        provider: &impl Provider,
        state: &mut WatcherState,
    ) -> L1Result<()> {
        // A freshly-launched embedded chiado L1 has no finalized block
        // until lighthouse delivers an FCU carrying a finalized field.
        // Treat "block(finalized) returned None" as "not yet available"
        // — don't propagate it as a poll-cycle failure.
        let finalized = match fetch_block_by_tag(provider, BlockNumberOrTag::Finalized).await {
            Ok(b) => b,
            Err(L1Error::Provider(msg)) if msg.contains("returned None") => return Ok(()),
            Err(e) => return Err(e),
        };
        if state.last_finalized_hash == Some(finalized.hash) {
            return Ok(());
        }
        state.last_finalized_hash = Some(finalized.hash);
        self.emit(L1Event::Finalized {
            block_number: finalized.number,
            block_hash: finalized.hash,
        });
        Ok(())
    }

    fn emit(&self, event: L1Event) {
        let head = match &event {
            L1Event::NewHead {
                block_number,
                block_hash,
                timestamp,
            } => Some((
                *block_number,
                *block_hash,
                *timestamp,
                crate::l1_canonical_head::slot_trace_us(),
            )),
            _ => None,
        };
        // `send` returns Err if there are no active subscribers, which
        // is fine — events were never observed and that's OK.
        let _ = self.inner.event_tx.send(event);
        if let Some((l1_head, l1_hash, l1_timestamp, at_us)) = head {
            event!(target: "eez_slot", Level::DEBUG, event_name = "eez.slot.broadcast",
                at_us, l1_head, %l1_hash, l1_timestamp);
        }
    }
}

/// In-memory state owned by the polling task.
struct WatcherState {
    /// Ring buffer of recent canonical L1 (number, hash) pairs. Oldest
    /// at front, newest at back. Bounded by [`Self::reorg_max_depth`].
    /// `(number, hash)` is stored as a tuple rather than just hash so
    /// `rewind_to(common.number)` can drop everything above the common
    /// ancestor without an additional RPC.
    recent: VecDeque<(u64, B256)>,
    reorg_max_depth: usize,
    last_finalized_hash: Option<B256>,
}

impl WatcherState {
    fn new(reorg_max_depth: usize) -> Self {
        // `L1WatcherConfig`'s fields are pub, so `from_env`'s rejection of 0 is
        // not the only way in. At 0 every push pops itself, emptying the ring
        // and panicking the tip lookup on the first tick.
        let reorg_max_depth = reorg_max_depth.max(1);
        Self {
            recent: VecDeque::with_capacity(reorg_max_depth),
            reorg_max_depth,
            last_finalized_hash: None,
        }
    }

    fn tip(&self) -> Option<(u64, B256)> {
        self.recent.back().copied()
    }

    fn push_canonical(&mut self, number: u64, hash: B256) {
        self.recent.push_back((number, hash));
        while self.recent.len() > self.reorg_max_depth {
            self.recent.pop_front();
        }
    }

    /// Drop ring entries with number > `keep_up_to_number`. Used after
    /// a reorg to align the ring with the new canonical chain before
    /// `fill_forward` extends it again.
    fn rewind_to(&mut self, keep_up_to_number: u64) {
        while let Some(&(n, _)) = self.recent.back() {
            if n > keep_up_to_number {
                self.recent.pop_back();
            } else {
                break;
            }
        }
    }

    fn lookup_hash(&self, hash: B256) -> Option<u64> {
        self.recent
            .iter()
            .find(|(_, h)| *h == hash)
            .map(|(n, _)| *n)
    }
}

#[derive(Debug, Clone, Copy)]
struct CommonAncestor {
    number: u64,
    hash: B256,
}

/// Walks the chain backward from `(start_parent_hash, start_parent_number)`
/// following `parent_hash` pointers until either:
///   - the cursor hash matches a hash already in the watcher's ring
///     (that's the common ancestor); returns `Some`.
///   - we exceed [`WatcherState::reorg_max_depth`] hops; returns `None`
///     (the caller maps this to [`L1Error::ReorgTooDeep`]).
async fn walk_back_to_common(
    provider: &impl Provider,
    mut cursor_hash: B256,
    mut cursor_number: u64,
    state: &WatcherState,
) -> L1Result<Option<CommonAncestor>> {
    for _ in 0..state.reorg_max_depth {
        if let Some(known_number) = state.lookup_hash(cursor_hash) {
            // Ring stores numbers — use the ring's number, which is
            // authoritative (matches the cursor by hash equality).
            debug_assert_eq!(known_number, cursor_number);
            return Ok(Some(CommonAncestor {
                number: cursor_number,
                hash: cursor_hash,
            }));
        }
        if cursor_number == 0 {
            // Reached genesis without finding common ancestor. Treat
            // as too-deep so the operator can investigate.
            return Ok(None);
        }
        let block = fetch_block_by_hash(provider, cursor_hash).await?;
        cursor_hash = block.parent_hash;
        cursor_number = block.number.saturating_sub(1);
    }
    Ok(None)
}

/// Parent-linked `(number, hash)` window ending at `boundary` (inclusive),
/// oldest → newest, ≤ `depth` entries. Collects fully before the caller
/// mutates the ring, so a fetch failure retries the identical chunk.
async fn fetch_ancestor_window(
    provider: &impl Provider,
    boundary: BlockSnapshot,
    depth: usize,
) -> L1Result<Vec<(u64, B256)>> {
    let mut collected: Vec<(u64, B256)> = Vec::with_capacity(depth);
    collected.push((boundary.number, boundary.hash));
    let mut parent_hash = boundary.parent_hash;
    let mut number = boundary.number;
    while collected.len() < depth && number > 0 {
        let block = fetch_block_by_hash(provider, parent_hash).await?;
        number = block.number;
        parent_hash = block.parent_hash;
        collected.push((number, block.hash));
    }
    collected.reverse();
    Ok(collected)
}

/// Finds the most recent ring entry whose hash still matches the
/// provider's canonical block at that height. Compares newest first,
/// fetching by NUMBER (not hash) so the answer reflects the provider's
/// CURRENT canonical chain — used when a catch-up gap is too wide for
/// the parent-hash walk in [`walk_back_to_common`] to reach the ring.
/// Bounded by the ring length (≤ `reorg_max_depth`). Returns `None` if
/// every ring entry was reorged out (caller maps that to
/// [`L1Error::ReorgTooDeep`]).
async fn find_common_ancestor_by_height(
    provider: &impl Provider,
    state: &WatcherState,
) -> L1Result<Option<CommonAncestor>> {
    for &(number, hash) in state.recent.iter().rev() {
        let canonical = fetch_block_by_tag(provider, BlockNumberOrTag::Number(number)).await?;
        if canonical.hash == hash {
            return Ok(Some(CommonAncestor { number, hash }));
        }
    }
    Ok(None)
}

/// Minimal block-header snapshot the watcher needs. Avoids the full
/// `alloy_rpc_types_eth::Block` type at every call site.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockSnapshot {
    number: u64,
    hash: B256,
    parent_hash: B256,
    /// Unix timestamp from `block.header.timestamp`. Used by downstream
    /// Schedulers to anchor proof-window triggers.
    timestamp: u64,
}

impl BlockSnapshot {
    /// Copy only the fields needed by the watcher before releasing the notification.
    pub fn from_header(hash: B256, header: &impl alloy_consensus::BlockHeader) -> Self {
        Self {
            number: header.number(),
            hash,
            parent_hash: header.parent_hash(),
            timestamp: header.timestamp(),
        }
    }
}

async fn fetch_block_by_tag(
    provider: &impl Provider,
    tag: BlockNumberOrTag,
) -> L1Result<BlockSnapshot> {
    let block = provider
        .get_block_by_number(tag)
        .await
        .map_err(|e| L1Error::Provider(format!("get_block({tag:?}): {}", rpc_error(&e))))?
        .ok_or_else(|| L1Error::Provider(format!("block({tag:?}) returned None")))?;
    Ok(BlockSnapshot::from_header(
        block.header.hash,
        &block.header.inner,
    ))
}

async fn fetch_block_by_hash(provider: &impl Provider, hash: B256) -> L1Result<BlockSnapshot> {
    let block = provider
        .get_block_by_hash(hash)
        .await
        .map_err(|e| L1Error::Provider(format!("get_block_by_hash({hash}): {}", rpc_error(&e))))?
        .ok_or_else(|| L1Error::Provider(format!("block({hash}) returned None")))?;
    Ok(BlockSnapshot::from_header(
        block.header.hash,
        &block.header.inner,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    use alloy_transport::mock::Asserter;

    fn test_watcher() -> (L1Watcher, broadcast::Receiver<L1Event>) {
        let watcher = L1Watcher::new(L1WatcherConfig {
            rpc_url: "http://127.0.0.1:0".parse().expect("static url"),
            beacon_url: None,
            eez: alloy_primitives::Address::ZERO,
            rollup_id: 1,
            reorg_max_depth: 3,
        });
        let rx = watcher.subscribe();
        (watcher, rx)
    }

    fn mock_block(number: u64, hash: B256, parent: B256, ts: u64) -> alloy_rpc_types_eth::Block {
        let mut b: alloy_rpc_types_eth::Block = alloy_rpc_types_eth::Block::default();
        b.header.hash = hash;
        b.header.inner.number = number;
        b.header.inner.parent_hash = parent;
        b.header.inner.timestamp = ts;
        b
    }

    #[test]
    fn listener_guard_requires_the_bound_direct_loopback_url() {
        let listener = "127.0.0.1:18645".parse().unwrap();
        let direct = Url::parse("http://127.0.0.1:18645").unwrap();
        assert!(owns_endpoint(Some(listener), &direct));
        assert!(!owns_endpoint(None, &direct));
        assert!(!owns_endpoint(
            Some("0.0.0.0:18645".parse().unwrap()),
            &direct
        ));
        for url in [
            "http://localhost:18645",
            "http://127.0.0.1:18646",
            "http://[::1]:18645",
            "https://127.0.0.1:18645",
            "http://user@127.0.0.1:18645",
            "http://127.0.0.1:18645/forward",
            "http://127.0.0.1:18645/?upstream=other",
            "http://127.0.0.1:18645/#fragment",
        ] {
            assert!(
                !owns_endpoint(Some(listener), &url.parse().unwrap()),
                "{url}"
            );
        }
        let v6 = "[::1]:18645".parse().unwrap();
        assert!(owns_endpoint(
            Some(v6),
            &"http://[::1]:18645".parse().unwrap()
        ));
    }

    #[tokio::test]
    async fn only_owned_listener_scans_the_notified_hash_and_timer_still_reads_latest() {
        use serde_json::json;
        let parent = B256::repeat_byte(1);
        let hint = mock_block(42, B256::repeat_byte(2), parent, 1060);
        let sibling = mock_block(42, B256::repeat_byte(3), parent, 1061);
        for qualified in [true, false] {
            let expected = if qualified { &hint } else { &sibling };
            let mut replies = Vec::new();
            if !qualified {
                replies.push(json!({"result": sibling}));
            }
            replies.extend([
                json!({"result":[]}),
                json!({"result":[]}),
                json!({"result":expected}),
            ]);
            let (url, server) = crate::submitter::tests::rpc_server(replies, false).await;
            let listener =
                qualified.then(|| SocketAddr::from(([127, 0, 0, 1], url.port().unwrap())));
            let mut config = test_watcher().0.inner.config.clone();
            config.rpc_url = url;
            let tip = hint.header.hash;
            let mut watcher = L1Watcher::with_embedded_listener(
                config,
                Arc::new(|_| None),
                listener,
                move || Some((42, tip)),
            )
            .unwrap();
            let (tx, changes) = broadcast::channel(1);
            let worker = tokio::spawn(watcher.clone().wake_on_canonical_headers(
                changes,
                |block: &alloy_rpc_types_eth::Block| {
                    Some(BlockSnapshot::from_header(
                        block.header.hash,
                        &block.header.inner,
                    ))
                },
            ));
            let mut rx = watcher.subscribe();
            let provider = watcher.rpc_provider();
            let mut state = WatcherState::new(3);
            state.push_canonical(41, parent);
            let mut ticker = interval_at(Instant::now() + Duration::from_secs(30), POLL_INTERVAL);
            tx.send(hint.clone()).unwrap();
            let trigger = watcher.wait_for_scan(&mut ticker).await;
            assert!(matches!(trigger, ScanTrigger::Notification(h) if h.is_some()==qualified));
            watcher
                .scan_on_trigger(&provider, &mut state, 1, false, trigger, false)
                .await
                .unwrap();
            assert!(
                matches!(rx.try_recv().unwrap(), L1Event::NewHead{block_hash,..} if block_hash==expected.header.hash)
            );
            assert!(
                matches!(rx.try_recv().unwrap(), L1Event::ScanComplete{block_hash,..} if block_hash==expected.header.hash)
            );
            ticker.reset_immediately();
            let trigger = watcher.wait_for_scan(&mut ticker).await;
            assert_eq!(trigger, ScanTrigger::Timer);
            watcher
                .scan_on_trigger(&provider, &mut state, 2, false, trigger, false)
                .await
                .unwrap();
            let calls = server.await.unwrap();
            let (timer, wake) = calls.split_last().unwrap();
            assert_eq!(timer["method"], "eth_getBlockByNumber");
            assert_eq!(timer["params"][0], "latest");
            let logs = if qualified {
                wake
            } else {
                assert_eq!(wake[0]["method"], timer["method"]);
                assert_eq!(wake[0]["params"], timer["params"]);
                &wake[1..]
            };
            assert_eq!(logs.len(), 2);
            for call in logs {
                assert_eq!(call["method"], "eth_getLogs");
                let filter = &call["params"][0];
                if qualified {
                    assert_eq!(filter["blockHash"], json!(tip));
                    assert!(filter.get("fromBlock").is_none() && filter.get("toBlock").is_none());
                } else {
                    assert!(filter.get("blockHash").is_none());
                    assert_eq!(filter["fromBlock"], "0x2a");
                    assert_eq!(filter["toBlock"], "0x2a");
                }
            }
            assert!(rx.try_recv().is_err());
            drop(tx);
            worker.await.unwrap();
        }
    }

    #[tokio::test]
    async fn owned_listener_refuses_redirects() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = socket.local_addr().unwrap();
        let mut config = test_watcher().0.inner.config.clone();
        config.rpc_url = format!("http://{addr}/").parse().unwrap();
        let url = config.rpc_url.clone();
        let watcher =
            L1Watcher::with_embedded_listener(config, Arc::new(|_| None), Some(addr), || None)
                .unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = socket.accept().await.unwrap();
            assert!(stream.read(&mut [0; 4096]).await.unwrap() > 0);
            stream.write_all(b"HTTP/1.1 307 Temporary Redirect\r\nLocation: /forward\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
        });
        let response = watcher
            .inner
            .embedded
            .as_ref()
            .unwrap()
            .client
            .get(url)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), rpc_http::StatusCode::TEMPORARY_REDIRECT);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn reorg_lag_and_closure_clear_owned_header_hints() {
        let mut config = test_watcher().0.inner.config.clone();
        let addr = SocketAddr::from(([127, 0, 0, 1], 18645));
        config.rpc_url = format!("http://{addr}").parse().unwrap();
        let watcher =
            L1Watcher::with_embedded_listener(config, Arc::new(|_| None), Some(addr), || None)
                .unwrap();
        let block = mock_block(42, B256::repeat_byte(2), B256::repeat_byte(1), 1060);
        let head = Some(BlockSnapshot::from_header(
            block.header.hash,
            &block.header.inner,
        ));
        for lagged in [false, true] {
            let mut wakes = watcher.inner.rescan.subscribe();
            let (tx, changes) = broadcast::channel(1);
            watcher.inner.rescan.send_replace(head);
            assert_eq!(*wakes.borrow_and_update(), head);
            tx.send(if lagged { head } else { None }).unwrap();
            if lagged {
                tx.send(head).unwrap();
            }
            let worker = tokio::spawn(watcher.clone().wake_on_canonical_headers(changes, |h| *h));
            wakes.changed().await.unwrap();
            assert_eq!(*wakes.borrow_and_update(), None);
            tx.send(head).unwrap();
            wakes.changed().await.unwrap();
            assert_eq!(*wakes.borrow_and_update(), head);
            drop(tx);
            worker.await.unwrap();
            wakes.changed().await.unwrap();
            assert_eq!(*wakes.borrow(), None);
        }
    }

    #[tokio::test]
    async fn hydration_rescan_reuses_parent_blobs_but_refetches_on_reinclusion() {
        use crate::blob_source::test_support::{BlobFixture, beacon, timing};
        use std::sync::atomic::{AtomicBool, Ordering};

        for child in [true, false] {
            let mut batch = BlobFixture::new();
            let original = batch.block.clone();
            let head = BlockSnapshot::from_header(original.header.hash, &original.header.inner);
            let new_hash = B256::repeat_byte(0x77);
            let latest = if child {
                mock_block(43, new_hash, head.hash, head.timestamp + 12)
            } else {
                mock_block(42, new_hash, head.parent_hash, head.timestamp)
            };
            let latest_number = latest.header.number;
            let mut responses = timing();
            responses.push(("eth/v1/beacon/blobs/5", 200, batch.blobs.clone()));
            if !child {
                responses.push(("eth/v1/beacon/blobs/5", 200, batch.blobs.clone()));
            }
            let (url, server) = beacon(responses).await;
            let mut config = test_watcher().0.inner.config.clone();
            let addr = SocketAddr::from(([127, 0, 0, 1], 18645));
            config.rpc_url = format!("http://{addr}").parse().unwrap();
            config.beacon_url = Some(url);
            let first_tip_read = AtomicBool::new(true);
            let watcher = L1Watcher::with_embedded_listener(
                config,
                Arc::new(|_| Some(alloy_eips::eip7840::BlobParams::cancun())),
                Some(addr),
                move || {
                    Some(if first_tip_read.swap(false, Ordering::Relaxed) {
                        (head.number, head.hash)
                    } else {
                        (latest_number, new_hash)
                    })
                },
            )
            .unwrap();

            let replies = Asserter::new();
            let provider = ProviderBuilder::new().connect_mocked_client(replies.clone());
            batch.scan_replies(&replies);
            replies.push_success(&original);
            replies.push_success(&latest);
            if child {
                replies.push_success(&original); // walk back to the seeded tip
            } else {
                batch.block.header.hash = new_hash;
                batch.log.block_hash = Some(new_hash);
                batch.tx.block_hash = Some(new_hash);
            }
            batch.scan_replies(&replies);
            replies.push_success(&batch.block);
            if child {
                replies.push_success(&latest);
                replies.push_success(&original);
            }
            let mut state = WatcherState::new(3);
            state.push_canonical(41, head.parent_hash);
            let mut events = watcher.subscribe();
            watcher
                .scan_on_trigger(
                    &provider,
                    &mut state,
                    1,
                    false,
                    ScanTrigger::Notification(Some(head)),
                    false,
                )
                .await
                .unwrap();
            if child {
                assert!(
                    matches!(events.try_recv().unwrap(), L1Event::NewHead {block_hash,..} if block_hash==head.hash)
                );
            }
            assert!(
                matches!(events.try_recv().unwrap(), L1Event::NewHead {block_hash,..} if block_hash==new_hash)
            );
            assert!(
                matches!(events.try_recv().unwrap(), L1Event::BatchPosted {l1_block_hash,operations_payload,..} if l1_block_hash==batch.block.header.hash && operations_payload==batch.payload)
            );
            assert!(
                matches!(events.try_recv().unwrap(), L1Event::ScanComplete {block_hash,..} if block_hash==new_hash)
            );
            assert_eq!(state.tip(), Some((latest_number, new_hash)));
            assert!(events.try_recv().is_err());
            assert!(replies.read_q().is_empty());
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn incomplete_notified_batch_waits_for_retry_and_rereads_http_head() {
        use crate::blob_source::test_support::{BlobFixture, beacon, timing};
        use serde_json::json;

        let fixture = BlobFixture::new();
        let mut responses = timing();
        responses.push(("eth/v1/beacon/blobs/5", 200, json!({"data":[]})));
        let (beacon_url, beacon_server) = beacon(responses).await;
        let header = &fixture.block.header;
        let head = BlockSnapshot::from_header(header.hash, &header.inner);
        let mut config = test_watcher().0.inner.config.clone();
        let addr = SocketAddr::from(([127, 0, 0, 1], 18645));
        config.rpc_url = format!("http://{addr}").parse().unwrap();
        config.rollup_id = 1;
        config.beacon_url = Some(beacon_url);
        let watcher = L1Watcher::with_embedded_listener(
            config,
            Arc::new(|_| Some(alloy_eips::eip7840::BlobParams::cancun())),
            Some(addr),
            move || Some((head.number, head.hash)),
        )
        .unwrap();
        let mut events = watcher.subscribe();
        let replies = Asserter::new();
        let provider = ProviderBuilder::new().connect_mocked_client(replies.clone());
        let mut state = WatcherState::new(3);
        state.push_canonical(41, head.parent_hash);
        let hint = ScanTrigger::Notification(Some(head));
        fixture.scan_replies(&replies);
        replies.push_success(&fixture.block);
        let error = watcher
            .scan_on_trigger(&provider, &mut state, 1, false, hint, false)
            .await
            .unwrap_err();
        assert!(matches!(error, L1Error::SourceIncomplete { block: 42, .. }));
        assert_eq!(state.tip(), Some((41, head.parent_hash)));
        assert!(events.try_recv().is_err());
        assert!(replies.read_q().is_empty());
        beacon_server.await.unwrap();

        // Supply the same eligible hint. Only HTTP sees the replacement sibling.
        let sibling = mock_block(
            42,
            B256::repeat_byte(0x77),
            head.parent_hash,
            head.timestamp,
        );
        replies.push_success(&sibling);
        replies.push_success(&Vec::<alloy_rpc_types_eth::Log>::new());
        replies.push_success(&Vec::<alloy_rpc_types_eth::Log>::new());
        watcher
            .scan_on_trigger(&provider, &mut state, 2, false, hint, true)
            .await
            .unwrap();
        assert!(
            matches!(events.try_recv().unwrap(),L1Event::NewHead{block_hash,..} if block_hash==sibling.header.hash)
        );
        assert!(
            matches!(events.try_recv().unwrap(),L1Event::ScanComplete{block_hash,..} if block_hash==sibling.header.hash)
        );
        assert!(events.try_recv().is_err());
        assert!(replies.read_q().is_empty());
    }

    #[tokio::test]
    async fn unavailable_blob_observations_preserve_progress_across_finality() {
        use crate::blob_source::test_support::{BlobFixture, beacon, timing};
        use serde_json::json;
        for finalized in [false, true] {
            for case in [
                "missing",
                "pruned",
                "temporary",
                "malformed",
                "short_blob",
                "bad_commitment",
            ] {
                let fixture = BlobFixture::new();
                let mut responses = timing();
                match case {
                    "missing" => {
                        responses.push(("eth/v1/beacon/blobs/5", 200, json!({"data": []})))
                    }
                    "pruned" => {
                        responses.push(("eth/v1/beacon/blobs/5", 404, json!({})));
                        responses.push(("eth/v1/beacon/blob_sidecars/5", 404, json!({})));
                    }
                    "temporary" => responses.push(("eth/v1/beacon/blobs/5", 503, json!({}))),
                    "malformed" => {
                        responses.push(("eth/v1/beacon/blobs/5", 200, json!({"data": [{}]})))
                    }
                    "short_blob" => {
                        responses.push(("eth/v1/beacon/blobs/5", 200, json!({"data": ["0x00"]})))
                    }
                    "bad_commitment" => {
                        responses.push(("eth/v1/beacon/blobs/5", 405, json!({})));
                        responses.push((
                            "eth/v1/beacon/blob_sidecars/5",
                            200,
                            json!({"data": [{
                                "blob": fixture.blobs["data"][0],
                                "kzg_commitment": format!("0x{}", "00".repeat(48)),
                            }]}),
                        ));
                    }
                    _ => unreachable!(),
                }
                responses.push(("eth/v1/beacon/blobs/5", 200, fixture.blobs.clone()));
                let (url, server) = beacon(responses).await;
                let watcher = L1Watcher::new(L1WatcherConfig {
                    rpc_url: "http://127.0.0.1:1".parse().unwrap(),
                    beacon_url: Some(url),
                    eez: alloy_primitives::Address::ZERO,
                    rollup_id: 1,
                    reorg_max_depth: 3,
                });
                let mut rx = watcher.subscribe();
                let replies = Asserter::new();
                let provider = ProviderBuilder::new().connect_mocked_client(replies.clone());
                let parent = fixture.block.header.parent_hash;
                let mut state = WatcherState::new(3);
                state.push_canonical(41, parent);
                if finalized {
                    replies.push_success(&fixture.block);
                    watcher
                        .refresh_finalized(&provider, &mut state)
                        .await
                        .unwrap();
                    assert!(matches!(
                        rx.try_recv().unwrap(),
                        L1Event::Finalized {
                            block_number: 42,
                            ..
                        }
                    ));
                }
                for unavailable in [true, false] {
                    replies.push_success(&fixture.block);
                    fixture.scan_replies(&replies);
                    replies.push_success(&fixture.block);
                    let result = watcher
                        .poll_cycle(&provider, &mut state, 1, false, None)
                        .await;
                    if unavailable {
                        let error = result.unwrap_err();
                        assert!(
                            !error.is_terminal(),
                            "{case}, finalized={finalized}: {error}"
                        );
                        if matches!(case, "missing" | "pruned" | "temporary") {
                            assert!(error.is_source_incomplete(), "{error}");
                        } else {
                            assert!(error.is_transport(), "{error}");
                        }
                        assert_eq!(state.tip(), Some((41, parent)));
                        assert!(
                            rx.try_recv().is_err(),
                            "no head, batch or scan completion on unavailable data"
                        );
                    } else {
                        result.unwrap();
                        assert_eq!(state.tip(), Some((42, fixture.block.header.hash)));
                        assert!(matches!(
                            rx.try_recv().unwrap(),
                            L1Event::NewHead {
                                block_number: 42,
                                ..
                            }
                        ));
                        assert!(
                            matches!(rx.try_recv().unwrap(), L1Event::BatchPosted { ref operations_payload, .. } if *operations_payload == fixture.payload)
                        );
                        assert!(matches!(
                            rx.try_recv().unwrap(),
                            L1Event::ScanComplete {
                                block_number: 42,
                                ..
                            }
                        ));
                        assert!(rx.try_recv().is_err());
                    }
                }
                server.await.unwrap();
            }
        }
    }

    #[tokio::test]
    async fn canonical_notification_wakes_scan_before_periodic_deadline() {
        use std::task::{Context, Poll, Waker};
        let (mut watcher, mut events) = test_watcher();
        let mut ticker = interval_at(Instant::now() + Duration::from_secs(30), POLL_INTERVAL);
        let mut context = Context::from_waker(Waker::noop());
        let wake = watcher.inner.rescan.clone();
        {
            let mut waiting = std::pin::pin!(watcher.wait_for_scan(&mut ticker));
            assert!(waiting.as_mut().poll(&mut context).is_pending());
            wake.send_replace(None);
            assert_eq!(
                waiting.as_mut().poll(&mut context),
                Poll::Ready(ScanTrigger::Notification(None))
            );
        }
        assert!(
            events.try_recv().is_err(),
            "a wakeup is not canonical evidence"
        );
        // A notification arriving during a scan remains available to the next
        // scan; repeated changes coalesce instead of creating concurrent scans.
        wake.send_replace(None);
        wake.send_replace(None);
        assert_eq!(
            watcher.wait_for_scan(&mut ticker).await,
            ScanTrigger::Notification(None)
        );
        {
            let mut waiting = std::pin::pin!(watcher.wait_for_scan(&mut ticker));
            assert!(waiting.as_mut().poll(&mut context).is_pending());
        }
        ticker.reset_immediately();
        assert_eq!(watcher.wait_for_scan(&mut ticker).await, ScanTrigger::Timer);
    }

    #[tokio::test]
    async fn lagged_and_closed_notifications_preserve_scan_and_timer_fallback() {
        use std::task::{Context, Waker};
        let (mut watcher, mut events) = test_watcher();
        let (tx, changes) = broadcast::channel(1);
        for value in 0..4 {
            tx.send(value).unwrap();
        }
        drop(tx);
        watcher.clone().wake_on_canonical_changes(changes).await;
        let mut ticker = interval_at(Instant::now() + Duration::from_secs(30), POLL_INTERVAL);
        assert_eq!(
            watcher.wait_for_scan(&mut ticker).await,
            ScanTrigger::Notification(None)
        );
        {
            let mut waiting = std::pin::pin!(watcher.wait_for_scan(&mut ticker));
            assert!(
                waiting
                    .as_mut()
                    .poll(&mut Context::from_waker(Waker::noop()))
                    .is_pending(),
                "a closed notification channel must not make scanning spin"
            );
        }
        assert!(events.try_recv().is_err());
        ticker.reset_immediately();
        assert_eq!(watcher.wait_for_scan(&mut ticker).await, ScanTrigger::Timer);
    }

    #[tokio::test]
    async fn notification_scans_do_not_accelerate_finality_refresh_or_duplicate_heads() {
        let (watcher, mut events) = test_watcher();
        let replies = Asserter::new();
        let provider = ProviderBuilder::new().connect_mocked_client(replies.clone());
        let head = mock_block(10, B256::with_last_byte(10), B256::with_last_byte(9), 50);
        let mut state = WatcherState::new(3);
        state.push_canonical(10, head.header.hash);
        // Even the sixth scan must not refresh finality unless its timer is due.
        replies.push_success(&head);
        watcher
            .poll_cycle(&provider, &mut state, 6, false, None)
            .await
            .unwrap();
        assert!(events.try_recv().is_err());
        // Conversely a periodic finality refresh does not depend on the total
        // number of scans, and the unchanged head emits no duplicate NewHead.
        replies.push_success(&head);
        replies.push_success(&mock_block(5, B256::with_last_byte(5), B256::ZERO, 25));
        watcher
            .poll_cycle(&provider, &mut state, 7, true, None)
            .await
            .unwrap();
        assert!(matches!(
            events.try_recv().unwrap(),
            L1Event::Finalized {
                block_number: 5,
                ..
            }
        ));
        assert!(events.try_recv().is_err());
    }

    /// Far-behind catch-up advances the ring ONE chunk per poll cycle and
    /// emits NewHead at the chunk boundary — not at the far target.
    #[tokio::test]
    async fn far_behind_catch_up_steps_one_chunk_per_tick() {
        let (watcher, mut rx) = test_watcher();
        let asserter = Asserter::new();
        let provider = ProviderBuilder::new().connect_mocked_client(asserter.clone());

        let tip_hash = B256::with_last_byte(0xAA);
        let latest_hash = B256::with_last_byte(0xBB);
        let latest_parent = B256::with_last_byte(0xB0);
        let boundary_hash = B256::with_last_byte(0xCC);
        let mut state = WatcherState::new(3);
        state.push_canonical(10, tip_hash);

        // ── Tick 1: latest=200_000, tip=10 → far behind. Expect ONE chunk
        // [11, 100_010] then ring reseed at the boundary.
        // Call order: latest, block #10 (canonical check), block
        // #100_010 (chunk boundary), 2× get_logs. The gap exceeds the
        // ring depth, so no parent-hash walk-back runs.
        asserter.push_success(&mock_block(200_000, latest_hash, latest_parent, 5_000));
        asserter.push_success(&mock_block(10, tip_hash, B256::with_last_byte(9), 10));
        asserter.push_success(&mock_block(
            100_010,
            boundary_hash,
            B256::with_last_byte(4),
            3_000,
        ));
        asserter.push_success(&serde_json::json!([])); // BatchPosted logs
        asserter.push_success(&serde_json::json!([])); // winner logs

        watcher
            .poll_cycle(&provider, &mut state, 1, false, None)
            .await
            .expect("chunk step succeeds");

        assert_eq!(
            state.tip(),
            Some((100_010, boundary_hash)),
            "ring reseeds at chunk boundary"
        );
        assert_eq!(
            state.recent.len(),
            1,
            "mid-catch-up boundary stays single-entry — out of real reorg reach"
        );
        match rx.try_recv().expect("one event emitted") {
            L1Event::NewHead {
                block_number,
                block_hash,
                timestamp,
            } => {
                assert_eq!(block_number, 100_010);
                assert_eq!(block_hash, boundary_hash);
                assert_eq!(timestamp, 3_000);
            }
            other => panic!("expected NewHead at boundary, got {other:?}"),
        }
        assert!(matches!(rx.try_recv().unwrap(), L1Event::ScanComplete {
            block_number: 100010, block_hash
        } if block_hash == boundary_hash));
        assert!(rx.try_recv().is_err(), "no further events on tick 1");

        // ── Tick 2: same latest → final chunk [100_011, 200_000]. Boundary
        // == latest (shortcut path, no extra boundary fetch); at the tip
        // the ring refills an ancestor window (2 extra by-hash fetches).
        let ancestor1_hash = B256::with_last_byte(0xA1);
        let ancestor2_hash = B256::with_last_byte(0xA2);
        asserter.push_success(&mock_block(200_000, latest_hash, latest_parent, 5_000));
        asserter.push_success(&mock_block(
            100_010,
            boundary_hash,
            B256::with_last_byte(4),
            3_000,
        ));
        asserter.push_success(&serde_json::json!([]));
        asserter.push_success(&serde_json::json!([]));
        // Ancestor window: parent of latest, then grandparent.
        asserter.push_success(&mock_block(199_999, latest_parent, ancestor2_hash, 4_999));
        asserter.push_success(&mock_block(199_998, ancestor2_hash, ancestor1_hash, 4_998));

        watcher
            .poll_cycle(&provider, &mut state, 2, false, None)
            .await
            .expect("final chunk succeeds");

        assert_eq!(
            state.tip(),
            Some((200_000, latest_hash)),
            "ring reaches latest"
        );
        assert_eq!(
            state.recent.len(),
            3,
            "final at-tip boundary refills a full ancestor window"
        );
        assert_eq!(state.lookup_hash(latest_parent), Some(199_999));
        match rx.try_recv().expect("one event emitted") {
            L1Event::NewHead {
                block_number,
                block_hash,
                ..
            } => {
                assert_eq!(block_number, 200_000);
                assert_eq!(block_hash, latest_hash);
            }
            other => panic!("expected NewHead at latest, got {other:?}"),
        }
    }

    /// A one-block reorg right after far-behind catch-up completes must
    /// find its ancestor in the refilled ring — Reorg, not ReorgTooDeep.
    #[tokio::test]
    async fn shallow_reorg_after_far_behind_recovers() {
        let (watcher, mut rx) = test_watcher();
        let asserter = Asserter::new();
        let provider = ProviderBuilder::new().connect_mocked_client(asserter.clone());

        let tip_hash = B256::with_last_byte(0xAA);
        let latest_hash = B256::with_last_byte(0xBB);
        let latest_parent = B256::with_last_byte(0xB0);
        let grandparent_hash = B256::with_last_byte(0xA2);
        let mut state = WatcherState::new(3);
        state.push_canonical(10, tip_hash);

        // ── Tick 1: gap (10 → 50_000) is far behind but fits in one
        // LOG_SCAN_CHUNK_BLOCKS chunk, so the boundary lands directly on
        // the live tip and the ring refills a 3-entry ancestor window.
        asserter.push_success(&mock_block(50_000, latest_hash, latest_parent, 5_000));
        asserter.push_success(&mock_block(10, tip_hash, B256::with_last_byte(9), 10)); // at_old_height check
        asserter.push_success(&serde_json::json!([])); // BatchPosted logs
        asserter.push_success(&serde_json::json!([])); // winner logs
        asserter.push_success(&mock_block(49_999, latest_parent, grandparent_hash, 4_999));
        asserter.push_success(&mock_block(
            49_998,
            grandparent_hash,
            B256::with_last_byte(0xA1),
            4_998,
        ));

        watcher
            .poll_cycle(&provider, &mut state, 1, false, None)
            .await
            .expect("catch-up chunk succeeds");

        assert_eq!(
            state.recent.len(),
            3,
            "final boundary refills a full window"
        );
        assert_eq!(state.tip(), Some((50_000, latest_hash)));
        assert_eq!(
            state.lookup_hash(latest_parent),
            Some(49_999),
            "one hop back is in the ring"
        );
        match rx.try_recv().expect("NewHead at boundary") {
            L1Event::NewHead { block_number, .. } => assert_eq!(block_number, 50_000),
            other => panic!("expected NewHead, got {other:?}"),
        }
        assert!(matches!(rx.try_recv().unwrap(), L1Event::ScanComplete {
            block_number: 50000, block_hash
        } if block_hash == latest_hash));
        assert!(rx.try_recv().is_err(), "nothing else on tick 1");

        // ── Tick 2: a one-block reorg replaces the tip — same height,
        // new hash, parent = the ancestor the window just seeded. This
        // must recover via Reorg, not ReorgTooDeep.
        let replacement_hash = B256::with_last_byte(0xDD);
        asserter.push_success(&mock_block(50_000, replacement_hash, latest_parent, 5_001));
        asserter.push_success(&serde_json::json!([])); // BatchPosted logs
        asserter.push_success(&serde_json::json!([])); // winner logs
        asserter.push_success(&mock_block(50_000, replacement_hash, latest_parent, 5_001)); // fill_forward by-hash

        watcher
            .poll_cycle(&provider, &mut state, 2, false, None)
            .await
            .expect("shallow reorg recovers, not ReorgTooDeep");

        match rx.try_recv().expect("Reorg event") {
            L1Event::Reorg {
                common_ancestor_number,
                common_ancestor_hash,
                old_head_hash,
                new_head_number,
                new_head_hash,
            } => {
                assert_eq!(common_ancestor_number, 49_999);
                assert_eq!(common_ancestor_hash, latest_parent);
                assert_eq!(old_head_hash, latest_hash);
                assert_eq!(new_head_number, 50_000);
                assert_eq!(new_head_hash, replacement_hash);
            }
            other => panic!("expected Reorg, got {other:?}"),
        }
        match rx.try_recv().expect("NewHead after reorg") {
            L1Event::NewHead {
                block_number,
                block_hash,
                ..
            } => {
                assert_eq!(block_number, 50_000);
                assert_eq!(block_hash, replacement_hash);
            }
            other => panic!("expected NewHead, got {other:?}"),
        }
        assert!(matches!(rx.try_recv().unwrap(), L1Event::ScanComplete {
            block_number: 50000, block_hash
        } if block_hash == replacement_hash));
        assert!(rx.try_recv().is_err(), "nothing else emitted");
        assert_eq!(state.tip(), Some((50_000, replacement_hash)));
    }

    #[tokio::test]
    async fn incomplete_outcome_metadata_preserves_watcher_progress() {
        use alloy_primitives::U256;
        use alloy_sol_types::SolEvent;
        use eez_protocol::abi::{L2ExecutionPerformed, L2TxSkipped};

        for path in ["extension", "catchup", "walkback", "reorg"] {
            for (event, fields) in [
                (
                    "L2ExecutionPerformed",
                    &[
                        "blockNumber",
                        "blockHash",
                        "transactionHash",
                        "transactionIndex",
                        "logIndex",
                    ][..],
                ),
                ("L2TxSkipped", &["blockHash", "transactionHash"][..]),
            ] {
                for field in fields {
                    let (watcher, mut rx) = test_watcher();
                    let replies = Asserter::new();
                    let provider = ProviderBuilder::new().connect_mocked_client(replies.clone());
                    let ancestor = B256::with_last_byte(9);
                    let tip = B256::with_last_byte(10);
                    let next = B256::with_last_byte(11);
                    let latest = B256::with_last_byte(12);
                    let boundary = B256::with_last_byte(13);
                    let mut state = WatcherState::new(3);
                    state.push_canonical(9, ancestor);
                    state.push_canonical(10, tip);
                    let data = if event == "L2ExecutionPerformed" {
                        L2ExecutionPerformed {
                            rollupId: 1,
                            newRoot: B256::ZERO,
                            etherBalance: U256::ZERO,
                        }
                        .encode_log_data()
                    } else {
                        L2TxSkipped {
                            transientIdx: U256::ZERO,
                            revertData: vec![1].into(),
                        }
                        .encode_log_data()
                    };
                    let valid = serde_json::to_value(alloy_rpc_types_eth::Log {
                        inner: alloy_primitives::Log {
                            address: alloy_primitives::Address::ZERO,
                            data,
                        },
                        block_hash: Some(next),
                        block_number: Some(11),
                        transaction_hash: Some(B256::with_last_byte(20)),
                        transaction_index: Some(0),
                        log_index: Some(0),
                        ..Default::default()
                    })
                    .unwrap();
                    let mut incomplete = valid.clone();
                    incomplete[*field] = serde_json::Value::Null;
                    let error_field = match *field {
                        "blockNumber" => "block_number",
                        "blockHash" => "block_hash",
                        "transactionHash" => "tx_hash",
                        "transactionIndex" => "transaction_index",
                        "logIndex" => "log_index",
                        _ => unreachable!(),
                    };
                    // Two failed observations followed by complete metadata. The
                    // actual scanner must reject the field, not a transport stub.
                    for tick in 1..=3 {
                        match path {
                            "extension" => replies.push_success(&mock_block(11, next, tip, 100)),
                            "catchup" => {
                                replies.push_success(&mock_block(200_000, latest, next, 5_000));
                                replies.push_success(&mock_block(10, tip, ancestor, 10));
                                replies.push_success(&mock_block(100_010, boundary, next, 3_000));
                            }
                            "walkback" => {
                                replies.push_success(&mock_block(12, latest, next, 120));
                                replies.push_success(&mock_block(11, next, tip, 110));
                            }
                            "reorg" => {
                                replies.push_success(&mock_block(11, latest, next, 110));
                                replies.push_success(&mock_block(10, next, ancestor, 100));
                            }
                            _ => unreachable!(),
                        }
                        replies.push_success(&serde_json::json!([]));
                        replies.push_success(&serde_json::json!([if tick < 3 {
                            &incomplete
                        } else {
                            &valid
                        }]));
                        if tick == 3 && matches!(path, "walkback" | "reorg") {
                            let height = if path == "reorg" { 11 } else { 12 };
                            replies.push_success(&mock_block(height, latest, next, 120));
                            replies.push_success(&mock_block(
                                height - 1,
                                next,
                                if path == "reorg" { ancestor } else { tip },
                                110,
                            ));
                        }
                        let result = watcher
                            .poll_cycle(&provider, &mut state, tick, false, None)
                            .await;
                        if tick < 3 {
                            let error = result
                                .expect_err("incomplete outcome must reach scanner rejection");
                            assert!(
                                matches!(error, L1Error::Provider(ref reason)
                                if reason == &format!("{event} log missing {error_field}")),
                                "{path}: {error}"
                            );
                            assert!(!error.is_terminal());
                            let retained = if path == "reorg" {
                                (9, ancestor)
                            } else {
                                (10, tip)
                            };
                            assert_eq!(state.tip(), Some(retained), "{path}/{event}/{field}");
                            // A detected reorg may retract the old tip before scanning;
                            // it must never publish replacement heads or completion.
                            if path == "reorg" && tick == 1 {
                                assert!(matches!(
                                    rx.try_recv().unwrap(),
                                    L1Event::Reorg {
                                        common_ancestor_number: 9,
                                        ..
                                    }
                                ));
                            }
                            assert!(rx.try_recv().is_err(), "incomplete scan leaked progress");
                        } else {
                            result.unwrap();
                            let expected = match path {
                                "extension" => (11, next),
                                "catchup" => (100_010, boundary),
                                "walkback" => (12, latest),
                                "reorg" => (11, latest),
                                _ => unreachable!(),
                            };
                            assert_eq!(state.tip(), Some(expected));
                            let mut completed = 0;
                            while let Ok(event) = rx.try_recv() {
                                match event {
                                    L1Event::NewHead { .. } => {}
                                    L1Event::ScanComplete {
                                        block_number,
                                        block_hash,
                                    } => {
                                        assert_eq!((block_number, block_hash), expected);
                                        completed += 1;
                                    }
                                    other => panic!(
                                        "unexpected event after restored metadata: {other:?}"
                                    ),
                                }
                            }
                            assert_eq!(completed, 1);
                        }
                    }
                }
            }
        }
    }

    /// A failed chunk scan advances nothing: ring tip unchanged, zero
    /// events emitted. The next tick retries the same range for free.
    #[tokio::test]
    async fn far_behind_chunk_failure_advances_nothing() {
        let (watcher, mut rx) = test_watcher();
        let asserter = Asserter::new();
        let provider = ProviderBuilder::new().connect_mocked_client(asserter.clone());

        let tip_hash = B256::with_last_byte(0xAA);
        let mut state = WatcherState::new(3);
        state.push_canonical(10, tip_hash);

        asserter.push_success(&mock_block(
            200_000,
            B256::with_last_byte(0xBB),
            B256::with_last_byte(0xB0),
            5_000,
        ));
        asserter.push_success(&mock_block(10, tip_hash, B256::with_last_byte(9), 10));
        asserter.push_success(&mock_block(
            100_010,
            B256::with_last_byte(0xCC),
            B256::with_last_byte(4),
            3_000,
        ));
        asserter.push_failure_msg("injected: range scan failed"); // first get_logs

        watcher
            .poll_cycle(&provider, &mut state, 1, false, None)
            .await
            .expect_err("injected failure must propagate");

        assert_eq!(
            state.tip(),
            Some((10, tip_hash)),
            "tip unchanged on failure"
        );
        assert!(rx.try_recv().is_err(), "no events leaked on failure");
    }

    /// Old tip reorged out across the gap: the reorg tick emits exactly
    /// one Reorg, reseeds the ring at the common ancestor, and scans
    /// nothing — chunking resumes from the ancestor on later ticks.
    #[tokio::test]
    async fn far_behind_reorged_gap_emits_reorg_and_reseeds_at_ancestor() {
        let (watcher, mut rx) = test_watcher();
        let asserter = Asserter::new();
        let provider = ProviderBuilder::new().connect_mocked_client(asserter.clone());

        let stale_tip_hash = B256::with_last_byte(0xAA);
        let ancestor_hash = B256::with_last_byte(0x99);
        let replaced_hash = B256::with_last_byte(0xDD);
        let older_hash = B256::with_last_byte(0x88);
        let mut state = WatcherState::new(3);
        state.push_canonical(8, older_hash);
        state.push_canonical(9, ancestor_hash);
        state.push_canonical(10, stale_tip_hash);

        // latest, block #10 (≠ ring → reorged), then
        // find_common_ancestor_by_height: #10 (mismatch), #9 (match).
        asserter.push_success(&mock_block(
            200_000,
            B256::with_last_byte(0xBB),
            B256::with_last_byte(0xB0),
            5_000,
        ));
        asserter.push_success(&mock_block(10, replaced_hash, B256::with_last_byte(9), 10));
        asserter.push_success(&mock_block(10, replaced_hash, B256::with_last_byte(9), 10));
        asserter.push_success(&mock_block(9, ancestor_hash, B256::with_last_byte(8), 9));

        watcher
            .poll_cycle(&provider, &mut state, 1, false, None)
            .await
            .expect("reorg tick succeeds");

        assert_eq!(
            state.tip(),
            Some((9, ancestor_hash)),
            "ring reseeds at ancestor"
        );
        // Retreat KEEPS ancestors below `common`; clearing them would leave a
        // ring that can't walk back the next reorg.
        assert_eq!(state.lookup_hash(older_hash), Some(8), "ancestor 8 dropped");
        match rx.try_recv().expect("one event emitted") {
            L1Event::Reorg {
                common_ancestor_number,
                common_ancestor_hash,
                old_head_hash,
                ..
            } => {
                assert_eq!(common_ancestor_number, 9);
                assert_eq!(common_ancestor_hash, ancestor_hash);
                assert_eq!(old_head_hash, stale_tip_hash);
            }
            other => panic!("expected Reorg, got {other:?}"),
        }
        assert!(rx.try_recv().is_err(), "reorg tick emits nothing else");
    }

    /// +1 path: a failed log scan must leave the ring untouched so the
    /// identical range is retried next tick, not skipped forever.
    #[tokio::test]
    async fn extension_scan_failure_leaves_tip_then_retry_succeeds() {
        let (watcher, mut rx) = test_watcher();
        let asserter = Asserter::new();
        let provider = ProviderBuilder::new().connect_mocked_client(asserter.clone());

        let tip_hash = B256::with_last_byte(0xAA);
        let next_hash = B256::with_last_byte(0xBB);
        let mut state = WatcherState::new(3);
        state.push_canonical(10, tip_hash);

        // Tick 1: latest = 11 (extension by one). Scan runs before the
        // ring commits, so an injected failure must leave the tip alone.
        asserter.push_success(&mock_block(11, next_hash, tip_hash, 100));
        asserter.push_failure_msg("injected: log scan failed"); // first get_logs

        watcher
            .poll_cycle(&provider, &mut state, 1, false, None)
            .await
            .expect_err("injected failure must propagate");

        assert_eq!(
            state.tip(),
            Some((10, tip_hash)),
            "tip unchanged on failure"
        );
        assert!(rx.try_recv().is_err(), "no events leaked on failure");

        // Tick 2: identical range retried — this time the scan succeeds.
        asserter.push_success(&mock_block(11, next_hash, tip_hash, 100));
        asserter.push_success(&serde_json::json!([])); // BatchPosted logs
        asserter.push_success(&serde_json::json!([])); // winner logs

        watcher
            .poll_cycle(&provider, &mut state, 2, false, None)
            .await
            .expect("retry succeeds");

        assert_eq!(state.tip(), Some((11, next_hash)), "ring advances on retry");
        match rx.try_recv().expect("one event emitted") {
            L1Event::NewHead {
                block_number,
                block_hash,
                ..
            } => {
                assert_eq!(block_number, 11);
                assert_eq!(block_hash, next_hash);
            }
            other => panic!("expected NewHead, got {other:?}"),
        }
        assert!(matches!(rx.try_recv().unwrap(), L1Event::ScanComplete {
            block_number: 11, block_hash
        } if block_hash == next_hash));
        assert!(rx.try_recv().is_err(), "nothing else emitted on retry");
    }

    /// Walk-back path: a scan failure after a common ancestor is found
    /// must not advance the ring — retry re-walks and re-scans the
    /// identical range.
    #[tokio::test]
    async fn walk_back_scan_failure_leaves_tip_then_retry_succeeds() {
        let (watcher, mut rx) = test_watcher();
        let asserter = Asserter::new();
        let provider = ProviderBuilder::new().connect_mocked_client(asserter.clone());

        let tip_hash = B256::with_last_byte(0xAA); // height 10
        let h11 = B256::with_last_byte(0x11); // height 11, parent = tip_hash
        let h12 = B256::with_last_byte(0x12); // height 12 (latest), parent = h11
        let mut state = WatcherState::new(3);
        state.push_canonical(10, tip_hash);

        // Tick 1: latest = 12. walk_back_to_common fetches block 11 by
        // hash, whose parent (tip_hash) matches the ring at height 10 —
        // common ancestor found, no reorg. Scan over [11, 12] fails.
        asserter.push_success(&mock_block(12, h12, h11, 200));
        asserter.push_success(&mock_block(11, h11, tip_hash, 110)); // walk-back fetch
        asserter.push_failure_msg("injected: log scan failed"); // first get_logs

        watcher
            .poll_cycle(&provider, &mut state, 1, false, None)
            .await
            .expect_err("injected failure must propagate");

        assert_eq!(
            state.tip(),
            Some((10, tip_hash)),
            "tip unchanged on failure"
        );
        assert!(rx.try_recv().is_err(), "no events leaked on failure");

        // Tick 2: identical range retried — walk-back, scan, then
        // fill_forward's own block-by-hash fetches (h12, then h11).
        asserter.push_success(&mock_block(12, h12, h11, 200));
        asserter.push_success(&mock_block(11, h11, tip_hash, 110)); // walk-back fetch
        asserter.push_success(&serde_json::json!([])); // BatchPosted logs
        asserter.push_success(&serde_json::json!([])); // winner logs
        asserter.push_success(&mock_block(12, h12, h11, 200)); // fill_forward: by-hash h12
        asserter.push_success(&mock_block(11, h11, tip_hash, 110)); // fill_forward: by-hash h11

        watcher
            .poll_cycle(&provider, &mut state, 2, false, None)
            .await
            .expect("retry succeeds");

        assert_eq!(state.tip(), Some((12, h12)), "ring reaches latest");
        match rx.try_recv().expect("first event") {
            L1Event::NewHead { block_number, .. } => assert_eq!(block_number, 11),
            other => panic!("expected NewHead(11), got {other:?}"),
        }
        match rx.try_recv().expect("second event") {
            L1Event::NewHead { block_number, .. } => assert_eq!(block_number, 12),
            other => panic!("expected NewHead(12), got {other:?}"),
        }
        assert!(matches!(rx.try_recv().unwrap(), L1Event::ScanComplete {
            block_number: 12, block_hash
        } if block_hash == h12));
        assert!(rx.try_recv().is_err(), "nothing else emitted on retry");
    }

    /// Walk-back with a NARROWED (not failed) scan: the ring and NewHeads
    /// must stop at `reached`, never `latest` — the tail is next tick's.
    #[tokio::test]
    async fn walk_back_narrowed_scan_reseeds_ring_at_reached_not_latest() {
        let (watcher, mut rx) = test_watcher();
        let asserter = Asserter::new();
        let provider = ProviderBuilder::new().connect_mocked_client(asserter.clone());

        let tip_hash = B256::with_last_byte(0xAA); // height 10
        let h11 = B256::with_last_byte(0x11); // height 11, parent = tip_hash
        let h12 = B256::with_last_byte(0x12); // height 12, parent = h11
        let h13 = B256::with_last_byte(0x13); // height 13 (latest), parent = h12
        let mut state = WatcherState::new(3);
        state.push_canonical(10, tip_hash);

        // gap == reorg_max_depth → walk-back, not far-behind. Common ancestor
        // is 10, no reorg. The [11, 13] scan is too wide and halves to [11,12].
        asserter.push_success(&mock_block(13, h13, h12, 1_300));
        asserter.push_success(&mock_block(12, h12, h11, 1_200)); // walk-back fetch
        asserter.push_success(&mock_block(11, h11, tip_hash, 1_100)); // walk-back fetch
        asserter.push_failure_msg("query returned more than 10000 results"); // get_logs [11,13]
        asserter.push_success(&serde_json::json!([])); // get_logs [11,12] BatchPosted
        asserter.push_success(&serde_json::json!([])); // get_logs [11,12] winners
        asserter.push_success(&mock_block(12, h12, h11, 1_200)); // boundary fetch (reached != latest)
        asserter.push_success(&mock_block(12, h12, h11, 1_200)); // fill_forward: by-hash h12
        asserter.push_success(&mock_block(11, h11, tip_hash, 1_100)); // fill_forward: by-hash h11

        watcher
            .poll_cycle(&provider, &mut state, 1, false, None)
            .await
            .expect("narrowed scan must not propagate — reseeding at reached is the remedy");

        assert_eq!(
            state.tip(),
            Some((12, h12)),
            "ring reseeds at the NARROWED boundary, not latest (13)"
        );
        assert_eq!(state.recent.len(), 3);
        match rx.try_recv().expect("first event") {
            L1Event::NewHead { block_number, .. } => assert_eq!(block_number, 11),
            other => panic!("expected NewHead(11), got {other:?}"),
        }
        match rx.try_recv().expect("second event") {
            L1Event::NewHead { block_number, .. } => assert_eq!(block_number, 12),
            other => panic!("expected NewHead(12), got {other:?}"),
        }
        assert!(matches!(rx.try_recv().unwrap(), L1Event::ScanComplete {
            block_number: 12, block_hash
        } if block_hash == h12));
        assert!(
            rx.try_recv().is_err(),
            "NewHeads must stop at the narrowed boundary — none for 13"
        );
    }

    /// A seeded tip that still matches `latest` is a no-op cycle: no
    /// scan, no events, ring untouched.
    #[tokio::test]
    async fn seeded_tip_unchanged_emits_nothing() {
        let (watcher, mut rx) = test_watcher();
        let asserter = Asserter::new();
        let provider = ProviderBuilder::new().connect_mocked_client(asserter.clone());

        let hash = B256::with_last_byte(0x64);
        let mut state = WatcherState::new(3);
        state.push_canonical(100, hash);

        asserter.push_success(&mock_block(100, hash, B256::with_last_byte(0x63), 1_000));

        watcher
            .poll_cycle(&provider, &mut state, 1, false, None)
            .await
            .expect("no-op cycle succeeds");

        assert_eq!(state.tip(), Some((100, hash)), "tip unchanged");
        assert!(rx.try_recv().is_err(), "no events on unchanged tip");
    }

    fn scanned_batch(l1_block_number: u64, tx: u8) -> ScannedBatch {
        ScannedBatch {
            l1_block_number,
            l1_block_hash: B256::with_last_byte(
                u8::try_from(l1_block_number).expect("test block numbers fit in u8"),
            ),
            tx_hash: B256::with_last_byte(tx),
            tx_index: u64::from(tx),
            submitter: Address::ZERO,
            operations_payload: Bytes::new(),
            semantic_transactions: Default::default(),
            transaction_blob_hashes: Vec::new(),
            post_batch_input: Bytes::new(),
            state_applied: true,
            settlement: crate::scan::Settlement::NONE,
            claimed_current_root: None,
            claimed_new_root: None,
        }
    }

    fn emitted_flags(rx: &mut broadcast::Receiver<L1Event>) -> Vec<(B256, bool)> {
        let mut out = Vec::new();
        while let Ok(event) = rx.try_recv() {
            match event {
                L1Event::BatchPosted {
                    tx_hash,
                    last_in_l1_block,
                    ..
                } => out.push((tx_hash, last_in_l1_block)),
                other => panic!("expected BatchPosted, got {other:?}"),
            }
        }
        out
    }

    /// The flag gates the Deriver's safe advance, so only the block's last batch
    /// may carry it.
    #[test]
    fn last_in_l1_block_marks_only_each_block_final_batch() {
        let (watcher, mut rx) = test_watcher();

        // Block 100 holds two batches (two composers), block 101 holds one.
        watcher.emit_scanned_batches(
            100,
            101,
            vec![
                scanned_batch(100, 0xA1),
                scanned_batch(100, 0xA2),
                scanned_batch(101, 0xB1),
            ],
        );

        assert_eq!(
            emitted_flags(&mut rx),
            vec![
                (B256::with_last_byte(0xA1), false),
                (B256::with_last_byte(0xA2), true),
                (B256::with_last_byte(0xB1), true),
            ],
        );
    }

    /// A block with one batch must not defer: nothing follows it.
    #[test]
    fn sole_batch_in_l1_block_is_last() {
        let (watcher, mut rx) = test_watcher();

        watcher.emit_scanned_batches(100, 100, vec![scanned_batch(100, 0xC1)]);

        assert_eq!(
            emitted_flags(&mut rx),
            vec![(B256::with_last_byte(0xC1), true)],
        );
    }

    #[test]
    fn watcher_state_seeds_empty() {
        let state = WatcherState::new(64);
        assert!(state.tip().is_none());
        assert!(state.lookup_hash(B256::ZERO).is_none());
    }

    #[test]
    fn watcher_state_pushes_and_caps() {
        let mut state = WatcherState::new(3);
        for i in 0..5u64 {
            state.push_canonical(
                i,
                B256::with_last_byte(u8::try_from(i).expect("test index fits in u8")),
            );
        }
        assert_eq!(state.recent.len(), 3);
        assert_eq!(state.tip(), Some((4, B256::with_last_byte(4))));
        // Oldest two entries got dropped.
        assert!(state.lookup_hash(B256::with_last_byte(0)).is_none());
        assert!(state.lookup_hash(B256::with_last_byte(1)).is_none());
        assert_eq!(state.lookup_hash(B256::with_last_byte(2)), Some(2));
    }

    #[test]
    fn watcher_state_rewinds() {
        let mut state = WatcherState::new(10);
        for i in 0..8u64 {
            state.push_canonical(
                i,
                B256::with_last_byte(u8::try_from(i).expect("test index fits in u8")),
            );
        }
        state.rewind_to(4);
        assert_eq!(state.tip(), Some((4, B256::with_last_byte(4))));
        assert!(state.lookup_hash(B256::with_last_byte(5)).is_none());
        assert_eq!(state.lookup_hash(B256::with_last_byte(4)), Some(4));
    }

    /// Depth 0 is constructible (pub fields) and would empty the ring.
    #[test]
    fn zero_reorg_depth_still_keeps_a_usable_ring() {
        let mut state = WatcherState::new(0);
        state.push_canonical(9, B256::with_last_byte(9));
        assert_eq!(state.tip(), Some((9, B256::with_last_byte(9))));
    }

    /// Deterministic errors stop the loop; retryable ones must not.
    #[test]
    fn only_deterministic_errors_are_terminal() {
        let depth = L1Error::ReorgTooDeep {
            walked: 62,
            max: 62,
        };
        let incomplete = L1Error::SourceIncomplete {
            block: 1,
            tx_hash: B256::ZERO,
            detail: "warming up".into(),
        };
        assert!(L1Error::Config("missing beacon URL".into()).is_terminal());
        assert!(L1Error::Decode("bad abi".into()).is_terminal());
        assert!(depth.is_terminal());
        // A malformed RPC response is retryable — re-requesting can succeed.
        assert!(!L1Error::Provider("log missing block_hash".into()).is_terminal());
        assert!(!incomplete.is_terminal());
    }

    #[test]
    fn watcher_state_lookup_by_hash() {
        let mut state = WatcherState::new(10);
        state.push_canonical(7, B256::with_last_byte(7));
        state.push_canonical(8, B256::with_last_byte(8));
        assert_eq!(state.lookup_hash(B256::with_last_byte(8)), Some(8));
        assert_eq!(state.lookup_hash(B256::with_last_byte(7)), Some(7));
        assert_eq!(state.lookup_hash(B256::with_last_byte(99)), None);
    }
}
