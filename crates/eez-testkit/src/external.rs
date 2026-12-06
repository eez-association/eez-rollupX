//! Optional images from another client for native tests.
//!
//! `EEZ_TEST_EXTERNAL_PROOF_SIGNER_IMAGE` replaces the first proof signer of
//! each fixture. `EEZ_TEST_EXTERNAL_FOLLOWER_IMAGE` lets tests start an
//! [`ExternalFollower`] with the inputs of a Kurtosis extra follower, and
//! `EEZ_TEST_EXTERNAL_FOLLOWER_ENV` adds a JSON object of variables to it. The
//! contracts are in testing/kurtosis/README.md. An absent or empty variable
//! keeps the native test unchanged.

use std::{
    env::VarError,
    fs::File,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::OnceLock,
    time::{Duration, Instant},
};

use alloy_primitives::{Address, B256};
use alloy_provider::{Provider, ProviderBuilder};
use anyhow::{Context, Result, anyhow, bail, ensure};

use crate::{
    DEV_CHAIN_ID, L2_SYSTEM_ADDRESS, NativeWorld, ProofSignerConfig, last_lines, ports::PortLease,
    proof_signer_binary, test_log_destination, wait_for,
};

const PROOF_SIGNER_IMAGE_ENV: &str = "EEZ_TEST_EXTERNAL_PROOF_SIGNER_IMAGE";
const FOLLOWER_IMAGE_ENV: &str = "EEZ_TEST_EXTERNAL_FOLLOWER_IMAGE";
const FOLLOWER_EXTRA_ENV: &str = "EEZ_TEST_EXTERNAL_FOLLOWER_ENV";
const PROOF_SIGNER_LABEL: &str = "eez.test.external-proof-signer=1";
const FOLLOWER_LABEL: &str = "eez.test.external-follower=1";
const GNOSIS_L1_PREFIX: &str = "gnosis:";
const L2_GENESIS_PATH: &str = "/out/l2-genesis.json";
const L1_GENESIS_PATH: &str = "/genesis/genesis.json";
const DEPLOYMENTS_PATH: &str = "/out/deployments.env";
const SIGNER_TLS_PATH: &str = "/tls/server";
const DOCKER_ENV: [&str; 5] = [
    "PATH",
    "HOME",
    "DOCKER_HOST",
    "DOCKER_CONTEXT",
    "DOCKER_CONFIG",
];
const FOLLOWER_READY_TIMEOUT: Duration = Duration::from_mins(2);
const FOLLOWER_STOP_SECONDS: &str = "10";
const DOCKER_CLEANUP_TIMEOUT: Duration = Duration::from_secs(30);
const DOCKER_CLEANUP_POLL: Duration = Duration::from_millis(100);
const LOG_TAIL_LINES: usize = 60;
const PRIVATE_DIRECTORY_MODE: u32 = 0o700;
const SHARED_DIRECTORY_MODE: u32 = 0o755;
const SHARED_FILE_MODE: u32 = 0o644;

/// How one proof signer of a test runs.
#[derive(Debug)]
pub(crate) enum SignerRuntime {
    Native(PathBuf),
    Image { image: String },
}

impl SignerRuntime {
    pub(crate) async fn native() -> Result<Self> {
        let executable = tokio::task::spawn_blocking(proof_signer_binary)
            .await
            .context("resolve proof signer binary")??;
        Ok(Self::Native(executable))
    }

    /// The caller's image if one is configured, else the native signer.
    pub(crate) async fn fixture_primary() -> Result<Self> {
        match proof_signer_image()? {
            Some(image) => Ok(Self::Image {
                image: image.to_owned(),
            }),
            None => Self::native().await,
        }
    }
}

fn proof_signer_image() -> Result<Option<&'static str>> {
    static IMAGE: OnceLock<std::result::Result<Option<String>, String>> = OnceLock::new();
    IMAGE
        .get_or_init(|| {
            configured_image(PROOF_SIGNER_IMAGE_ENV).map_err(|error| format!("{error:#}"))
        })
        .as_ref()
        .map(Option::as_deref)
        .map_err(|error| anyhow!("{error}"))
}

