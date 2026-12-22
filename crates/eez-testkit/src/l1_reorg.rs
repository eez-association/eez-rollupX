//! Controlled consensus for the existing native Ethereum cross-chain fixture.
//! The composer remains alive during the reorg, including its held-pool ledger.

use super::{
    BundleStub, CrossChainConfig, CrossChainWorld, NativeL1Profile, repo_root,
    test_log_destination, wait_for,
};
use alloy_primitives::B256;
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    process::{Child, Command, Stdio},
    time::Duration,
};

/// Owns a test-only Engine API driver. Its payloads come from the embedded L1.
pub struct L1ReorgControl {
    child: Option<Child>,
    control: tempfile::TempDir,
    log_path: PathBuf,
    _log_dir: Option<tempfile::TempDir>,
}

/// Start the existing native fixture with controlled consensus from genesis.
/// Avoids a setup restart that would discard unpersisted local-miner history.
pub async fn setup_cross_chain_with_l1_reorg(
    extra_env: &[(&'static str, String)],
) -> Result<CrossChainWorld> {
    super::setup_cross_chain_inner(
        None,
        None,
        extra_env,
        NativeL1Profile::EthereumOsaka,
        false,
        None,
        true,
    )
    .await
}

/// Keep canonical derivation on the embedded EL while the target RPC can hide
/// an individual bundle's target from the observer.
pub async fn setup_reorg_with_target_rpc_faults(
    env: &[(&'static str, String)],
) -> Result<CrossChainWorld> {
    super::setup_cross_chain_inner(
        None,
        None,
        env,
        NativeL1Profile::EthereumOsaka,
        false,
        Some("EEZ_L1_TARGET_RPC_URL"),
        true,
    )
    .await
}

impl L1ReorgControl {
    pub(super) fn prepare(cfg: &CrossChainConfig, builder: &BundleStub) -> Result<Self> {
        ensure!(
            cfg.l1_profile == NativeL1Profile::EthereumOsaka,
            "controlled native reorg fixture requires Ethereum Osaka"
        );
        let control = tempfile::tempdir().context("L1 reorg control directory")?;
        std::fs::write(control.path().join("jwt.hex"), "11".repeat(32))?;
        // The controlled EL has a standard transaction pool, not a bundle endpoint.
        std::fs::write(
            builder.capture_dir().join("control/raw-transactions.json"),
            b"{}",
        )?;
        let (log_path, log_dir) = test_log_destination("l1-consensus")?;
        Ok(Self {
            child: None,
            control,
            log_path,
            _log_dir: log_dir,
        })
    }

    pub(super) fn env(&self) -> [(&'static str, String); 2] {
        [
            ("EEZ_L1_CHAIN", "devnet".into()),
            (
                "EEZ_L1_JWT_SECRET",
                self.control
                    .path()
                    .join("jwt.hex")
                    .to_string_lossy()
                    .into_owned(),
            ),
        ]
    }

    pub(super) async fn start(
        &mut self,
        cfg: &CrossChainConfig,
        history_end: Option<u64>,
    ) -> Result<()> {
        let log = std::fs::File::create(&self.log_path)?;
        let history_args = history_end
            .map(|timestamp| ["--replay-history-until".to_owned(), timestamp.to_string()]);
        // Read cadence from the fresh network the roles actually validate.
        let l2: alloy_genesis::Genesis =
            serde_json::from_slice(&std::fs::read(&cfg.l2_genesis.0)?)?;
        let profile: eez_protocol::l2::DerivationConfig =
            serde_json::from_value(l2.config.extra_fields["rollupX"].clone())?;
        let block_seconds =
            profile.block_interval_seconds * u64::from(profile.sync_interval_blocks);
        self.child = Some(
            Command::new("python3")
                .arg(repo_root().join("scripts/native-l1-consensus.py"))
                .args([
                    "--rpc",
                    &cfg.l1_rpc_url(),
                    "--engine",
                    &format!("http://127.0.0.1:{}", cfg.l1_auth_port),
                ])
                .arg("--jwt")
                .arg(self.control.path().join("jwt.hex"))
                .arg("--control")
                .arg(self.control.path())
                .args([
                    "--genesis-time",
                    &cfg.genesis_time.to_string(),
                    "--block-seconds",
                    &block_seconds.to_string(),
                ])
                .args(history_args.into_iter().flatten())
                .stderr(Stdio::from(log.try_clone()?))
                .stdout(Stdio::from(log))
                .spawn()
                .context("start native L1 consensus driver")?,
        );
        let ready = self.control.path().join("ready.json");
        wait_for(Duration::from_secs(30), || async {
            Ok(ready.exists().then_some(()))
        })
        .await
        .with_context(|| format!("L1 consensus startup: {}", self.diagnostics()))?;
        self.check_running()?;
        if let Some(end) = history_end {
            let complete = self.control.path().join("history-ready.json");
            // The dense-history tests already allow this bounded replay window.
            // Startup and transaction-receipt deadlines remain unchanged.
            wait_for(Duration::from_mins(90), || {
                let running = self.check_running();
                let complete = complete.exists();
                async move {
                    running?;
                    Ok(complete.then_some(()))
                }
            })
            .await
            .with_context(|| format!("L1 history preparation: {}", self.diagnostics()))?;
            let checkpoint: Value = serde_json::from_slice(&std::fs::read(complete)?)?;
            let expected_number =
                (end - cfg.genesis_time) / (super::CROSS_CHAIN_L1_BLOCK_TIME_MS / 1000);
            ensure!(
                checkpoint["timestamp"] == format!("{end:#x}")
                    && checkpoint["number"] == format!("{expected_number:#x}"),
                "L1 history checkpoint does not match the requested interval"
            );
        }
        self.check_running()
    }

    fn diagnostics(&self) -> String {
        std::fs::read_to_string(&self.log_path).unwrap_or_default()
    }

    fn check_running(&mut self) -> Result<()> {
        ensure!(
            self.child
                .as_mut()
                .context("consensus driver not started")?
                .try_wait()?
                .is_none(),
            "L1 consensus driver exited: {}",
            self.diagnostics()
        );
        Ok(())
    }

    /// Finalize the actual current head through Engine API and acknowledge its
    /// identity. Subsequent fixture reorgs cannot cross this boundary.
    pub async fn finalize_head(&mut self) -> Result<alloy_eips::BlockNumHash> {
        self.finalize_at(None).await
    }

    /// Finalize a canonical ancestor (or the current head) without rewinding the head.
    pub async fn finalize_at(&mut self, number: Option<u64>) -> Result<alloy_eips::BlockNumHash> {
        self.check_running()?;
        let acknowledged = self.control.path().join("finalized-head.json");
        if acknowledged.exists() {
            std::fs::remove_file(&acknowledged)?;
        }
        let request = self.control.path().join("finalize-head.json");
        std::fs::write(request.with_extension("tmp"), serde_json::to_vec(&number)?)?;
        std::fs::rename(request.with_extension("tmp"), request)?;
        wait_for(Duration::from_secs(10), || async {
            Ok(acknowledged.exists().then_some(()))
        })
        .await
        .with_context(|| format!("L1 finalization failed: {}", self.diagnostics()))?;
        self.check_running()?;
        let record: Value = serde_json::from_slice(&std::fs::read(acknowledged)?)?;
        let number = record["number"]
            .as_str()
            .context("finalized number missing")?;
        Ok(alloy_eips::BlockNumHash::new(
            u64::from_str_radix(
                number
                    .strip_prefix("0x")
                    .context("finalized number is not hex")?,
                16,
            )?,
            record["hash"]
                .as_str()
                .context("finalized hash missing")?
                .parse()?,
        ))
    }

    /// Hold the canonical parent until the caller submits and releases an exact slot.
    pub async fn hold(&mut self) -> Result<()> {
        self.check_running()?;
        for name in ["held.json", "resumed.json"] {
            let path = self.control.path().join(name);
            if path.exists() {
                std::fs::remove_file(path)?;
            }
        }
        std::fs::write(self.control.path().join("hold.json"), b"{}")?;
        wait_for(Duration::from_secs(10), || async {
            Ok(self.control.path().join("held.json").exists().then_some(()))
        })
        .await?;
        self.check_running()
    }

    /// Build the selected slot from the real pool, then resume wall-clock consensus.
    pub async fn resume_slot(&mut self, parent: B256, timestamp: u64) -> Result<()> {
        self.check_running()?;
        ensure!(
            self.control.path().join("held.json").exists(),
            "consensus is not held"
        );
        let request = self.control.path().join("resume.new.json");
        std::fs::write(
            &request,
            serde_json::to_vec(&json!({"parent": parent, "timestamp": timestamp}))?,
        )?;
        std::fs::rename(request, self.control.path().join("resume.json"))?;
        wait_for(Duration::from_secs(90), || async {
            Ok(self
                .control
                .path()
                .join("resumed.json")
                .exists()
                .then_some(()))
        })
        .await?;
        self.check_running()
    }

    /// Omit one future consensus slot while preserving the current branch.
    /// The next block still comes from the real Engine API payload builder.
    pub async fn skip_slot(&mut self, timestamp: u64) -> Result<()> {
        self.arm_slot("skip", timestamp).await
    }

    /// Build the requested slot normally but hold its payload before import.
    /// Release only after the caller has observed the replacement dispatch.
    pub async fn delay_slot(&mut self, timestamp: u64) -> Result<()> {
        self.arm_slot("delay", timestamp).await
    }

    async fn arm_slot(&mut self, kind: &str, timestamp: u64) -> Result<()> {
        self.check_running()?;
        let result = self.control.path().join(format!("{kind}-slot-armed.json"));
        if result.exists() {
            std::fs::remove_file(&result)?;
        }
        let request = self.control.path().join(format!("{kind}-slot.new.json"));
        std::fs::write(
            &request,
            serde_json::to_vec(&json!({"timestamp": timestamp}))?,
        )?;
        std::fs::rename(
            request,
            self.control.path().join(format!("{kind}-slot.json")),
        )?;
        let record = wait_for(Duration::from_secs(10), || async {
            match std::fs::read(&result) {
                Ok(bytes) => Ok(Some(serde_json::from_slice::<Value>(&bytes)?)),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(error.into()),
            }
        })
        .await
        .with_context(|| format!("L1 {kind}-slot barrier failed: {}", self.diagnostics()))?;
        self.check_running()?;
        ensure!(
            record["timestamp"] == timestamp,
            "controlled slot identity mismatch"
        );
        Ok(())
    }

    /// Import the already-built original payload and wait for canonical adoption.
    /// Fails if no delayed payload is ready or the controller cannot import it.
    pub async fn release_delayed_slot(&mut self) -> Result<()> {
        self.finish_delayed_slot(false).await
    }

    /// Select the prebuilt empty sibling and retain the original payload for reorg_to.
    pub async fn park_delayed_slot(&mut self) -> Result<()> {
        wait_for(Duration::from_secs(30), || async {
            Ok(self
                .control
                .path()
                .join("delay-slot-built.json")
                .exists()
                .then_some(()))
        })
        .await?;
        self.finish_delayed_slot(true).await
    }

    async fn finish_delayed_slot(&mut self, park: bool) -> Result<()> {
        self.check_running()?;
        ensure!(
            self.control.path().join("delay-slot-built.json").exists(),
            "delayed payload has not been built"
        );
        let request = self.control.path().join("release-slot.new.json");
        std::fs::write(&request, serde_json::to_vec(&json!({"parkOriginal":park}))?)?;
        std::fs::rename(request, self.control.path().join("release-slot.json"))?;
        wait_for(Duration::from_secs(10), || async {
            Ok(self
                .control
                .path()
                .join("delay-slot-released.json")
                .exists()
                .then_some(()))
        })
        .await
        .with_context(|| format!("delayed slot release failed: {}", self.diagnostics()))?;
        self.check_running()
    }

    /// Replace the current unfinalized branch with a new block on this exact
    /// ancestor. The returned record includes the actual replacement identity.
    pub async fn reorg_to(&mut self, number: u64, hash: B256) -> Result<Value> {
        self.reorg_with_private_source(number, hash, None).await
    }

    /// The controlled L1 uses a public pool to model private bundles. When a
    /// private source is specified, wait for its reinsertion on unwind and clear
    /// the fixture pool before building any descendants of the selected sibling.
    pub async fn reorg_with_private_source(
        &mut self,
        number: u64,
        hash: B256,
        private_source: Option<B256>,
    ) -> Result<Value> {
        self.check_running()?;
        let result = self.control.path().join("reorg-result.json");
        if result.exists() {
            std::fs::remove_file(&result)?;
        }
        let request = self.control.path().join("reorg.new.json");
        std::fs::write(
            &request,
            serde_json::to_vec(
                &json!({"number": number, "hash": hash, "privateSource": private_source}),
            )?,
        )?;
        std::fs::rename(request, self.control.path().join("reorg.json"))?;
        let record = wait_for(Duration::from_secs(30), || async {
            match std::fs::read(&result) {
                Ok(bytes) => Ok(Some(serde_json::from_slice::<Value>(&bytes)?)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e.into()),
            }
        })
        .await
        .with_context(|| format!("L1 reorg failed: {}", self.diagnostics()))?;
        self.check_running()?;
        ensure!(
            record["number"] == number && record["hash"] == hash.to_string(),
            "L1 reorg acknowledgment identity mismatch"
        );
        Ok(record)
    }
}

impl Drop for L1ReorgControl {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child {
            let _ = child.kill();
            let _ = child.wait();
        }
        if std::thread::panicking() {
            eprintln!("L1 consensus driver:\n{}", self.diagnostics());
        }
    }
}
