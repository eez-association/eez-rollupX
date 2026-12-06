//! Optional follower from another execution client, run from a caller's image.
//!
//! Set `EEZ_TEST_EXTERNAL_FOLLOWER_IMAGE` to start it. The container gets the
//! same inputs as a Kurtosis extra follower (testing/kurtosis/README.md) and
//! `EEZ_TEST_EXTERNAL_FOLLOWER_ENV`, a JSON object of additional variables.
//! Without the image, every method returns at once and tests run unchanged.

use std::{
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use alloy_primitives::B256;
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

use crate::{NativeWorld, ports::PortLease};

const EXTERNAL_FOLLOWER_IMAGE_ENV: &str = "EEZ_TEST_EXTERNAL_FOLLOWER_IMAGE";
const EXTERNAL_FOLLOWER_EXTRA_ENV: &str = "EEZ_TEST_EXTERNAL_FOLLOWER_ENV";
const TIMEOUT: Duration = Duration::from_mins(4);

pub struct ExternalFollower(Option<Container>);

impl ExternalFollower {
    /// Start the caller's follower beside `world` if an image is configured.
    pub async fn start(world: &NativeWorld, label: &str) -> Result<Self> {
        match std::env::var(EXTERNAL_FOLLOWER_IMAGE_ENV) {
            Ok(image) => Ok(Self(Some(Container::start(world, label, image).await?))),
            Err(_) => Ok(Self(None)),
        }
    }

    /// Restart the same container with its data and wait for its RPC.
    pub async fn restart(&self) -> Result<()> {
        match &self.0 {
            Some(container) => container.restart().await,
            None => Ok(()),
        }
    }

    /// Wait until the follower has the reference's latest block and the same
    /// receipts for `transactions`, including blocks that are not yet settled.
    pub async fn wait_for_unsafe(&self, reference: &str, transactions: &[B256]) -> Result<()> {
        match &self.0 {
            Some(container) => container.wait_for_unsafe(reference, transactions).await,
            None => Ok(()),
        }
    }

    /// Wait until the follower's `tag` block is at least `height` and matches the reference.
    pub async fn wait_for_tag(&self, reference: &str, tag: &str, height: u64) -> Result<()> {
        match &self.0 {
            Some(container) => container.wait_for_tag(reference, tag, height).await,
            None => Ok(()),
        }
    }
}

struct Container {
    name: String,
    port: u16,
    client: reqwest::Client,
    _inputs: tempfile::TempDir,
}

impl Container {
    async fn start(world: &NativeWorld, label: &str, image: String) -> Result<Self> {
        let env = world.partial_follower_env();
        let input = |name: &str| {
            env.iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value.clone())
                .with_context(|| format!("fixture follower environment has no {name}"))
        };
        let inputs = tempfile::tempdir()?;
        let out = inputs.path().join("out");
        std::fs::create_dir(&out)?;
        std::fs::copy(&world.cfg.l2_genesis.0, out.join("l2-genesis.json"))?;
        std::fs::copy(
            input("EEZ_L1_CHAIN_PATH")?,
            inputs.path().join("l1-genesis.json"),
        )?;
        let mut deployments = String::new();
        for name in [
            "EEZ_REGISTRY_ADDRESS",
            "EEZ_ROLLUP_ID",
            "EEZ_ROLLUP_MANAGER_ADDRESS",
            "EEZ_ECDSA_PROOF_SYSTEM_ADDRESS",
        ] {
            deployments.push_str(&format!("{name}={}\n", input(name)?));
        }
        deployments.push_str(&format!(
            "EEZ_REGISTRY_DEPLOY_BLOCK={}\n",
            world.dep.deploy_block
        ));
        std::fs::write(out.join("deployments.env"), deployments)?;
        for path in [inputs.path(), out.as_path()] {
            set_mode(path, 0o755)?;
        }
        for path in [
            out.join("l2-genesis.json"),
            out.join("deployments.env"),
            inputs.path().join("l1-genesis.json"),
        ] {
            set_mode(&path, 0o644)?;
        }
        let port = PortLease::tcp().port();
        let name = format!(
            "eez-external-follower-{}-{label}-{port}",
            std::process::id()
        );
        let l1_config = input("EEZ_L1_CHAIN_CONFIG")?;
        let l1_config = match l1_config.split_once(':') {
            Some((network, _)) => format!("{network}:/genesis/genesis.json"),
            None => "/genesis/genesis.json".to_owned(),
        };
        let mut variables = vec![
            ("EEZ_L1_RPC_URL".to_owned(), input("EEZ_L1_RPC_URL")?),
            ("EEZ_L1_BEACON_URL".to_owned(), input("EEZ_L1_BEACON_URL")?),
            ("EEZ_L1_CHAIN_ID".to_owned(), input("EEZ_L1_CHAIN_ID")?),
            ("EEZ_L1_CHAIN_CONFIG".to_owned(), l1_config),
            ("EEZ_L2_CHAIN_ID".to_owned(), world.l2_chain_id.to_string()),
            (
                "EEZ_L2_GENESIS".to_owned(),
                "/out/l2-genesis.json".to_owned(),
            ),
            (
                "EEZ_L2_BLOCK_TIME_MS".to_owned(),
                input("EEZ_L2_BLOCK_TIME_MS")?,
            ),
            ("EEZ_L2_REFERENCE_RPC_URL".to_owned(), world.l2_rpc()),
            (
                "EEZ_DEPLOYMENTS_FILE".to_owned(),
                "/out/deployments.env".to_owned(),
            ),
            ("EEZ_RPC_PORT".to_owned(), port.to_string()),
        ];
        if let Ok(extra) = std::env::var(EXTERNAL_FOLLOWER_EXTRA_ENV) {
            let extra: serde_json::Map<String, Value> = serde_json::from_str(&extra)
                .with_context(|| format!("{EXTERNAL_FOLLOWER_EXTRA_ENV} must be a JSON object"))?;
            for (key, value) in extra {
                let value = value
                    .as_str()
                    .with_context(|| format!("{key} must be a string"))?
                    .to_owned();
                variables.push((key, value));
            }
        }
        let mut args = vec![
            "run".to_owned(),
            "--detach".to_owned(),
            "--name".to_owned(),
            name.clone(),
            "--label".to_owned(),
            "eez.test.external-follower=1".to_owned(),
            "--network".to_owned(),
            "host".to_owned(),
            "--mount".to_owned(),
            format!("type=bind,src={},dst=/out,readonly", out.display()),
            "--mount".to_owned(),
            format!(
                "type=bind,src={},dst=/genesis/genesis.json,readonly",
                inputs.path().join("l1-genesis.json").display()
            ),
        ];
        for (key, value) in variables {
            args.extend(["--env".to_owned(), format!("{key}={value}")]);
        }
        args.push(image);
        docker(&args)?;
        let follower = Self {
            name,
            port,
            client: reqwest::Client::builder()
                .timeout(Duration::from_secs(5))
                .build()?,
            _inputs: inputs,
        };
        follower.wait_ready().await?;
        Ok(follower)
    }

    fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    async fn restart(&self) -> Result<()> {
        docker(&[
            "restart".to_owned(),
            "--time".to_owned(),
            "10".to_owned(),
            self.name.clone(),
        ])?;
        self.wait_ready().await
    }

    async fn wait_for_unsafe(&self, reference: &str, transactions: &[B256]) -> Result<()> {
        ensure!(!transactions.is_empty(), "unsafe check needs transactions");
        self.until("unsafe head and receipts", || async {
            let head = self
                .rpc(reference, "eth_getBlockByNumber", json!(["latest", false]))
                .await?;
            if !self.same_block(reference, &head["number"]).await? {
                return Ok(false);
            }
            for hash in transactions {
                let expected = self
                    .rpc(reference, "eth_getTransactionReceipt", json!([hash]))
                    .await?;
                ensure!(!expected.is_null(), "reference has no receipt for {hash}");
                let actual = self
                    .rpc(&self.url(), "eth_getTransactionReceipt", json!([hash]))
                    .await?;
                if actual.is_null() || actual["blockHash"] != expected["blockHash"] {
                    return Ok(false);
                }
                for field in ["status", "gasUsed", "cumulativeGasUsed", "logs"] {
                    ensure!(
                        actual[field] == expected[field],
                        "receipt {hash} {field} differs"
                    );
                }
            }
            Ok(true)
        })
        .await
    }

    async fn wait_for_tag(&self, reference: &str, tag: &str, height: u64) -> Result<()> {
        self.until(tag, || async {
            let own = self
                .rpc(&self.url(), "eth_getBlockByNumber", json!([tag, false]))
                .await?;
            if own.is_null() || quantity(&own["number"])? < height {
                return Ok(false);
            }
            let expected = self
                .rpc(
                    reference,
                    "eth_getBlockByNumber",
                    json!([own["number"], false]),
                )
                .await?;
            ensure!(
                expected["hash"] == own["hash"],
                "{tag} block {} differs from the reference",
                own["number"]
            );
            self.same_block(reference, &json!(format!("{height:#x}")))
                .await
        })
        .await
    }

    async fn same_block(&self, reference: &str, number: &Value) -> Result<bool> {
        let expected = self
            .rpc(reference, "eth_getBlockByNumber", json!([number, false]))
            .await?;
        let own = self
            .rpc(&self.url(), "eth_getBlockByNumber", json!([number, false]))
            .await?;
        if own.is_null() {
            return Ok(false);
        }
        for field in ["hash", "stateRoot", "receiptsRoot", "transactionsRoot"] {
            if own[field] != expected[field] {
                return Ok(false);
            }
        }
        Ok(true)
    }

    async fn until<F, Fut>(&self, what: &str, mut check: F) -> Result<()>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = Result<bool>>,
    {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            match check().await {
                Ok(true) => return Ok(()),
                Ok(false) => {}
                Err(error) if Instant::now() >= deadline => return Err(error),
                Err(_) => {}
            }
            if Instant::now() >= deadline {
                bail!(
                    "external follower {} did not match the reference {what} in {TIMEOUT:?}",
                    self.name
                );
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    async fn wait_ready(&self) -> Result<()> {
        let deadline = Instant::now() + Duration::from_mins(2);
        while Instant::now() < deadline {
            if self
                .rpc(&self.url(), "eth_blockNumber", json!([]))
                .await
                .is_ok()
            {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        bail!(
            "external follower {} RPC was not ready in 2 minutes",
            self.name
        )
    }

    async fn rpc(&self, url: &str, method: &str, params: Value) -> Result<Value> {
        let body: Value = self
            .client
            .post(url)
            .json(&json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}))
            .send()
            .await?
            .json()
            .await?;
        if let Some(error) = body.get("error") {
            bail!("{method} on {url} failed: {error}");
        }
        Ok(body["result"].clone())
    }
}

impl Drop for Container {
    fn drop(&mut self) {
        if let Ok(directory) = std::env::var("EEZ_TEST_LOG_DIR") {
            if let Ok(log) =
                std::fs::File::create(Path::new(&directory).join(format!("{}.log", self.name)))
            {
                let _ = Command::new("docker")
                    .args(["logs", &self.name])
                    .stdout(log.try_clone().map_or_else(|_| Stdio::null(), Stdio::from))
                    .stderr(Stdio::from(log))
                    .status();
            }
        }
        let _ = Command::new("docker")
            .args(["rm", "--force", &self.name])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

fn docker(args: &[String]) -> Result<()> {
    let output = Command::new("docker")
        .args(args)
        .output()
        .context("run docker")?;
    ensure!(
        output.status.success(),
        "docker {} failed: {}",
        args[0],
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

fn set_mode(path: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    Ok(())
}

fn quantity(value: &Value) -> Result<u64> {
    let text = value.as_str().context("expected a hex quantity")?;
    Ok(u64::from_str_radix(text.trim_start_matches("0x"), 16)?)
}
