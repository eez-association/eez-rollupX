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
    ffi::OsString,
    fs::File,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use alloy_primitives::{Address, B256};
use alloy_provider::{Provider, ProviderBuilder};
use alloy_rpc_types_eth::{BlockNumHash, BlockNumberOrTag};
use anyhow::{Context, Result, anyhow, bail, ensure};

use crate::{
    DEV_CHAIN_ID, L1ChainConfig, L2_SYSTEM_ADDRESS, NativeWorld, ProofSignerConfig,
    l2_block_by_tag, last_lines, ports::PortLease, proof_signer_binary, test_log_destination,
    wait_for_rpc_tag_prefix_convergence,
};

const PROOF_SIGNER_IMAGE_ENV: &str = "EEZ_TEST_EXTERNAL_PROOF_SIGNER_IMAGE";
const PROOF_SIGNER_NO_NETWORK_ENV: &str = "EEZ_TEST_PROOF_SIGNER_NO_NETWORK";
const FOLLOWER_IMAGE_ENV: &str = "EEZ_TEST_EXTERNAL_FOLLOWER_IMAGE";
const FOLLOWER_EXTRA_ENV: &str = "EEZ_TEST_EXTERNAL_FOLLOWER_ENV";
const PROOF_SIGNER_LABEL: &str = "eez.test.external-proof-signer=1";
const FOLLOWER_LABEL: &str = "eez.test.external-follower=1";
const OUT_DIR: &str = "/out";
const L2_GENESIS_PATH: &str = "/out/l2-genesis.json";
const L1_GENESIS_PATH: &str = "/genesis/genesis.json";
const DEPLOYMENTS_PATH: &str = "/out/deployments.env";
const SIGNER_TLS_PATH: &str = "/tls/server";
/// Variables of the docker CLI process: the daemon address, its TLS client
/// files and a rootless daemon's runtime directory.
const DOCKER_ENV: [&str; 8] = [
    "PATH",
    "HOME",
    "DOCKER_HOST",
    "DOCKER_CONTEXT",
    "DOCKER_CONFIG",
    "DOCKER_TLS_VERIFY",
    "DOCKER_CERT_PATH",
    "XDG_RUNTIME_DIR",
];
/// Names that `EEZ_TEST_EXTERNAL_FOLLOWER_ENV` cannot set, beside `DOCKER_*`
/// and `LD_*`.
const RESERVED_EXTRA_ENV: [&str; 2] = ["PATH", "HOME"];
/// Keys of [`FollowerInputs::env`]. `EEZ_TEST_EXTERNAL_FOLLOWER_ENV` cannot
/// replace them.
const FOLLOWER_ENV_KEYS: [&str; 12] = [
    "EEZ_L1_RPC_URL",
    "EEZ_L1_BEACON_URL",
    "EEZ_L1_CHAIN_ID",
    "EEZ_L1_CHAIN_CONFIG",
    "EEZ_L2_CHAIN_ID",
    "EEZ_L2_GENESIS",
    "EEZ_L2_BLOCK_TIME_MS",
    "EEZ_DEPLOYMENTS_FILE",
    "EEZ_RPC_PORT",
    "EEZ_L2_AUTH_PORT",
    "EEZ_L2_P2P_PORT",
    "EEZ_L2_REFERENCE_RPC_URL",
];
const FOLLOWER_READY_TIMEOUT: Duration = Duration::from_mins(2);
const FOLLOWER_READY_POLL: Duration = Duration::from_millis(500);
const FOLLOWER_RPC_TIMEOUT: Duration = Duration::from_secs(5);
const FOLLOWER_CONVERGENCE_TIMEOUT: Duration = Duration::from_mins(4);
const CONTAINER_STOP_SECONDS: &str = "10";
/// A `docker create` can pull the image.
const DOCKER_COMMAND_TIMEOUT: Duration = Duration::from_mins(5);
const DOCKER_CLEANUP_TIMEOUT: Duration = Duration::from_secs(30);
const DOCKER_CLEANUP_POLL: Duration = Duration::from_millis(100);
const LOG_TAIL_LINES: usize = 60;
const PRIVATE_DIRECTORY_MODE: u32 = 0o700;
const PRIVATE_FILE_MODE: u32 = 0o600;
const SHARED_DIRECTORY_MODE: u32 = 0o755;
const SHARED_FILE_MODE: u32 = 0o644;

