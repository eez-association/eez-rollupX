//! Own the private midpoint network until the operator stops the process.
use std::path::Path;

use anyhow::{Context, Result};
use eez_testkit::setup_midpoint_e2e;
use serde_json::json;
use tokio::net::{TcpStream, UnixListener};
use tokio::signal::unix::{SignalKind, signal};
use tokio::task::JoinSet;

async fn forward(listener: UnixListener, port: u16) -> Result<()> {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            incoming = listener.accept() => {
                let (mut client, _) = incoming?;
                connections.spawn(async move {
                    let mut server = TcpStream::connect(("127.0.0.1", port)).await?;
                    tokio::io::copy_bidirectional(&mut client, &mut server).await
                });
            }
            Some(result) = connections.join_next(), if !connections.is_empty() => {
                if let Err(error) = result? { eprintln!("RPC connection closed: {error}"); }
            }
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let directory = std::env::args_os()
        .nth(1)
        .context("expected an empty RPC socket directory")?;
    let directory = Path::new(&directory);
    let mut stop = signal(SignalKind::terminate())?;
    let mut world = setup_midpoint_e2e().await?;
    let (probe, proxy, follower) = world.start_midpoint_observers("midpoint-follower").await?;
    let mut listeners = JoinSet::new();
    for (name, url) in [
        ("l1", world.l1_rpc()),
        ("l2", world.l2_rpc()),
        ("follower", follower.l2_rpc_url()),
        ("l1-front", world.l1_xchain()),
        ("l2-front", world.l2_xchain()),
    ] {
        let port = reqwest::Url::parse(&url)?
            .port()
            .context("missing local RPC port")?;
        listeners.spawn(forward(
            UnixListener::bind(directory.join(format!("{name}.sock")))?,
            port,
        ));
    }
    let metadata = json!({"l2ChainId":world.l2_chain_id,"referenceTimestamp":world.cfg.genesis_time,
        "l2Probe":probe,"l1ProbeProxy":proxy,"postTarget":world.post_batch_target});
    std::fs::write(
        directory.join("network.tmp"),
        serde_json::to_vec_pretty(&metadata)?,
    )?;
    std::fs::rename(
        directory.join("network.tmp"),
        directory.join("network.json"),
    )?;
    tokio::select! {
        _ = stop.recv() => (),
        result = tokio::signal::ctrl_c() => result?,
        Some(result) = listeners.join_next() => return result?,
    }
    world.midpoint_succeeded();
    Ok(())
}
