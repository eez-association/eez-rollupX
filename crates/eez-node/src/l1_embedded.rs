//! Embedded L1 reth — config builder for the second `NodeBuilder` that
//! composer mode launches alongside the L2 reth. Runtime modes:
//!   - **Ethereum** (vanilla EthereumNode, CL-driven) — a public Ethereum
//!     network with reth's built-in chain spec, synced from its peers and
//!     driven via engine-API by an external consensus client.
//!     `EEZ_L1_CHAIN=mainnet|sepolia|hoodi`.
//!   - **Devnet** (vanilla EthereumNode, CL-driven) — private PoS L1.
//!     `EEZ_L1_CHAIN=devnet`.
//!   - **Testing** (vanilla EthereumNode, 5s auto-mine) — dev mode with the
//!     non-atomic mock bundle RPC. `EEZ_L1_CHAIN=testing`.
//!
//! `EEZ_L1_CHAIN` is required. [`select_l1_chain`] rejects unset and unknown
//! values: a silent fallback to the self-mining Testing node would run the
//! Composer against a private chain while looking healthy.
//!
//! The `NodeBuilder` launch is inline in [`crate::run_composer`] — the
//! nested-generic `NodeHandle` AddOns types resist a typed helper.

use std::{path::PathBuf, sync::Arc};

use eyre::Result;
use reth_chainspec::ChainSpec;
use reth_network_peers::TrustedPeer;
use reth_node_core::{
    args::{DatadirArgs, NetworkArgs, RpcServerArgs},
    node_config::NodeConfig,
};

/// Reth's library default sends "unknown" as the Engine API commit. Lighthouse
/// requires exactly four bytes. Report the embedded Reth base, including in
/// source archives without Git metadata, before the CLI reads the global version.
pub fn init_reth_version() -> Result<()> {
    use reth_node_core::version::{try_init_version_metadata, version_metadata};
    if let Err(requested) = try_init_version_metadata(embedded_version()) {
        eyre::ensure!(
            version_metadata().vergen_git_sha_long == requested.vergen_git_sha_long
                && version_metadata().vergen_git_sha == requested.vergen_git_sha,
            "conflicting Reth version initialized before Composer startup"
        );
    }
    Ok(())
}

fn embedded_version() -> reth_node_core::version::RethCliVersionConsts {
    const RETH_REV: &str = "749867fecaafa39bdc1b176976df0cee2c8f8f37";
    let mut metadata = reth_node_core::version::unknown_version_metadata();
    metadata.name_client = "RollupX Reth".into();
    metadata.vergen_git_sha_long = RETH_REV.into();
    metadata.vergen_git_sha = RETH_REV[..8].into();
    metadata
}

/// Block time for the testing embedded L1. 5s gives the composer a wide
/// window to land `postBatch + user_tx` in the same L1 block (invariant
/// 4's atomicity requirement); a 1s window lets dev-reth's auto-mine
/// split the two `send_raw_transaction` roundtrips across blocks.
pub const TESTING_L1_BLOCK_TIME: std::time::Duration = std::time::Duration::from_secs(5);

/// Mine on the genesis slot phase. Reth's default interval starts relative to
/// process launch, which can include a timestamp-bound proof in the preceding
/// slot. Skip delayed ticks instead of producing future blocks in a burst.
pub fn testing_mining_interval(genesis: u64) -> Result<tokio::time::Interval> {
    let now = tokio::time::Instant::now();
    let wall = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?;
    let delay = testing_slot_delay(genesis, wall)?;
    let mut interval = tokio::time::interval_at(now + delay, TESTING_L1_BLOCK_TIME);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    Ok(interval)
}

fn testing_slot_delay(genesis: u64, sampled: std::time::Duration) -> Result<std::time::Duration> {
    let elapsed = sampled
        .checked_sub(std::time::Duration::from_secs(genesis))
        .ok_or_else(|| eyre::eyre!("testing L1 clock precedes genesis"))?;
    let remainder = std::time::Duration::new(
        elapsed.as_secs() % TESTING_L1_BLOCK_TIME.as_secs(),
        elapsed.subsec_nanos(),
    );
    // The whole-second period and modulus keep remainder strictly below it.
    Ok(TESTING_L1_BLOCK_TIME
        .checked_sub(remainder)
        .expect("slot remainder is smaller than the period"))
}