/// An absent or empty variable is unset.
fn non_empty(name: &str, value: Result<String, VarError>) -> Result<Option<String>> {
    match value {
        Ok(value) if value.is_empty() => Ok(None),
        Ok(value) => Ok(Some(value)),
        Err(VarError::NotPresent) => Ok(None),
        Err(VarError::NotUnicode(_)) => bail!("{name} must be UTF-8"),
    }
}

fn configured_image(name: &str) -> Result<Option<String>> {
    image_from(name, std::env::var(name))
}

fn image_from(name: &str, value: Result<String, VarError>) -> Result<Option<String>> {
    let image = non_empty(name, value)?;
    ensure!(
        image
            .as_deref()
            .is_none_or(|image| !image.chars().any(|c| c.is_whitespace() || c.is_control())),
        "{name} must be one image reference"
    );
    Ok(image)
}

fn follower_extra_env() -> Result<Vec<(String, String)>> {
    match non_empty(FOLLOWER_EXTRA_ENV, std::env::var(FOLLOWER_EXTRA_ENV))? {
        Some(extra) => parse_extra_env(&extra),
        None => Ok(Vec::new()),
    }
}

fn parse_extra_env(extra: &str) -> Result<Vec<(String, String)>> {
    let extra: serde_json::Map<String, serde_json::Value> = serde_json::from_str(extra)
        .with_context(|| format!("{FOLLOWER_EXTRA_ENV} must be a JSON object"))?;
    extra
        .into_iter()
        .map(|(key, value)| match value {
            serde_json::Value::String(value) => Ok((key, value)),
            _ => bail!("{FOLLOWER_EXTRA_ENV} value of {key} must be a string"),
        })
        .collect()
}

/// Split an L1 chain configuration into its profile prefix and genesis path.
fn split_l1_chain_config(config: &str) -> (&str, &Path) {
    match config.strip_prefix(GNOSIS_L1_PREFIX) {
        Some(path) => (GNOSIS_L1_PREFIX, Path::new(path)),
        None => ("", Path::new(config)),
    }
}

/// Facts of the exact L2 genesis that the contracts pass to an image.
struct L2Genesis {
    block_hash: B256,
    state_root: B256,
    block_interval_seconds: u64,
}

impl L2Genesis {
    fn load(path: &Path) -> Result<Self> {
        let loaded =
            eez_l1::chain_config::load_l2_genesis(path).map_err(|error| anyhow!("{error:#}"))?;
        let spec = eez_evm::profile::chain_spec(loaded.into_genesis())?;
        let schedule = eez_evm::profile::schedule(&spec)?;
        Ok(Self {
            block_hash: schedule.genesis_hash(),
            state_root: spec.genesis_header().state_root,
            block_interval_seconds: schedule.config().block_interval_seconds,
        })
    }
}

/// Removes its container when dropped.
#[derive(Debug)]
pub(crate) struct ContainerGuard {
    name: String,
}

impl ContainerGuard {
    fn new(name: String) -> Self {
        Self { name }
    }

    pub(crate) fn name(&self) -> &str {
        &self.name
    }
}

impl Drop for ContainerGuard {
    fn drop(&mut self) {
        let mut command = docker_command();
        command
            .args(["rm", "--force", &self.name])
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        run_bounded(&mut command);
    }
}

