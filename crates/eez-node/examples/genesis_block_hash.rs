fn main() -> eyre::Result<()> {
    let mut args = std::env::args().skip(1);
    let path = args.next().ok_or_else(|| {
        eyre::eyre!("usage: genesis_block_hash <genesis.json> [--network-profile <L1 profile> [Hoodi header JSON]]")
    })?;
    let genesis = eez_l1::chain_config::load_l2_genesis(std::path::Path::new(&path))?;
    let chain_spec = eez_evm::profile::chain_spec(genesis.into_genesis())?;
    match args.next().as_deref() {
        None => println!("{}", chain_spec.genesis_header().hash_slow()),
        Some("--network-profile") => {
            let l1_path = args
                .next()
                .ok_or_else(|| eyre::eyre!("missing L1 profile"))?;
            let header_path = args.next();
            eyre::ensure!(args.next().is_none(), "unexpected genesis tool argument");
            let l1 = eez_l1::chain_config::load_l1_chain_spec(std::path::Path::new(&l1_path))?;
            let schedule = eez_evm::profile::schedule(&chain_spec)?;
            let rules = eez_l1::chain_config::for_schedule(&l1, schedule)?;
            let profile = rules.profile(schedule, chain_spec.chain().id())?;
            if let Some(path) = header_path {
                eyre::ensure!(schedule.hoodi_shift(), "unexpected genesis tool argument");
                let header: alloy_consensus::Header =
                    serde_json::from_slice(&std::fs::read(path)?)?;
                rules.headers.validate(&header)?;
                let reference = schedule.config().l1_reference;
                eyre::ensure!(
                    header.number == reference.number
                        && header.timestamp == reference.timestamp
                        && header.mix_hash == reference.prev_randao
                        && header.hash_slow() == reference.hash,
                    "Hoodi reference header differs from the rendered genesis"
                );
            }
            println!("{}", profile.commitment());
        }
        Some(_) => {
            eyre::bail!("unexpected genesis tool argument");
        }
    }
    Ok(())
}
