//! One-shot cross-chain startup admission. Pure posts bootstrap follower progress.
use std::{
    env,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use alloy_eips::BlockNumberOrTag;
use alloy_primitives::B256;
use alloy_provider::{Provider, RootProvider};
use eyre::{OptionExt, Result, ensure};
use reqwest::{Client, Url};
use reth_tasks::TaskExecutor;
use serde::Deserialize;
use tokio::sync::watch;

pub(crate) struct Config {
    deliveries: Url,
    follower: RootProvider,
    local: RootProvider,
}

fn endpoint(name: &str, value: &str) -> Result<Url> {
    let url = Url::parse(value).map_err(|_| eyre::eyre!("invalid {name}"))?;
    ensure!(
        matches!(url.scheme(), "http" | "https") && url.host().is_some(),
        "invalid {name}"
    );
    Ok(url)
}

impl Config {
    fn parse(
        relay: Option<&str>,
        follower: Option<&str>,
        local: Option<&str>,
    ) -> Result<Option<Self>> {
        match (relay, follower) {
            (None, None) => Ok(None),
            (Some(relay), Some(follower)) => {
                let mut deliveries = endpoint("EEZ_STARTUP_RELAY_URL", relay)?;
                deliveries
                    .path_segments_mut()
                    .map_err(|_| eyre::eyre!("invalid relay base URL"))?
                    .pop_if_empty()
                    .extend([
                        "relay",
                        "v1",
                        "data",
                        "bidtraces",
                        "proposer_payload_delivered",
                    ]);
                deliveries.query_pairs_mut().append_pair("limit", "1");
                Ok(Some(Self {
                    deliveries,
                    local: RootProvider::new_http(endpoint(
                        "EEZ_L2_RPC_URL",
                        local.ok_or_eyre("EEZ_L2_RPC_URL is required in composer mode")?,
                    )?),
                    follower: RootProvider::new_http(endpoint(
                        "EEZ_STARTUP_FOLLOWER_RPC_URL",
                        follower,
                    )?),
                }))
            }
            _ => {
                eyre::bail!("set EEZ_STARTUP_RELAY_URL and EEZ_STARTUP_FOLLOWER_RPC_URL together");
            }
        }
    }

    pub(crate) fn from_env() -> Result<Option<Self>> {
        let read = |key| match env::var(key) {
            Ok(v) => Ok(Some(v)),
            Err(env::VarError::NotPresent) => Ok(None),
            Err(_) => Err(eyre::eyre!("invalid {key}")),
        };
        Self::parse(
            read("EEZ_STARTUP_RELAY_URL")?.as_deref(),
            read("EEZ_STARTUP_FOLLOWER_RPC_URL")?.as_deref(),
            read("EEZ_L2_RPC_URL")?.as_deref(),
        )
    }

    pub(crate) fn observe(
        self,
        executor: &TaskExecutor,
        l1: RootProvider,
        genesis: B256,
    ) -> Result<watch::Receiver<bool>> {
        let started = SystemTime::now().duration_since(UNIX_EPOCH)?;
        let http = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let (open, ready) = watch::channel(false);
        tracing::info!(
            "holding cross-chain sources until relay delivery and follower safe-head advancement"
        );
        executor.spawn_task(async move {
            let mut initial_safe = None;
            let mut next_warning = tokio::time::Instant::now();
            loop {
                let sample = async {
                    // Return only static reasons. Transport errors can contain private URLs.
                    let first = self
                        .follower
                        .get_block_by_number(0.into())
                        .await
                        .map_err(|_| "cannot read follower genesis")?
                        .ok_or("missing follower genesis")?;
                    if first.header.hash != genesis {
                        return Err("follower genesis mismatch");
                    }
                    let safe = self
                        .follower
                        .get_block_by_number(BlockNumberOrTag::Safe)
                        .await
                        .map_err(|_| "cannot read follower safe head")?
                        .ok_or("missing follower safe head")?
                        .header;
                    let local_block = self
                        .local
                        .get_block_by_number(safe.number.into())
                        .await
                        .map_err(|_| "cannot read local L2 block")?
                        .ok_or("missing local L2 block")?;
                    require_progress(
                        &mut initial_safe,
                        safe.number,
                        safe.hash,
                        local_block.header.hash,
                    )?;
                    let mut response = http
                        .get(self.deliveries.clone())
                        .send()
                        .await
                        .map_err(|_| "relay request failed")?;
                    if !response.status().is_success() {
                        return Err("relay returned an unsuccessful status");
                    }
                    // The data API was asked for one bid trace. Bound even chunked error responses.
                    let mut body = Vec::new();
                    while let Some(chunk) = response
                        .chunk()
                        .await
                        .map_err(|_| "cannot read relay response")?
                    {
                        if body.len() + chunk.len() > 16 * 1024 {
                            return Err("oversized relay bid trace");
                        }
                        body.extend_from_slice(&chunk);
                    }
                    let deliveries: Vec<Delivery> =
                        serde_json::from_slice(&body).map_err(|_| "invalid relay response")?;
                    let [delivery] = deliveries.as_slice() else {
                        return Err("expected one relay delivery");
                    };
                    let number = delivery
                        .block_number
                        .parse::<u64>()
                        .map_err(|_| "invalid relay block number")?;
                    let block = l1
                        .get_block_by_number(number.into())
                        .await
                        .map_err(|_| "cannot read local L1 block")?
                        .ok_or("missing local L1 block")?;
                    if !delivery.matches(number, &block.header, started) {
                        return Err("waiting for a new canonical relay delivery");
                    }
                    Ok((number, safe.number))
                };
                let reason = match tokio::time::timeout(Duration::from_secs(3), sample).await {
                    Ok(Ok((delivered_l1, follower_safe))) => {
                        tracing::info!(
                            delivered_l1,
                            follower_safe,
                            initial_safe,
                            "cross-chain startup gate opened"
                        );
                        open.send_replace(true);
                        return;
                    }
                    Ok(Err(reason)) => reason,
                    Err(_) => "startup check timed out",
                };
                let now = tokio::time::Instant::now();
                if now >= next_warning {
                    tracing::warn!(
                        reason,
                        initial_safe,
                        "cross-chain startup gate still closed"
                    );
                    next_warning = now + Duration::from_secs(30);
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        });
        Ok(ready)
    }
}

fn require_progress(
    initial: &mut Option<u64>,
    height: u64,
    safe: B256,
    local: B256,
) -> Result<(), &'static str> {
    if safe != local {
        return Err("follower safe hash differs from Composer");
    }
    if height <= *initial.get_or_insert(height) {
        return Err("waiting for follower safe-head advancement");
    }
    Ok(())
}

#[derive(Deserialize)]
struct Delivery {
    block_number: String,
    block_hash: B256,
    parent_hash: B256,
}

impl Delivery {
    fn matches(
        &self,
        number: u64,
        header: &alloy_rpc_types_eth::Header,
        started: Duration,
    ) -> bool {
        number > 0
            && header.number == number
            && Duration::from_secs(header.timestamp) >= started
            && header.hash == self.block_hash
            && header.parent_hash == self.parent_hash
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_matching_safe_blocks_establish_and_advance_the_baseline() {
        let mut initial = None;
        let hash = B256::repeat_byte(1);
        assert!(require_progress(&mut initial, 7, hash, B256::ZERO).is_err());
        assert_eq!(initial, None);
        for height in [7, 6, 7] {
            assert!(require_progress(&mut initial, height, hash, hash).is_err());
        }
        assert!(require_progress(&mut initial, 8, hash, B256::ZERO).is_err());
        assert_eq!(initial, Some(7));
        assert!(require_progress(&mut initial, 8, hash, hash).is_ok());
    }

    #[test]
    fn only_a_new_canonical_delivery_can_open_the_gate() {
        let header = alloy_rpc_types_eth::Header {
            hash: B256::repeat_byte(1),
            inner: alloy_consensus::Header {
                number: 2,
                timestamp: 100,
                parent_hash: B256::repeat_byte(2),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut delivery = Delivery {
            block_number: "2".into(),
            block_hash: header.hash,
            parent_hash: header.parent_hash,
        };
        assert!(delivery.matches(2, &header, Duration::from_secs(99)));
        assert!(!delivery.matches(2, &header, Duration::from_millis(100_001)));
        assert!(!delivery.matches(1, &header, Duration::ZERO));
        delivery.parent_hash = B256::ZERO;
        assert!(!delivery.matches(2, &header, Duration::ZERO));
        delivery.parent_hash = header.parent_hash;
        delivery.block_hash = B256::ZERO;
        assert!(!delivery.matches(2, &header, Duration::ZERO));
    }

    #[test]
    fn both_startup_endpoints_are_required_when_enabled() {
        let endpoint = Some("http://127.0.0.1:1234");
        assert!(Config::parse(None, None, None).unwrap().is_none());
        assert!(
            Config::parse(endpoint, endpoint, endpoint)
                .unwrap()
                .is_some()
        );
        for local in [None, Some(""), Some("file:///tmp/test")] {
            let error = Config::parse(endpoint, endpoint, local).err().unwrap();
            assert!(error.to_string().contains("EEZ_L2_RPC_URL"));
        }
        for pair in [
            (None, endpoint),
            (endpoint, None),
            (Some(""), endpoint),
            (endpoint, Some("file:///tmp/test")),
        ] {
            assert!(Config::parse(pair.0, pair.1, endpoint).is_err());
        }
    }
}