/// Docker CLI without the test's environment.
fn docker_command() -> Command {
    let mut command = Command::new("docker");
    command.env_clear();
    for name in DOCKER_ENV {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command
}

async fn docker(command: Command) -> Result<()> {
    let mut command = tokio::process::Command::from(command);
    let output = command
        .kill_on_drop(true)
        .output()
        .await
        .context("run docker")?;
    ensure!(
        output.status.success(),
        "docker failed with {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

/// Cleanup in `Drop` cannot await. Wait at most [`DOCKER_CLEANUP_TIMEOUT`] so
/// that an unresponsive daemon cannot stop the test from failing or ending.
fn run_bounded(command: &mut Command) {
    let Ok(mut child) = command.spawn() else {
        return;
    };
    let deadline = Instant::now() + DOCKER_CLEANUP_TIMEOUT;
    while Instant::now() < deadline {
        match child.try_wait() {
            Ok(None) => std::thread::sleep(DOCKER_CLEANUP_POLL),
            Ok(Some(_)) | Err(_) => return,
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn set_mode(path: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .with_context(|| format!("set mode {mode:o} on {}", path.display()))
}

/// Copy a file that the container user, which can differ from the test user,
/// must read. The private parent directory keeps it from other host users.
fn share_file(source: &Path, destination: &Path) -> Result<()> {
    std::fs::copy(source, destination)
        .with_context(|| format!("copy {} to {}", source.display(), destination.display()))?;
    set_mode(destination, SHARED_FILE_MODE)
}

fn share_directory(source: &Path, destination: &Path) -> Result<()> {
    std::fs::create_dir(destination)
        .with_context(|| format!("create {}", destination.display()))?;
    set_mode(destination, SHARED_DIRECTORY_MODE)?;
    for entry in std::fs::read_dir(source).with_context(|| format!("read {}", source.display()))? {
        let entry = entry?;
        let target = destination.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            share_directory(&entry.path(), &target)?;
        } else {
            share_file(&entry.path(), &target)?;
        }
    }
    Ok(())
}

fn bind_mount(source: &Path, destination: &str) -> String {
    format!(
        "type=bind,src={},dst={destination},readonly",
        source.display()
    )
}

/// A `docker run` command for the proof-signer contract of
/// testing/kurtosis/README.md, on the host network and the test's loopback
/// listener. Its output is the signer log of the test.
pub(crate) struct ImageSigner {
    pub(crate) command: Command,
    pub(crate) container: ContainerGuard,
}

impl ImageSigner {
    pub(crate) fn new(
        image: &str,
        cfg: &ProofSignerConfig<'_>,
        listen: &str,
        attester: Address,
        working_dir: &Path,
        tls_dir: Option<&Path>,
    ) -> Result<Self> {
        let genesis = L2Genesis::load(cfg.chain_config)?;
        let inputs = working_dir.join("external-signer");
        std::fs::create_dir(&inputs).context("create external signer inputs")?;
        set_mode(working_dir, PRIVATE_DIRECTORY_MODE)?;
        let l2_genesis = inputs.join("l2-genesis.json");
        share_file(cfg.chain_config, &l2_genesis)?;
        let (l1_prefix, l1_source) = split_l1_chain_config(&cfg.l1_chain_config);
        let l1_genesis = inputs.join("l1-genesis.json");
        share_file(l1_source, &l1_genesis)?;
        let port = listen
            .rsplit_once(':')
            .map(|(_, port)| port)
            .context("signer listener has no port")?;
        let name = format!("eez-external-proof-signer-{}-{port}", std::process::id());
        let mut command = docker_command();
        command.args([
            "run",
            "--rm",
            "--init",
            "--name",
            &name,
            "--label",
            PROOF_SIGNER_LABEL,
        ]);
        command.args([
            "--network",
            "host",
            "--mount",
            &bind_mount(&l2_genesis, L2_GENESIS_PATH),
        ]);
        command.args(["--mount", &bind_mount(&l1_genesis, L1_GENESIS_PATH)]);
        let mut env = vec![
            ("EEZ_PROOF_SIGNER_KEY", cfg.signer_key.to_owned()),
            ("EEZ_ATTESTER_ADDRESS", format!("{attester:#x}")),
            ("EEZ_PROOF_SYSTEM", format!("{:#x}", cfg.proof_system)),
            (
                "EEZ_ECDSA_PROOF_SYSTEM_ADDRESS",
                format!("{:#x}", cfg.proof_system),
            ),
            ("EEZ_VKEY", format!("{:#x}", cfg.vkey)),
            ("EEZ_ROLLUP_ID", cfg.rollup_id.to_string()),
            ("EEZ_L2_SYSTEM_ADDRESS", format!("{L2_SYSTEM_ADDRESS:#x}")),
            (
                "EEZ_ROLLUP_MANAGER_ADDRESS",
                format!("{:#x}", cfg.rollup_manager_address),
            ),
            (
                "EEZ_REGISTRY_ADDRESS",
                format!("{:#x}", cfg.registry_address),
            ),
            (
                "EEZ_INITIAL_BLOCK_HASH",
                format!("{:#x}", genesis.block_hash),
            ),
            (
                "EEZ_L2_BLOCK_TIME_SECS",
                genesis.block_interval_seconds.to_string(),
            ),
            ("RUST_LOG", "info".to_owned()),
            ("NO_COLOR", "1".to_owned()),
        ];
        if let Some(tls_dir) = tls_dir {
            let shared = inputs.join("tls");
            share_directory(tls_dir, &shared)?;
            command.args(["--mount", &bind_mount(&shared, SIGNER_TLS_PATH)]);
            env.push(("EEZ_PROOF_SIGNER_TLS_DIR", SIGNER_TLS_PATH.to_owned()));
        }
        for (key, value) in env {
            command.arg("--env").arg(key).env(key, value);
        }
        command.args(["--entrypoint", "/bin/sh", image, "-c"]);
        command.args([r#"exec eez-proof-signer "$@""#, "eez-proof-signer"]);
        command.arg(format!("--listen-addr={listen}"));
        command.arg(format!("--chain-config={L2_GENESIS_PATH}"));
        command.arg(format!("--l1-chain-config={l1_prefix}{L1_GENESIS_PATH}"));
        if let Some(blocks) = cfg.max_request_blocks {
            command.arg(format!("--max-request-blocks={blocks}"));
        }
        Ok(Self {
            command,
            container: ContainerGuard::new(name),
        })
    }
}

/// Ports that an external follower may bind on the host network.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FollowerPorts {
    rpc: u16,
    auth: u16,
    p2p: u16,
}

/// Deployment values that a follower reads from `deployments.env`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FollowerDeployments {
    registry: Address,
    registry_deploy_block: u64,
    rollup_id: u64,
    rollup_manager: Address,
    proof_system: Address,
    initial_block_hash: B256,
    genesis_state_root: B256,
}

/// Inputs of a Kurtosis extra follower (testing/kurtosis/README.md).
#[derive(Clone, Debug, PartialEq, Eq)]
struct FollowerInputs {
    l1_rpc_url: String,
    l1_beacon_url: String,
    l1_chain_id: u64,
    l1_chain_config: String,
    l2_chain_id: u64,
    l2_block_time_ms: u64,
    l2_reference_rpc_url: Option<String>,
    ports: FollowerPorts,
    deployments: FollowerDeployments,
}

impl FollowerInputs {
    fn env(&self) -> Vec<(&'static str, String)> {
        let mut env = vec![
            ("EEZ_L1_RPC_URL", self.l1_rpc_url.clone()),
            ("EEZ_L1_BEACON_URL", self.l1_beacon_url.clone()),
            ("EEZ_L1_CHAIN_ID", self.l1_chain_id.to_string()),
            ("EEZ_L1_CHAIN_CONFIG", self.l1_chain_config.clone()),
            ("EEZ_L2_CHAIN_ID", self.l2_chain_id.to_string()),
            ("EEZ_L2_GENESIS", L2_GENESIS_PATH.to_owned()),
            ("EEZ_L2_BLOCK_TIME_MS", self.l2_block_time_ms.to_string()),
            ("EEZ_DEPLOYMENTS_FILE", DEPLOYMENTS_PATH.to_owned()),
            ("EEZ_RPC_PORT", self.ports.rpc.to_string()),
            ("EEZ_L2_AUTH_PORT", self.ports.auth.to_string()),
            ("EEZ_L2_P2P_PORT", self.ports.p2p.to_string()),
        ];
        if let Some(url) = &self.l2_reference_rpc_url {
            env.push(("EEZ_L2_REFERENCE_RPC_URL", url.clone()));
        }
        env
    }

    fn deployments_env(&self) -> String {
        let FollowerDeployments {
            registry,
            registry_deploy_block,
            rollup_id,
            rollup_manager,
            proof_system,
            initial_block_hash,
            genesis_state_root,
        } = self.deployments;
        format!(
            "EEZ_REGISTRY_ADDRESS={registry:#x}\n\
             EEZ_REGISTRY_DEPLOY_BLOCK={registry_deploy_block}\n\
             EEZ_ROLLUP_ID={rollup_id}\n\
             EEZ_ROLLUP_MANAGER_ADDRESS={rollup_manager:#x}\n\
             EEZ_ECDSA_PROOF_SYSTEM_ADDRESS={proof_system:#x}\n\
             EEZ_INITIAL_BLOCK_HASH={initial_block_hash:#x}\n\
             EEZ_L2_GENESIS_STATE_ROOT={genesis_state_root:#x}\n"
        )
    }
}

/// Optional follower from another execution client, started from the caller's
/// image beside a native test. It joins the RPC endpoints that a test compares.
pub struct ExternalFollower {
    container: ContainerGuard,
    rpc_url: String,
    l2_chain_id: u64,
    log_path: PathBuf,
    _log_dir: Option<tempfile::TempDir>,
    _inputs: tempfile::TempDir,
}

impl ExternalFollower {
    /// Start the configured image beside `world`. The follower gets the native
    /// node as `EEZ_L2_REFERENCE_RPC_URL`, for diagnostics only. Returns `None`
    /// without an image.
    pub async fn start(world: &NativeWorld, label: &str) -> Result<Option<Self>> {
        Self::start_with_reference(world, label, Some(world.l2_rpc())).await
    }

    /// Start a fresh follower without `EEZ_L2_REFERENCE_RPC_URL`. It can only
    /// get the L2 by derivation from L1. Returns `None` without an image.
    pub async fn start_fresh(world: &NativeWorld, label: &str) -> Result<Option<Self>> {
        Self::start_with_reference(world, label, None).await
    }

    async fn start_with_reference(
        world: &NativeWorld,
        label: &str,
        reference: Option<String>,
    ) -> Result<Option<Self>> {
        let Some(image) = configured_image(FOLLOWER_IMAGE_ENV)? else {
            return Ok(None);
        };
        let extra = follower_extra_env()?;
        let inputs_dir = tempfile::tempdir().context("external follower inputs")?;
        set_mode(inputs_dir.path(), PRIVATE_DIRECTORY_MODE)?;
        let out = inputs_dir.path().join("out");
        std::fs::create_dir(&out).context("create external follower /out")?;
        set_mode(&out, SHARED_DIRECTORY_MODE)?;
        share_file(&world.cfg.l2_genesis.0, &out.join("l2-genesis.json"))?;
        let l1_config = world.cfg.l1_chain_config();
        let (l1_prefix, l1_source) = split_l1_chain_config(&l1_config);
        let l1_genesis = inputs_dir.path().join("l1-genesis.json");
        share_file(l1_source, &l1_genesis)?;

        let rpc_lease = PortLease::tcp();
        let auth_lease = PortLease::tcp();
        let p2p_lease = PortLease::tcp_udp();
        let genesis = L2Genesis::load(&world.cfg.l2_genesis.0)?;
        let inputs = FollowerInputs {
            l1_rpc_url: world.l1_rpc(),
            l1_beacon_url: world.beacon.endpoint().to_owned(),
            l1_chain_id: DEV_CHAIN_ID,
            l1_chain_config: format!("{l1_prefix}{L1_GENESIS_PATH}"),
            l2_chain_id: world.l2_chain_id,
            l2_block_time_ms: genesis
                .block_interval_seconds
                .checked_mul(1_000)
                .context("L2 block interval overflow")?,
            l2_reference_rpc_url: reference,
            ports: FollowerPorts {
                rpc: rpc_lease.port(),
                auth: auth_lease.port(),
                p2p: p2p_lease.port(),
            },
            deployments: FollowerDeployments {
                registry: world.cfg.eez_address,
                registry_deploy_block: world.dep.deploy_block,
                rollup_id: world.cfg.rollup_id,
                rollup_manager: world.cfg.rollup_manager_address,
                proof_system: world.cfg.proof_system_address,
                initial_block_hash: genesis.block_hash,
                genesis_state_root: genesis.state_root,
            },
        };
        let deployments = out.join("deployments.env");
        std::fs::write(&deployments, inputs.deployments_env()).context("write deployments.env")?;
        set_mode(&deployments, SHARED_FILE_MODE)?;

        let name = format!(
            "eez-external-follower-{}-{label}-{}",
            std::process::id(),
            inputs.ports.rpc
        );
        let mut command = docker_command();
        command.args([
            "run",
            "--detach",
            "--name",
            &name,
            "--label",
            FOLLOWER_LABEL,
        ]);
        command.args(["--network", "host", "--mount", &bind_mount(&out, "/out")]);
        command.args(["--mount", &bind_mount(&l1_genesis, L1_GENESIS_PATH)]);
        let standard = inputs
            .env()
            .into_iter()
            .map(|(key, value)| (key.to_owned(), value));
        for (key, value) in standard.chain(extra) {
            command.arg("--env").arg(&key).env(&key, value);
        }
        command.arg(&image);
        let (log_path, log_dir) = test_log_destination("eez-external-follower")?;
        drop((rpc_lease, auth_lease, p2p_lease));
        let follower = Self {
            container: ContainerGuard::new(name),
            rpc_url: format!("http://127.0.0.1:{}", inputs.ports.rpc),
            l2_chain_id: inputs.l2_chain_id,
            log_path,
            _log_dir: log_dir,
            _inputs: inputs_dir,
        };
        docker(command)
            .await
            .with_context(|| format!("start external follower {image}"))?;
        follower.wait_ready().await?;
        Ok(Some(follower))
    }

    /// L2 JSON-RPC endpoint of the follower.
    pub fn l2_rpc_url(&self) -> String {
        self.rpc_url.clone()
    }

    /// Restart the same container with its data and wait for its RPC.
    pub async fn restart(&self) -> Result<()> {
        let mut command = docker_command();
        command.args([
            "restart",
            "--time",
            FOLLOWER_STOP_SECONDS,
            self.container.name(),
        ]);
        docker(command).await?;
        self.wait_ready().await
    }

    async fn wait_ready(&self) -> Result<()> {
        let provider = ProviderBuilder::new().connect_http(self.rpc_url.parse()?);
        let chain_id = wait_for(FOLLOWER_READY_TIMEOUT, || async {
            Ok(Some(provider.get_chain_id().await?))
        })
        .await
        .with_context(|| {
            format!(
                "external follower {} RPC was not ready in {FOLLOWER_READY_TIMEOUT:?}",
                self.container.name()
            )
        })?;
        ensure!(
            chain_id == self.l2_chain_id,
            "external follower {} serves chain {chain_id}, expected {}",
            self.container.name(),
            self.l2_chain_id
        );
        Ok(())
    }
}

impl Drop for ExternalFollower {
    fn drop(&mut self) {
        if let Ok(log) = File::create(&self.log_path)
            && let Ok(err_log) = log.try_clone()
        {
            let mut command = docker_command();
            command
                .args(["logs", self.container.name()])
                .stdout(Stdio::from(log))
                .stderr(Stdio::from(err_log));
            run_bounded(&mut command);
        }
        if std::thread::panicking() {
            eprintln!(
                "\n== {} log tail ==\n{}",
                self.container.name(),
                last_lines(&self.log_path, LOG_TAIL_LINES, None)
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    fn inputs(reference: Option<&str>) -> FollowerInputs {
        FollowerInputs {
            l1_rpc_url: "http://l1".to_owned(),
            l1_beacon_url: "http://beacon".to_owned(),
            l1_chain_id: 1,
            l1_chain_config: L1_GENESIS_PATH.to_owned(),
            l2_chain_id: 2,
            l2_block_time_ms: 1_000,
            l2_reference_rpc_url: reference.map(str::to_owned),
            ports: FollowerPorts {
                rpc: 1,
                auth: 2,
                p2p: 3,
            },
            deployments: FollowerDeployments {
                registry: Address::repeat_byte(1),
                registry_deploy_block: 4,
                rollup_id: 5,
                rollup_manager: Address::repeat_byte(2),
                proof_system: Address::repeat_byte(3),
                initial_block_hash: B256::repeat_byte(4),
                genesis_state_root: B256::repeat_byte(5),
            },
        }
    }

    fn main_star() -> String {
        std::fs::read_to_string(crate::repo_root().join("testing/kurtosis/main.star"))
            .expect("read main.star")
    }

    #[test]
    fn follower_inputs_match_the_kurtosis_extra_follower_environment() {
        let star = main_star();
        let (_, block) = star
            .split_once("extra_env = {")
            .expect("main.star defines extra_env");
        let kurtosis: BTreeSet<String> = block
            .lines()
            .take_while(|line| line.trim() != "}")
            .filter_map(|line| line.trim().strip_prefix('"')?.split_once('"'))
            .map(|(key, _)| key.to_owned())
            .collect();
        let native: BTreeSet<String> = inputs(Some("http://reference"))
            .env()
            .into_iter()
            .map(|(key, _)| key.to_owned())
            .collect();
        assert_eq!(native, kurtosis);
    }

    #[test]
    fn deployments_env_has_every_key_that_kurtosis_requires() {
        let star = main_star();
        let required = star
            .split_once("grep -E '^(")
            .and_then(|(_, rest)| rest.split_once(")="))
            .map(|(keys, _)| keys)
            .expect("main.star checks deployments.env keys");
        let written: BTreeSet<String> = inputs(None)
            .deployments_env()
            .lines()
            .filter_map(|line| line.split_once('='))
            .map(|(key, _)| key.to_owned())
            .collect();
        for key in required.split('|') {
            assert!(written.contains(key), "deployments.env lacks {key}");
        }
    }

    #[test]
    fn fresh_follower_has_no_reference_rpc() {
        let env = inputs(None).env();
        assert!(
            env.iter()
                .all(|(key, _)| *key != "EEZ_L2_REFERENCE_RPC_URL")
        );
    }

    #[test]
    fn empty_or_absent_image_selects_no_image() {
        let name = "EEZ_TEST_EXTERNAL_FOLLOWER_IMAGE";
        assert_eq!(image_from(name, Err(VarError::NotPresent)).unwrap(), None);
        assert_eq!(image_from(name, Ok(String::new())).unwrap(), None);
        assert_eq!(
            image_from(name, Ok("client:eez".to_owned())).unwrap(),
            Some("client:eez".to_owned())
        );
        for image in ["client eez", "client\neez"] {
            assert!(image_from(name, Ok(image.to_owned())).is_err());
        }
        assert!(image_from(name, Err(VarError::NotUnicode("x".into()))).is_err());
    }

    #[test]
    fn extra_env_values_must_be_strings() {
        assert_eq!(
            parse_extra_env(r#"{"MY_FLAG":"1"}"#).unwrap(),
            vec![("MY_FLAG".to_owned(), "1".to_owned())]
        );
        assert!(parse_extra_env(r#"{"MY_FLAG":1}"#).is_err());
        assert!(parse_extra_env("[]").is_err());
    }

    #[test]
    fn l1_chain_config_keeps_the_profile_prefix() {
        assert_eq!(
            split_l1_chain_config("gnosis:/tmp/genesis.json"),
            (GNOSIS_L1_PREFIX, Path::new("/tmp/genesis.json"))
        );
        assert_eq!(
            split_l1_chain_config("/tmp/genesis.json"),
            ("", Path::new("/tmp/genesis.json"))
        );
    }
}