/// Preserve the private miner's slot phase without moving its sampled clock
/// into the future. The actual parent supplies the monotonic lower bound after
/// clock jitter; sampling after missed slots or restart skips to the last slot.
/// Real Ethereum consensus never uses this testing clock.
pub fn testing_slot_timestamp(genesis: u64, parent: u64, sampled: u64) -> Result<u64> {
    let elapsed = sampled
        .checked_sub(genesis)
        .ok_or_else(|| eyre::eyre!("testing L1 clock precedes genesis"))?;
    let period = TESTING_L1_BLOCK_TIME.as_secs();
    eyre::ensure!(
        parent >= genesis && (parent - genesis).is_multiple_of(period),
        "testing L1 parent is outside its genesis slot phase"
    );
    let completed_slot = genesis + (elapsed / period) * period;
    let next = parent
        .checked_add(period)
        .ok_or_else(|| eyre::eyre!("testing L1 slot timestamp overflow"))?;
    Ok(completed_slot.max(next))
}

/// Which L1 chain the embedded L1 NodeBuilder should serve. Selected
/// by `EEZ_L1_CHAIN` env at startup via [`select_l1_chain`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum L1ChainKind {
    /// Public Ethereum network (one of [`PUBLIC_ETHEREUM_NETWORKS`]) using
    /// reth's built-in chain spec, driven by an external consensus client.
    /// Launched like [`Self::Devnet`]; the distinct kind keeps the chain
    /// spec tied to the operator's explicit network choice.
    Ethereum,
    /// Private PoS Ethereum node driven by an external consensus client.
    Devnet,
    /// Vanilla `EthereumNode` in dev mode (5s auto-mine, --chain dev) with the non-atomic mock bundle RPC.
    Testing,
}

/// Public Ethereum networks accepted as `EEZ_L1_CHAIN` values. Reth ships
/// their chain specs, so they need no `EEZ_L1_CHAIN_PATH`.
pub const PUBLIC_ETHEREUM_NETWORKS: [&str; 3] = ["mainnet", "sepolia", "hoodi"];

/// Chain names that reth's Ethereum chain-spec parser resolves to a public
/// network. `devnet` rejects them: a public network is not a private devnet,
/// and an operator selecting one should say so with `EEZ_L1_CHAIN`.
const PUBLIC_CHAIN_SPEC_NAMES: [&str; 4] = ["mainnet", "sepolia", "holesky", "hoodi"];

const SUPPORTED_L1_CHAINS: &str = "devnet, hoodi, mainnet, sepolia, testing";

/// Resolve `EEZ_L1_CHAIN` and `EEZ_L1_CHAIN_PATH` into the embedded L1 kind
/// and the argument for reth's Ethereum chain-spec parser.
///
/// Unset, empty and unknown `EEZ_L1_CHAIN` values are errors. For a public
/// Ethereum network the chain spec is the network itself, so
/// `EEZ_L1_CHAIN_PATH` must be unset or name the same network. `devnet`
/// rejects public chain names. Private kinds default to the dev spec.
pub fn select_l1_chain(
    chain: Option<&str>,
    chain_path: Option<&str>,
) -> Result<(L1ChainKind, String)> {
    let chain_path = chain_path.map(str::trim).filter(|path| !path.is_empty());
    let chain = chain
        .map(str::trim)
        .filter(|chain| !chain.is_empty())
        .ok_or_else(|| {
            eyre::eyre!("EEZ_L1_CHAIN is required; supported values: {SUPPORTED_L1_CHAINS}")
        })?;
    eyre::ensure!(
        !chain_path.is_some_and(eez_l1::chain_config::is_gnosis_profile),
        "Gnosis and Chiado chain paths are unsupported on this Ethereum branch"
    );
    let private_spec = || chain_path.unwrap_or("dev").to_string();
    match chain {
        "testing" => Ok((L1ChainKind::Testing, private_spec())),
        "devnet" => {
            let spec = private_spec();
            if PUBLIC_CHAIN_SPEC_NAMES.contains(&spec.as_str()) {
                if PUBLIC_ETHEREUM_NETWORKS.contains(&spec.as_str()) {
                    eyre::bail!(
                        "EEZ_L1_CHAIN=devnet is for private networks; for the public {spec} network set EEZ_L1_CHAIN={spec}"
                    );
                }
                eyre::bail!(
                    "EEZ_L1_CHAIN=devnet is for private networks; EEZ_L1_CHAIN_PATH={spec} is not supported"
                );
            }
            Ok((L1ChainKind::Devnet, spec))
        }
        network if PUBLIC_ETHEREUM_NETWORKS.contains(&network) => match chain_path {
            None => Ok((L1ChainKind::Ethereum, network.to_string())),
            Some(path) if path == network => Ok((L1ChainKind::Ethereum, network.to_string())),
            Some(path) => {
                eyre::bail!(
                    "EEZ_L1_CHAIN={network} uses reth's built-in {network} chain spec; EEZ_L1_CHAIN_PATH must be unset or {network}, got {path}"
                );
            }
        },
        other => {
            eyre::bail!(
                "unsupported EEZ_L1_CHAIN={other}; supported values: {SUPPORTED_L1_CHAINS}"
            );
        }
    }
}