/// Outbound networking of a native proof signer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NetworkPolicy {
    Allowed,
    /// The test seccomp launcher denies outbound socket creation. Inbound
    /// requests stay available on loopback.
    Denied,
}

impl NetworkPolicy {
    pub(crate) fn from_env() -> Result<Self> {
        match std::env::var(PROOF_SIGNER_NO_NETWORK_ENV).as_deref() {
            Ok("1") => Ok(Self::Denied),
            Err(VarError::NotPresent) => Ok(Self::Allowed),
            _ => bail!("{PROOF_SIGNER_NO_NETWORK_ENV} must be absent or 1"),
        }
    }
}

#[derive(Debug)]
pub(crate) enum SignerRuntime {
    Native {
        executable: PathBuf,
        network: NetworkPolicy,
    },
    Image(String),
}

impl SignerRuntime {
    pub(crate) async fn native(network: NetworkPolicy) -> Result<Self> {
        let executable = tokio::task::spawn_blocking(proof_signer_binary)
            .await
            .context("resolve proof signer binary")??;
        Ok(Self::Native {
            executable,
            network,
        })
    }

    /// The caller's image if one is configured, else the native signer.
    pub(crate) async fn fixture_primary() -> Result<Self> {
        let network = NetworkPolicy::from_env()?;
        match Self::image(configured_image(PROOF_SIGNER_IMAGE_ENV)?, network)? {
            Some(runtime) => Ok(runtime),
            None => Self::native(network).await,
        }
    }

    /// The seccomp launcher wraps only a native executable, so an image cannot
    /// run with outbound networking denied.
    fn image(image: Option<String>, network: NetworkPolicy) -> Result<Option<Self>> {
        let Some(image) = image else {
            return Ok(None);
        };
        ensure!(
            network == NetworkPolicy::Allowed,
            "{PROOF_SIGNER_IMAGE_ENV} cannot run with {PROOF_SIGNER_NO_NETWORK_ENV}=1"
        );
        Ok(Some(Self::Image(image)))
    }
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
        image.as_deref().is_none_or(is_image_reference),
        "{name} must be one image reference"
    );
    Ok(image)
}

/// An image reference never starts with `-`, so docker cannot read it as a flag.
fn is_image_reference(image: &str) -> bool {
    image.starts_with(|c: char| c.is_ascii_alphanumeric())
        && image
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._/:@-".contains(c))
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
        .map(|(key, value)| {
            let serde_json::Value::String(value) = value else {
                bail!("{FOLLOWER_EXTRA_ENV} value of {key} must be a string");
            };
            check_extra_env(&key, &value)?;
            Ok((key, value))
        })
        .collect()
}