/// Check the resolved genesis before the embedded L1 opens its database.
pub fn parse_l1_spec(chain_arg: &str) -> Result<Arc<ChainSpec>> {
    use reth_cli::chainspec::ChainSpecParser;

    let spec = reth_ethereum_cli::chainspec::EthereumChainSpecParser::parse(chain_arg)
        .map_err(|error| eyre::eyre!("L1 chain spec: {error}"))?;
    eez_l1::chain_config::ensure_ethereum_l1(&spec.genesis.config)?;
    Ok(spec)
}

/// Config knobs for the embedded L1 launch. All read from env in
/// `eez-node::main`; defaults match a no-config-needed testing workflow.
#[derive(Debug, Clone)]
pub struct EmbeddedL1Config {
    /// Ethereum L1 genesis and fork schedule.
    pub dev_chain_spec: Arc<ChainSpec>,
    /// Which L1 chain the embedded node serves.
    pub kind: L1ChainKind,
    /// Reth database, static files and pruning configuration.
    pub datadir: PathBuf,
    /// HTTP RPC port (so smoke harnesses + `cast` can POST txs to L1).
    pub http_port: u16,
    /// Engine API port for the external consensus client.
    pub auth_port: u16,
    /// Execution peer port. Disabled in testing mode.
    pub p2p_port: u16,
    /// discv5 UDP port. Separate from `p2p_port` so the embedded L1's
    /// discv5 doesn't bind reth's default port and collide with another
    /// node on the host.
    pub discv5_port: u16,
    /// Shared with the consensus client on CL-driven networks.
    pub jwtsecret: Option<PathBuf>,
    /// Static execution peers for private networks.
    pub trusted_peers: Vec<TrustedPeer>,
}

/// Build a reth `NodeConfig<ChainSpec>` for the embedded L1 testing node
/// (vanilla EthereumNode in dev mode).
pub fn build_testing_node_config(cfg: &EmbeddedL1Config) -> Result<NodeConfig<ChainSpec>> {
    let (network_args, rpc_args) = build_network_rpc_args(cfg)?;
    let mut node_cfg = NodeConfig::new(cfg.dev_chain_spec.clone())
        .with_datadir_args(DatadirArgs {
            datadir: cfg.datadir.clone().into(),
            ..DatadirArgs::default()
        })
        .with_network(network_args)
        .with_rpc(rpc_args)
        .dev();
    node_cfg.dev.block_time = Some(TESTING_L1_BLOCK_TIME);
    // The private dev bundle endpoint inserts through this pool. Its default
    // per-sender spam limit (16) is not an L1 bundle validity constraint and
    // must not reject an otherwise fitting nonce chain partway through.
    // Global pool size and actual block gas limits still bound testing nodes.
    node_cfg.txpool.max_account_slots = usize::MAX;
    // This isolated miner has no consensus peer that can restore lost history.
    // Preserve the former short persistence window for crash/restart fixtures;
    // Reth v2.6's 50-block default can otherwise lose their entire L1 chain.
    node_cfg.engine.persistence_threshold = 2;
    node_cfg.engine.num_state_masking_blocks = 0;
    node_cfg.engine.memory_block_buffer_target = Some(0);
    // Synchronous state-root path for dev determinism.
    node_cfg.engine.state_root_fallback = true;
    Ok(node_cfg)
}

/// Build an Ethereum L1 driven by an external consensus client: a private
/// devnet, or a public network ([`L1ChainKind::Ethereum`]) whose chain spec
/// is reth's built-in one. Discovery stays enabled for peer sync.
pub fn build_devnet_node_config(cfg: &EmbeddedL1Config) -> Result<NodeConfig<ChainSpec>> {
    let (network_args, mut rpc_args) = build_network_rpc_args(cfg)?;
    rpc_args.auth_addr = "0.0.0.0".parse().expect("static addr");
    rpc_args.auth_jwtsecret = cfg.jwtsecret.clone();
    let mut node_cfg = NodeConfig::new(cfg.dev_chain_spec.clone())
        .with_datadir_args(DatadirArgs {
            datadir: cfg.datadir.clone().into(),
            ..DatadirArgs::default()
        })
        .with_network(network_args)
        .with_rpc(rpc_args);
    node_cfg.engine.state_root_fallback = true;
    Ok(node_cfg)
}

fn build_network_rpc_args(cfg: &EmbeddedL1Config) -> Result<(NetworkArgs, RpcServerArgs)> {
    let ws_port = cfg.http_port.checked_add(1).ok_or_else(|| {
        eyre::eyre!(
            "L1 http_port {} too high for WS = http_port + 1",
            cfg.http_port
        )
    })?;
    let mut network_args = NetworkArgs {
        port: cfg.p2p_port,
        ..NetworkArgs::default()
    };
    network_args.discovery.port = cfg.p2p_port;
    network_args.discovery.discv5_port = Some(cfg.discv5_port);
    network_args.trusted_peers = cfg.trusted_peers.clone();
    let mut rpc_args = RpcServerArgs {
        http: true,
        ws: true,
        http_port: cfg.http_port,
        ws_port,
        auth_port: cfg.auth_port,
        ipcdisable: true,
        ..RpcServerArgs::default()
    };
    // The L1 wallet front classifies signed transactions with a read-only
    // `debug_traceCall`. Reth's default HTTP selection is eth/net/web3, so the
    // embedded L1 must opt into debug explicitly. Keep trace as well to match
    // the public L2 RPC configured by the node CLI.
    rpc_args.http_api = Some(
        "eth,net,web3,debug,trace"
            .parse()
            .expect("static embedded L1 RPC module selection is valid"),
    );
    Ok((network_args, rpc_args))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_reports_four_bytes_of_the_locked_reth_revision() {
        let version = embedded_version();
        let short = &version.vergen_git_sha;
        assert_eq!(
            alloy_primitives::hex::decode(short.as_ref()).unwrap().len(),
            4
        );
        assert!(version.vergen_git_sha_long.starts_with(short.as_ref()));
        let source = format!(
            "git+https://github.com/paradigmxyz/reth?tag=v{}#{}",
            version.cargo_pkg_version, version.vergen_git_sha_long
        );
        assert!(include_str!("../../../Cargo.lock").contains(&source));
    }

    #[test]
    fn testing_miner_waits_for_the_next_genesis_aligned_slot() {
        use std::time::Duration;
        let genesis = 1002;
        for (sampled, expected) in [
            (Duration::from_secs(1002), Duration::from_secs(5)),
            (Duration::from_millis(1006250), Duration::from_millis(750)),
            (Duration::from_secs(1007), Duration::from_secs(5)),
            (Duration::from_millis(1801750), Duration::from_millis(250)),
        ] {
            let delay = testing_slot_delay(genesis, sampled).unwrap();
            assert_eq!(delay, expected);
            let slot = sampled + delay;
            assert_eq!(slot.subsec_nanos(), 0);
            assert_eq!((slot.as_secs() - genesis) % 5, 0);
            assert_eq!(
                testing_slot_timestamp(genesis, genesis, slot.as_secs()).unwrap(),
                slot.as_secs()
            );
        }
        assert!(testing_slot_delay(genesis, Duration::from_secs(genesis - 1)).is_err());
    }

    #[test]
    fn testing_l1_clock_preserves_phase_without_future_rounding() {
        let genesis = 1002;
        for (parent, sampled, expected) in [
            (1002, 1007, 1007),
            (1007, 1011, 1012), // Small wall-clock jitter still advances one slot.
            (1002, 1013, 1012), // Startup delay: the last completed slot.
            (1007, 1801, 1797), // Missed slots.
            (1797, 1803, 1802), // Restart from the actual persisted parent.
        ] {
            let timestamp = testing_slot_timestamp(genesis, parent, sampled).unwrap();
            assert_eq!(timestamp, expected);
            assert!(timestamp > parent);
            assert_eq!((timestamp - genesis) % 5, 0);
            if sampled >= parent + 5 {
                assert!(
                    timestamp <= sampled,
                    "a completed slot must not be rounded forward"
                );
            }
        }
        assert!(testing_slot_timestamp(genesis, genesis, genesis - 1).is_err());
        assert!(testing_slot_timestamp(genesis, genesis + 1, 1020).is_err());
        assert!(testing_slot_timestamp(0, 0, u64::MAX).is_ok());
        assert!(testing_slot_timestamp(u64::MAX - 3, u64::MAX - 3, u64::MAX).is_err());
    }

    #[test]
    fn only_private_miners_use_the_short_persistence_window() {
        let mut cfg = EmbeddedL1Config {
            dev_chain_spec: Arc::new(ChainSpec::default()),
            kind: L1ChainKind::Testing,
            datadir: PathBuf::from("/tmp/unused-eez-persistence-test"),
            http_port: 18_545,
            auth_port: 18_551,
            p2p_port: 30_303,
            discv5_port: 30_304,
            jwtsecret: None,
            trusted_peers: Vec::new(),
        };
        let testing = build_testing_node_config(&cfg).unwrap().engine;
        cfg.kind = L1ChainKind::Devnet;
        let devnet = build_devnet_node_config(&cfg).unwrap().engine;
        let engine = testing;
        assert_eq!(engine.persistence_threshold, 2);
        assert_eq!(engine.num_state_masking_blocks, 0);
        assert_eq!(engine.memory_block_buffer_target(), 0);
        let defaults = reth_node_core::args::EngineArgs::default();
        let engine = devnet;
        assert_eq!(engine.persistence_threshold, defaults.persistence_threshold);
        assert_eq!(
            engine.num_state_masking_blocks,
            defaults.num_state_masking_blocks
        );
        assert_eq!(
            engine.memory_block_buffer_target(),
            defaults.memory_block_buffer_target()
        );
    }

    #[test]
    fn embedded_l1_http_rpc_exposes_classifier_trace_method() {
        let cfg = EmbeddedL1Config {
            dev_chain_spec: Arc::new(ChainSpec::default()),
            kind: L1ChainKind::Devnet,
            datadir: PathBuf::from("/tmp/unused-eez-l1-test"),
            http_port: 18_545,
            auth_port: 18_551,
            p2p_port: 30_303,
            discv5_port: 30_304,
            jwtsecret: None,
            trusted_peers: Vec::new(),
        };

        let (_, rpc_args) = build_network_rpc_args(&cfg).unwrap();
        let modules = rpc_args.http_api.unwrap().to_string();
        assert!(modules.contains("debug"), "HTTP modules: {modules}");
        assert!(modules.contains("eth"), "HTTP modules: {modules}");
        assert_eq!(
            build_testing_node_config(&cfg)
                .unwrap()
                .txpool
                .max_account_slots,
            usize::MAX
        );
    }

    fn select_err(chain: Option<&str>, path: Option<&str>) -> String {
        select_l1_chain(chain, path).unwrap_err().to_string()
    }

    #[test]
    fn l1_chain_is_required_and_unknown_values_are_rejected() {
        for chain in [None, Some(""), Some("  ")] {
            let error = select_err(chain, Some("mainnet"));
            assert!(error.contains("EEZ_L1_CHAIN is required"), "{error}");
        }
        for chain in ["devnet", "testing"] {
            for path in ["chiado", "gnosis:custom.json", "Gnosis"] {
                assert!(select_err(Some(chain), Some(path)).contains("unsupported"));
            }
        }
        // Former silent fallbacks to the self-mining Testing node.
        for chain in [
            "Mainnet",
            "ethereum",
            "gnosis",
            "chiado",
            "testing-gnosis",
            "holesky",
            "dev",
            "Devnet",
        ] {
            let error = select_err(Some(chain), None);
            assert!(
                error.contains(&format!("unsupported EEZ_L1_CHAIN={chain}")),
                "{error}"
            );
            assert!(error.contains("supported values: devnet, hoodi"), "{error}");
        }
    }

    #[test]
    fn public_ethereum_networks_use_their_builtin_spec() {
        for network in PUBLIC_ETHEREUM_NETWORKS {
            for path in [None, Some(""), Some(network)] {
                assert_eq!(
                    select_l1_chain(Some(network), path).unwrap(),
                    (L1ChainKind::Ethereum, network.to_string())
                );
            }
            for path in ["dev", "/genesis/genesis.json", "sepolia-ish"] {
                if path == network {
                    continue;
                }
                let error = select_err(Some(network), Some(path));
                assert!(
                    error.contains(&format!(
                        "EEZ_L1_CHAIN_PATH must be unset or {network}, got {path}"
                    )),
                    "{error}"
                );
            }
        }
        assert!(select_l1_chain(Some("mainnet"), Some("sepolia")).is_err());
        assert!(select_l1_chain(Some(" mainnet "), None).is_ok());
    }

    #[test]
    fn private_kinds_keep_their_chain_path_defaults() {
        for (chain, kind) in [
            ("testing", L1ChainKind::Testing),
            ("devnet", L1ChainKind::Devnet),
        ] {
            assert_eq!(
                select_l1_chain(Some(chain), None).unwrap(),
                (kind, "dev".to_string())
            );
            assert_eq!(
                select_l1_chain(Some(chain), Some("/genesis/genesis.json")).unwrap(),
                (kind, "/genesis/genesis.json".to_string())
            );
        }
    }

    #[test]
    fn devnet_rejects_public_chain_specs() {
        for network in PUBLIC_ETHEREUM_NETWORKS {
            let error = select_err(Some("devnet"), Some(network));
            assert!(
                error.contains(&format!("set EEZ_L1_CHAIN={network}")),
                "{error}"
            );
        }
        let error = select_err(Some("devnet"), Some("holesky"));
        assert!(
            error.contains("EEZ_L1_CHAIN_PATH=holesky is not supported"),
            "{error}"
        );
    }

    #[test]
    fn embedded_l1_rejects_gnosis_in_files_and_inline_genesis() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("l1.json");
        for config in [
            serde_json::json!({"chainId": 100}),
            serde_json::json!({"chainId": 10200}),
            serde_json::json!({"chainId": 7331, "eip1559collector": alloy_primitives::Address::ZERO}),
            serde_json::json!({"chainId": 7331, "blockRewardsContract": alloy_primitives::Address::ZERO}),
        ] {
            let genesis = serde_json::json!({"config":config, "alloc":{}, "gasLimit":"0x100000", "difficulty":"0x0"}).to_string();
            std::fs::write(&path, &genesis).unwrap();
            for arg in [genesis.as_str(), path.to_str().unwrap()] {
                let error = parse_l1_spec(arg).unwrap_err();
                assert!(error.to_string().contains("Gnosis"), "{error}");
            }
        }
    }

    #[test]
    fn public_ethereum_spec_resolves_to_the_network_chain_id() {
        for (network, chain_id) in [("mainnet", 1), ("sepolia", 11_155_111), ("hoodi", 560_048)] {
            let (kind, spec) = select_l1_chain(Some(network), None).unwrap();
            assert_eq!(kind, L1ChainKind::Ethereum);
            let spec = parse_l1_spec(&spec).unwrap();
            assert_eq!(spec.chain().id(), chain_id);
            let cfg = EmbeddedL1Config {
                dev_chain_spec: spec,
                kind,
                datadir: PathBuf::from("/tmp/unused-eez-ethereum-test"),
                http_port: 18_545,
                auth_port: 18_551,
                p2p_port: 30_303,
                discv5_port: 30_304,
                jwtsecret: None,
                trusted_peers: Vec::new(),
            };
            let node_cfg = build_devnet_node_config(&cfg).unwrap();
            assert_eq!(node_cfg.chain.chain().id(), chain_id);
            // Respect the operator's persisted pruning configuration, including archives.
            assert!(node_cfg.prune_config().is_none());
            assert!(
                !node_cfg.dev.dev,
                "public Ethereum must not run in dev (self-mining) mode"
            );
        }
    }
}