/// An extra variable cannot replace a standard input or change the docker CLI,
/// and it must fit on one line of a docker env file.
fn check_extra_env(key: &str, value: &str) -> Result<()> {
    let mut chars = key.chars();
    ensure!(
        chars
            .next()
            .is_some_and(|c| c == '_' || c.is_ascii_alphabetic())
            && chars.all(|c| c == '_' || c.is_ascii_alphanumeric()),
        "{FOLLOWER_EXTRA_ENV} key {key:?} is not a variable name"
    );
    ensure!(
        !FOLLOWER_ENV_KEYS.contains(&key),
        "{FOLLOWER_EXTRA_ENV} cannot replace the standard input {key}"
    );
    ensure!(
        !RESERVED_EXTRA_ENV.contains(&key)
            && !key.starts_with("DOCKER_")
            && !key.starts_with("LD_"),
        "{FOLLOWER_EXTRA_ENV} cannot set {key}"
    );
    ensure!(
        !value.contains(['\n', '\r', '\0']),
        "{FOLLOWER_EXTRA_ENV} value of {key} must be one line"
    );
    Ok(())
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
    pub(crate) fn new(name: String) -> Self {
        Self { name }
    }

    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    /// Stop the container of an attached `docker run` CLI and wait until the
    /// CLI has written the last output and exited, or kill the CLI after
    /// [`DOCKER_CLEANUP_TIMEOUT`]. Then remove the container.
    pub(crate) fn stop_attached(self, cli: &mut Child) {
        let mut stop = docker_command();
        stop.args(["stop", "--time", CONTAINER_STOP_SECONDS, &self.name])
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        off_runtime(|| {
            spawn_and_wait(&mut stop);
            wait_bounded(cli);
        });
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
    docker_command_with(|name| std::env::var_os(name))
}

fn docker_command_with(var: impl Fn(&str) -> Option<OsString>) -> Command {
    let mut command = Command::new("docker");
    command.env_clear();
    for name in DOCKER_ENV {
        if let Some(value) = var(name) {
            command.env(name, value);
        }
    }
    command
}

/// Run a docker command and return its standard output.
async fn docker(command: Command) -> Result<String> {
    output_within(command, DOCKER_COMMAND_TIMEOUT).await
}

/// A daemon that does not answer fails the test instead of holding it until
/// the job timeout. Dropping the future kills the process.
async fn output_within(command: Command, timeout: Duration) -> Result<String> {
    let program = command.get_program().to_string_lossy().into_owned();
    let mut command = tokio::process::Command::from(command);
    let output = tokio::time::timeout(timeout, command.kill_on_drop(true).output())
        .await
        .map_err(|_| anyhow!("{program} did not finish in {timeout:?}"))?
        .with_context(|| format!("run {program}"))?;
    ensure!(
        output.status.success(),
        "{program} failed with {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).with_context(|| format!("{program} output is not UTF-8"))
}

/// Cleanup in `Drop` cannot await. Wait at most [`DOCKER_CLEANUP_TIMEOUT`] so
/// that an unresponsive daemon cannot stop the test from failing or ending.
fn run_bounded(command: &mut Command) {
    off_runtime(|| spawn_and_wait(command));
}

fn spawn_and_wait(command: &mut Command) {
    if let Ok(mut child) = command.spawn() {
        wait_bounded(&mut child);
    }
}

/// Wait at most [`DOCKER_CLEANUP_TIMEOUT`] for `child`, then kill it.
fn wait_bounded(child: &mut Child) {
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

/// Run blocking cleanup so that other tasks of a multi-thread runtime keep
/// running. A current-thread runtime has no other worker, and
/// `block_in_place` panics on it, so the cleanup blocks that thread.
fn off_runtime<T>(blocking: impl FnOnce() -> T) -> T {
    match tokio::runtime::Handle::try_current() {
        Ok(runtime) if runtime.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(blocking)
        }
        _ => blocking(),
    }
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

/// Host files of the proof-signer contract.
struct SignerMounts {
    l2_genesis: PathBuf,
    l1_genesis: PathBuf,
    tls: Option<PathBuf>,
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
        port: u16,
        attester: Address,
        working_dir: &Path,
        tls_dir: Option<&Path>,
    ) -> Result<Self> {
        let genesis = L2Genesis::load(cfg.chain_config)?;
        let inputs = working_dir.join("external-signer");
        std::fs::create_dir(&inputs).context("create external signer inputs")?;
        set_mode(working_dir, PRIVATE_DIRECTORY_MODE)?;
        let mounts = SignerMounts {
            l2_genesis: inputs.join("l2-genesis.json"),
            l1_genesis: inputs.join("l1-genesis.json"),
            tls: tls_dir.map(|_| inputs.join("tls")),
        };
        share_file(cfg.chain_config, &mounts.l2_genesis)?;
        share_file(cfg.l1_chain_config.genesis(), &mounts.l1_genesis)?;
        if let (Some(source), Some(shared)) = (tls_dir, &mounts.tls) {
            share_directory(source, shared)?;
        }
        let name = format!("eez-external-proof-signer-{}-{port}", std::process::id());
        let command = Self::command(image, cfg, &genesis, port, attester, &name, &mounts);
        Ok(Self {
            command,
            container: ContainerGuard::new(name),
        })
    }

    /// Values go to the container by variable name only, so the signer key is
    /// never in the arguments of a process.
    fn command(
        image: &str,
        cfg: &ProofSignerConfig<'_>,
        genesis: &L2Genesis,
        port: u16,
        attester: Address,
        name: &str,
        mounts: &SignerMounts,
    ) -> Command {
        let mut command = docker_command();
        command.args([
            "run",
            "--rm",
            "--init",
            "--name",
            name,
            "--label",
            PROOF_SIGNER_LABEL,
            "--network",
            "host",
        ]);
        command.args(["--mount", &bind_mount(&mounts.l2_genesis, L2_GENESIS_PATH)]);
        command.args(["--mount", &bind_mount(&mounts.l1_genesis, L1_GENESIS_PATH)]);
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
        if let Some(tls) = &mounts.tls {
            command.args(["--mount", &bind_mount(tls, SIGNER_TLS_PATH)]);
            env.push(("EEZ_PROOF_SIGNER_TLS_DIR", SIGNER_TLS_PATH.to_owned()));
        }
        for (key, value) in env {
            command.arg("--env").arg(key).env(key, value);
        }
        command.args(["--entrypoint", "/bin/sh", image, "-c"]);
        command.args([r#"exec eez-proof-signer "$@""#, "eez-proof-signer"]);
        command.arg(format!("--listen-addr=127.0.0.1:{port}"));
        command.arg(format!("--chain-config={L2_GENESIS_PATH}"));
        command.arg(format!(
            "--l1-chain-config={}",
            cfg.l1_chain_config.with_genesis(L1_GENESIS_PATH)
        ));
        if let Some(blocks) = cfg.max_request_blocks {
            command.arg(format!("--max-request-blocks={blocks}"));
        }
        command
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FollowerPorts {
    rpc: u16,
    auth: u16,
    p2p: u16,
}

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
    l1_chain_config: L1ChainConfig,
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
            (
                "EEZ_L1_CHAIN_CONFIG",
                self.l1_chain_config
                    .with_genesis(L1_GENESIS_PATH)
                    .to_string(),
            ),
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

/// A docker env file of the standard inputs and the extra variables.
fn env_file(standard: &[(&str, String)], extra: &[(String, String)]) -> String {
    use std::fmt::Write as _;

    let mut file = String::new();
    let variables = standard
        .iter()
        .map(|(key, value)| (*key, value.as_str()))
        .chain(
            extra
                .iter()
                .map(|(key, value)| (key.as_str(), value.as_str())),
        );
    for (key, value) in variables {
        let _ = writeln!(file, "{key}={value}");
    }
    file
}

/// Optional follower from another execution client, started from the caller's
/// image beside a native test and compared with the native node.
pub struct ExternalFollower {
    container: ContainerGuard,
    rpc_url: String,
    reference_rpc_url: String,
    l2_chain_id: u64,
    /// `None` after [`Self::stop`] saved the log.
    log_path: Option<PathBuf>,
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
        let l1_chain_config = world.cfg.l1_chain_config();
        let l1_genesis = inputs_dir.path().join("l1-genesis.json");
        share_file(l1_chain_config.genesis(), &l1_genesis)?;

        let rpc_lease = PortLease::tcp();
        let auth_lease = PortLease::tcp();
        let p2p_lease = PortLease::tcp_udp();
        let genesis = L2Genesis::load(&world.cfg.l2_genesis.0)?;
        let inputs = FollowerInputs {
            l1_rpc_url: world.l1_rpc(),
            l1_beacon_url: world.beacon.endpoint().to_owned(),
            l1_chain_id: DEV_CHAIN_ID,
            l1_chain_config,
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
        // The docker CLI reads the env file. It stays in the private directory.
        let env_path = inputs_dir.path().join("follower.env");
        std::fs::write(&env_path, env_file(&inputs.env(), &extra))
            .context("write external follower env file")?;
        set_mode(&env_path, PRIVATE_FILE_MODE)?;

        let name = format!(
            "eez-external-follower-{}-{label}-{}",
            std::process::id(),
            inputs.ports.rpc
        );
        let mut create = docker_command();
        create.args([
            "create",
            "--name",
            &name,
            "--label",
            FOLLOWER_LABEL,
            "--network",
            "host",
        ]);
        create.args(["--mount", &bind_mount(&out, OUT_DIR)]);
        create.args(["--mount", &bind_mount(&l1_genesis, L1_GENESIS_PATH)]);
        create.arg("--env-file").arg(&env_path).arg(&image);
        let (log_path, log_dir) = test_log_destination("eez-external-follower")?;
        // The guard exists before the container, so a failed or cancelled
        // start still removes it by name.
        let follower = Self {
            container: ContainerGuard::new(name),
            rpc_url: format!("http://127.0.0.1:{}", inputs.ports.rpc),
            reference_rpc_url: world.l2_rpc(),
            l2_chain_id: inputs.l2_chain_id,
            log_path: Some(log_path),
            _log_dir: log_dir,
            _inputs: inputs_dir,
        };
        docker(create)
            .await
            .with_context(|| format!("create external follower {image}"))?;
        drop((rpc_lease, auth_lease, p2p_lease));
        let mut start = docker_command();
        start.args(["start", follower.container.name()]);
        docker(start)
            .await
            .with_context(|| format!("start external follower {image}"))?;
        follower.wait_ready().await?;
        Ok(Some(follower))
    }

    /// The follower's L2 JSON-RPC URL on the host.
    pub fn rpc_url(&self) -> &str {
        &self.rpc_url
    }

    /// Wait until the follower and the native node have the same `tag` block,
    /// at or above `height`, with the same hash chain below it.
    pub async fn wait_for_prefix(
        &self,
        tag: BlockNumberOrTag,
        height: u64,
    ) -> Result<BlockNumHash> {
        wait_for_rpc_tag_prefix_convergence(
            &[&self.reference_rpc_url, &self.rpc_url],
            tag,
            height,
            FOLLOWER_CONVERGENCE_TIMEOUT,
        )
        .await
        .with_context(|| {
            format!(
                "external follower {} did not match the {tag} prefix of the native node at or above {height}",
                self.container.name()
            )
        })
    }

    /// Check the safe prefix at `height` and restart the container with its
    /// data. Then `settle` must settle a new L2 block on the native node and
    /// return its number, and the follower must reach that block as safe. The
    /// block must be above every block that the follower or the native node had
    /// before the restart, so a follower that serves its stored blocks but does
    /// not derive again fails. An idle test chain may not settle within the
    /// timeout, so the test gives the settlement.
    pub async fn restart_and_check<F, Fut>(&self, height: u64, settle: F) -> Result<()>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<u64>>,
    {
        self.wait_for_prefix(BlockNumberOrTag::Safe, height).await?;
        let stored = head_number(&self.rpc_url, BlockNumberOrTag::Latest)
            .await?
            .max(head_number(&self.reference_rpc_url, BlockNumberOrTag::Safe).await?);
        self.restart().await?;
        let settled = settle()
            .await
            .context("settle an L2 block after the restart")?;
        ensure!(
            settled > stored,
            "the settlement after the restart is at L2 block {settled}, not above the stored block {stored}"
        );
        self.wait_for_prefix(BlockNumberOrTag::Safe, settled)
            .await
            .map(drop)
    }

    /// Restart the same container with its data and wait for its RPC.
    async fn restart(&self) -> Result<()> {
        let mut command = docker_command();
        command.args([
            "restart",
            "--time",
            CONTAINER_STOP_SECONDS,
            self.container.name(),
        ]);
        docker(command).await?;
        self.wait_ready().await
    }

    /// Stop the container and save its log. `Drop` does the same with a time
    /// limit when a test ends without this call.
    pub async fn stop(mut self) -> Result<()> {
        let mut command = docker_command();
        command.args([
            "stop",
            "--time",
            CONTAINER_STOP_SECONDS,
            self.container.name(),
        ]);
        let stopped = docker(command).await;
        self.save_logs().await;
        self.log_path = None;
        stopped
            .map(drop)
            .with_context(|| format!("stop external follower {}", self.container.name()))
    }

    async fn wait_ready(&self) -> Result<()> {
        let Err(error) = self.poll_ready().await else {
            return Ok(());
        };
        self.save_logs().await;
        Err(error.context(format!(
            "external follower {} log tail:\n{}",
            self.container.name(),
            self.log_tail()
        )))
    }

    async fn poll_ready(&self) -> Result<()> {
        let provider = ProviderBuilder::new().connect_http(self.rpc_url.parse()?);
        let deadline = Instant::now() + FOLLOWER_READY_TIMEOUT;
        loop {
            let mut inspect = docker_command();
            inspect.args([
                "inspect",
                "--format",
                "{{.State.Running}}",
                self.container.name(),
            ]);
            let remaining = deadline
                .saturating_duration_since(Instant::now())
                .max(FOLLOWER_READY_POLL);
            ensure!(
                output_within(inspect, remaining).await?.trim() == "true",
                "external follower {} exited before its RPC was ready",
                self.container.name()
            );
            let last_error =
                match tokio::time::timeout(FOLLOWER_RPC_TIMEOUT, provider.get_chain_id()).await {
                    Ok(Ok(chain_id)) => {
                        ensure!(
                            chain_id == self.l2_chain_id,
                            "external follower {} serves chain {chain_id}, expected {}",
                            self.container.name(),
                            self.l2_chain_id
                        );
                        return Ok(());
                    }
                    Ok(Err(error)) => anyhow!(error),
                    Err(_) => anyhow!("eth_chainId did not answer in {FOLLOWER_RPC_TIMEOUT:?}"),
                };
            if Instant::now() >= deadline {
                return Err(last_error.context(format!(
                    "external follower {} RPC was not ready in {FOLLOWER_READY_TIMEOUT:?}",
                    self.container.name()
                )));
            }
            tokio::time::sleep(FOLLOWER_READY_POLL).await;
        }
    }

    fn log_tail(&self) -> String {
        self.log_path
            .as_deref()
            .map(|path| last_lines(path, LOG_TAIL_LINES, None))
            .unwrap_or_default()
    }

    fn logs_command(&self) -> Option<Command> {
        let log = File::create(self.log_path.as_ref()?).ok()?;
        let err_log = log.try_clone().ok()?;
        let mut command = docker_command();
        command
            .args(["logs", self.container.name()])
            .stdout(Stdio::from(log))
            .stderr(Stdio::from(err_log));
        Some(command)
    }

    async fn save_logs(&self) {
        if let Some(command) = self.logs_command() {
            let _ = tokio::time::timeout(
                DOCKER_CLEANUP_TIMEOUT,
                tokio::process::Command::from(command)
                    .kill_on_drop(true)
                    .status(),
            )
            .await;
        }
    }
}

impl Drop for ExternalFollower {
    fn drop(&mut self) {
        if let Some(mut command) = self.logs_command() {
            run_bounded(&mut command);
        }
        if std::thread::panicking() {
            eprintln!(
                "\n== {} log tail ==\n{}",
                self.container.name(),
                self.log_tail()
            );
        }
    }
}

async fn head_number(rpc_url: &str, tag: BlockNumberOrTag) -> Result<u64> {
    Ok(l2_block_by_tag(rpc_url, tag)
        .await?
        .with_context(|| format!("{rpc_url} has no {tag} block"))?
        .number)
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use super::*;
    use crate::NativeL1Profile;

    fn inputs(reference: Option<&str>) -> FollowerInputs {
        FollowerInputs {
            l1_rpc_url: "http://l1".to_owned(),
            l1_beacon_url: "http://beacon".to_owned(),
            l1_chain_id: 1,
            l1_chain_config: L1ChainConfig::Ethereum(PathBuf::from("/host/l1-genesis.json")),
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
        let kurtosis: BTreeMap<&str, &str> = block
            .lines()
            .take_while(|line| line.trim() != "}")
            .filter_map(|line| line.trim().strip_prefix('"')?.split_once("\": "))
            .map(|(key, value)| (key, value.trim_end_matches(',')))
            .collect();
        let native: BTreeMap<&str, String> =
            inputs(Some("http://reference")).env().into_iter().collect();
        assert_eq!(
            native.keys().copied().collect::<BTreeSet<_>>(),
            kurtosis.keys().copied().collect::<BTreeSet<_>>()
        );
        assert_eq!(
            native.keys().copied().collect::<BTreeSet<_>>(),
            FOLLOWER_ENV_KEYS.into_iter().collect::<BTreeSet<_>>()
        );
        let literals: Vec<(&str, &str)> = kurtosis
            .iter()
            .filter_map(|(key, value)| Some((*key, value.strip_prefix('"')?.strip_suffix('"')?)))
            .collect();
        assert_eq!(literals.len(), 3, "main.star container paths: {literals:?}");
        for (key, value) in literals {
            assert_eq!(native[key], value, "{key}");
        }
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
    fn follower_keeps_the_gnosis_profile_with_the_container_genesis() {
        let mut gnosis = inputs(None);
        gnosis.l1_chain_config =
            NativeL1Profile::GnosisPrague.l1_chain_config("/host/l1-genesis.json");
        let env: BTreeMap<_, _> = gnosis.env().into_iter().collect();
        assert_eq!(env["EEZ_L1_CHAIN_CONFIG"], "gnosis:/genesis/genesis.json");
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
        for image in ["client eez", "client\neez", "-client:eez", "--privileged"] {
            assert!(image_from(name, Ok(image.to_owned())).is_err());
        }
        assert!(image_from(name, Err(VarError::NotUnicode("x".into()))).is_err());
    }

    #[test]
    fn signer_image_cannot_run_with_networking_denied() {
        assert!(
            SignerRuntime::image(None, NetworkPolicy::Denied)
                .unwrap()
                .is_none()
        );
        assert!(matches!(
            SignerRuntime::image(Some("my-prover:eez".to_owned()), NetworkPolicy::Allowed),
            Ok(Some(SignerRuntime::Image(image))) if image == "my-prover:eez"
        ));
        assert!(
            SignerRuntime::image(Some("my-prover:eez".to_owned()), NetworkPolicy::Denied).is_err()
        );
    }

    #[test]
    fn extra_env_must_be_new_one_line_strings() {
        assert_eq!(
            parse_extra_env(r#"{"MY_FLAG":"1"}"#).unwrap(),
            vec![("MY_FLAG".to_owned(), "1".to_owned())]
        );
        assert!(parse_extra_env(r#"{"XDG_RUNTIME_DIR":"/run/user/1"}"#).is_ok());
        for extra in [
            r#"{"MY_FLAG":1}"#,
            "[]",
            r#"{"EEZ_RPC_PORT":"1"}"#,
            r#"{"EEZ_L2_P2P_PORT":"1"}"#,
            r#"{"EEZ_L2_REFERENCE_RPC_URL":"http://other"}"#,
            r#"{"PATH":"/tmp"}"#,
            r#"{"DOCKER_TLS_VERIFY":"0"}"#,
            r#"{"LD_PRELOAD":"x.so"}"#,
            r#"{"MY FLAG":"1"}"#,
            r#"{"1FLAG":"1"}"#,
            r#"{"MY_FLAG":"a\nB=c"}"#,
        ] {
            assert!(parse_extra_env(extra).is_err(), "{extra}");
        }
    }

    #[test]
    fn native_workflow_rejects_the_same_extra_env_keys() {
        let workflow =
            std::fs::read_to_string(crate::repo_root().join(".github/workflows/native-e2e.yml"))
                .expect("read native-e2e.yml");
        let (_, list) = workflow
            .split_once("IN(")
            .expect("native-e2e.yml lists reserved keys");
        let (list, _) = list.split_once(')').expect("closed key list");
        let workflow: BTreeSet<&str> = list
            .split(',')
            .map(|key| key.trim().trim_matches('"'))
            .collect();
        let rust: BTreeSet<&str> = FOLLOWER_ENV_KEYS
            .into_iter()
            .chain(RESERVED_EXTRA_ENV)
            .collect();
        assert_eq!(workflow, rust);
    }

    #[test]
    fn docker_cli_gets_only_its_daemon_and_tls_environment() {
        let command = docker_command_with(|name| Some(OsString::from(format!("value-{name}"))));
        let names: BTreeSet<String> = envs(&command).into_keys().collect();
        assert_eq!(
            names,
            DOCKER_ENV
                .into_iter()
                .map(str::to_owned)
                .collect::<BTreeSet<_>>()
        );
        for name in ["DOCKER_TLS_VERIFY", "DOCKER_CERT_PATH", "XDG_RUNTIME_DIR"] {
            assert_eq!(envs(&command)[name], format!("value-{name}"));
        }
        let command =
            docker_command_with(|name| (name == "DOCKER_HOST").then(|| "unix:///d".into()));
        assert_eq!(
            envs(&command),
            BTreeMap::from([("DOCKER_HOST".to_owned(), "unix:///d".to_owned())])
        );
    }

    #[tokio::test]
    async fn a_command_that_does_not_finish_fails_after_the_timeout() {
        let mut sleep = Command::new("sleep");
        sleep.arg("30");
        let started = Instant::now();
        let error = output_within(sleep, Duration::from_millis(200))
            .await
            .unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(error.to_string().contains("did not finish"), "{error:#}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn drop_cleanup_leaves_the_worker_to_other_tasks() {
        let started = Instant::now();
        let (sent, received) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            tokio::spawn(async move {
                let _ = sent.send(started.elapsed());
            });
            let mut sleep = Command::new("sleep");
            sleep.arg("3");
            run_bounded(&mut sleep);
        });
        let elapsed = received.await.unwrap();
        assert!(
            elapsed < Duration::from_secs(2),
            "a task waited {elapsed:?} for the cleanup"
        );
    }

    #[tokio::test]
    async fn drop_cleanup_runs_on_a_current_thread_runtime() {
        run_bounded(&mut Command::new("true"));
    }

    #[test]
    fn stopping_an_attached_container_waits_for_the_last_cli_output() {
        let mut cli = Command::new("sh")
            .args(["-c", "sleep 1; exit 7"])
            .spawn()
            .unwrap();
        ContainerGuard::new(format!("eez-test-absent-{}", std::process::id()))
            .stop_attached(&mut cli);
        assert_eq!(
            cli.try_wait().unwrap().and_then(|status| status.code()),
            Some(7)
        );
    }

    #[test]
    fn env_file_has_one_line_per_variable() {
        let file = env_file(
            &[("EEZ_RPC_PORT", "1".to_owned())],
            &[("MY_FLAG".to_owned(), "a=b".to_owned())],
        );
        assert_eq!(file, "EEZ_RPC_PORT=1\nMY_FLAG=a=b\n");
    }

    fn signer_command(profile: NativeL1Profile, tls: Option<&str>, blocks: Option<u64>) -> Command {
        let cfg = ProofSignerConfig {
            rollup_manager_address: Address::repeat_byte(1),
            registry_address: Address::repeat_byte(2),
            chain_config: Path::new("/host/l2-genesis.json"),
            l1_chain_config: profile.l1_chain_config("/host/l1-genesis.json"),
            rollup_id: 1,
            signer_key: "0xsigner",
            vkey: B256::repeat_byte(3),
            proof_system: Address::repeat_byte(4),
            max_request_blocks: blocks,
        };
        let genesis = L2Genesis {
            block_hash: B256::repeat_byte(5),
            state_root: B256::repeat_byte(6),
            block_interval_seconds: 2,
        };
        let mounts = SignerMounts {
            l2_genesis: PathBuf::from("/private/l2-genesis.json"),
            l1_genesis: PathBuf::from("/private/l1-genesis.json"),
            tls: tls.map(PathBuf::from),
        };
        ImageSigner::command(
            "my-prover:eez",
            &cfg,
            &genesis,
            7_000,
            Address::repeat_byte(7),
            "signer",
            &mounts,
        )
    }

    fn args(command: &Command) -> Vec<String> {
        command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    fn envs(command: &Command) -> BTreeMap<String, String> {
        command
            .get_envs()
            .filter_map(|(key, value)| {
                Some((
                    key.to_string_lossy().into_owned(),
                    value?.to_string_lossy().into_owned(),
                ))
            })
            .collect()
    }

    #[test]
    fn image_signer_passes_secrets_by_name_and_keeps_the_contract() {
        let command = signer_command(NativeL1Profile::GnosisPrague, None, Some(16));
        let args = args(&command);
        assert!(args.iter().all(|arg| !arg.contains("0xsigner")));
        assert_eq!(envs(&command)["EEZ_PROOF_SIGNER_KEY"], "0xsigner");
        let key = args
            .iter()
            .position(|arg| arg == "EEZ_PROOF_SIGNER_KEY")
            .unwrap();
        assert_eq!(args[key - 1], "--env");
        for expected in [
            "--listen-addr=127.0.0.1:7000",
            "--chain-config=/out/l2-genesis.json",
            "--l1-chain-config=gnosis:/genesis/genesis.json",
            "--max-request-blocks=16",
        ] {
            assert!(
                args.iter().any(|arg| arg == expected),
                "{expected} in {args:?}"
            );
        }
        assert!(args.iter().all(|arg| !arg.contains(SIGNER_TLS_PATH)));
        assert!(!envs(&command).contains_key("EEZ_PROOF_SIGNER_TLS_DIR"));
    }

    #[test]
    fn image_signer_mounts_tls_only_when_the_test_uses_it() {
        let command = signer_command(NativeL1Profile::EthereumOsaka, Some("/private/tls"), None);
        let args = args(&command);
        assert!(
            args.iter()
                .any(|arg| arg == "--l1-chain-config=/genesis/genesis.json")
        );
        assert!(
            args.iter()
                .all(|arg| !arg.starts_with("--max-request-blocks"))
        );
        assert!(
            args.iter()
                .any(|arg| arg == "type=bind,src=/private/tls,dst=/tls/server,readonly")
        );
        assert_eq!(envs(&command)["EEZ_PROOF_SIGNER_TLS_DIR"], SIGNER_TLS_PATH);
    }

    #[test]
    fn l1_chain_config_keeps_the_profile_prefix() {
        for (profile, expected) in [
            (NativeL1Profile::EthereumOsaka, "/tmp/genesis.json"),
            (NativeL1Profile::EthereumPrague, "/tmp/genesis.json"),
            (NativeL1Profile::GnosisPrague, "gnosis:/tmp/genesis.json"),
        ] {
            let config = profile.l1_chain_config("/tmp/genesis.json");
            assert_eq!(config.to_string(), expected);
            assert_eq!(config.to_os_string(), expected);
            assert_eq!(config.genesis(), Path::new("/tmp/genesis.json"));
            assert_eq!(
                config.with_genesis(L1_GENESIS_PATH),
                profile.l1_chain_config(L1_GENESIS_PATH)
            );
        }
    }
}
