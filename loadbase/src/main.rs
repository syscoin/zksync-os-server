mod erc20;
mod erc20_worker;
mod gas;
mod metrics;
mod wallets;

use alloy::{
    primitives::U256,
    providers::{Provider, ProviderBuilder},
    signers::{local::PrivateKeySigner, Signer},
};
use clap::{Parser, ValueEnum};
use erc20::distribute_varied;
use erc20_worker::{spawn_erc20_workers, WorkerConfig};
use gas::{resolve, GasMode};
use metrics::Metrics;
use parking_lot::RwLock;
use rand::{rngs::StdRng, Rng, SeedableRng};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

#[derive(Clone, Debug, ValueEnum)]
enum DestMode {
    Wallet,
    Random,
}

#[derive(Debug, Parser)]
#[command(author, version, about)]
struct Args {
    #[arg(long)]
    rpc_url: String,
    #[arg(long)]
    rich_privkey: String,
    #[arg(
        long,
        default_value = "legal winner thank year wave sausage worth useful legal winner thank yellow"
    )]
    mnemonic: String,
    #[arg(long, default_value_t = 10)]
    wallets: u32,
    #[arg(long)]
    duration: humantime::Duration,
    #[arg(long, default_value_t = 1000)]
    max_in_flight: u32,
    #[arg(long, default_value = "100000000000000")]
    amount_fund: String,
    #[arg(long)]
    estimate_gas: bool,
    #[arg(long, value_enum, default_value_t = DestMode::Wallet)]
    dest: DestMode,
    #[arg(long)]
    erc20_address: Option<String>,
    #[arg(long, default_value = "TestToken")]
    erc20_name: String,
    #[arg(long, default_value = "TTK")]
    erc20_symbol: String,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    //-------------------------------- env ----------------------------------//
    let args = Args::parse();
    let url = args.rpc_url.parse::<reqwest::Url>()?;
    let provider = ProviderBuilder::new().connect_http(url.clone()).erased();
    provider
        .client()
        .set_poll_interval(Duration::from_millis(100));
    let chain_id = provider.get_chain_id().await?;

    let rich_wallet = args
        .rich_privkey
        .parse::<PrivateKeySigner>()?
        .with_chain_id(Some(chain_id));
    let rich_address = rich_wallet.address();
    let funded = ProviderBuilder::new()
        .wallet(rich_wallet)
        .connect_http(url)
        .erased();
    funded
        .client()
        .set_poll_interval(Duration::from_millis(100));

    let wallets = wallets::derive(&args.mnemonic, args.wallets, chain_id)?;
    let addrs: Vec<_> = wallets.iter().map(|w| w.address()).collect();

    let base_eth: u128 = args.amount_fund.parse()?;
    let mut rng = StdRng::from_entropy();
    let eth_amounts: Vec<U256> = (0..addrs.len())
        .map(|_| U256::from(((base_eth as f64) * rng.gen_range(1.5..3.5)) as u128))
        .collect();
    wallets::prefund_varied(&funded, rich_address, &addrs, &eth_amounts).await?;

    //-------------------------------- transfer size ------------------------//
    let mut list: Vec<u128> = eth_amounts.iter().map(|x| x.to::<u128>()).collect();
    list.sort_unstable();
    let mean_transfer = U256::from(list[list.len() / 2] / 2); // 50 %

    //-------------------------------- ERC-20 deploy/distribute -------------//
    let supply = "1000000000000000000000000000000".parse::<U256>()?;
    let per_wallet = supply / U256::from(args.wallets);
    let token_amounts = vec![per_wallet; args.wallets as usize];

    let token_addr = match &args.erc20_address {
        Some(hex) => hex.parse()?,
        None => {
            erc20::deploy_and_mint(
                funded.clone(),
                rich_address,
                &args.erc20_name,
                &args.erc20_symbol,
                supply,
            )
            .await?
        }
    };
    println!("ERC-20 at {token_addr}");
    distribute_varied(funded, token_addr, &addrs, &token_amounts).await?;

    //-------------------------------- metrics & workers --------------------//
    let metrics = Metrics::new()?;
    metrics.spawn_reporter(Instant::now()); // start *after* distribution

    let running = Arc::new(AtomicBool::new(true));
    let dest_rand = matches!(args.dest, DestMode::Random);

    let gas = resolve(
        &provider,
        rich_address,
        U256::ZERO,
        if args.estimate_gas {
            GasMode::EstimateOnce
        } else {
            GasMode::Fixed(120_000)
        },
    )
    .await?;

    let cfg = WorkerConfig {
        gas_limit: gas,
        mean_amt: mean_transfer,
        token_addr,
        dest_random: dest_rand,
        rpc_url: args.rpc_url.clone(),
        all_addrs: addrs,
        rng: Arc::new(RwLock::new(StdRng::from_entropy())),
    };
    spawn_erc20_workers(
        provider.clone(),
        wallets,
        metrics.clone(),
        running.clone(),
        args.max_in_flight,
        cfg,
    );
    println!(
        "▶ ERC-20 test started with {} wallets, gas: {}",
        args.wallets, gas
    );

    //-------------------------------- run ----------------------------------//
    tokio::time::sleep(*args.duration).await;
    running.store(false, Ordering::Relaxed);
    tokio::time::sleep(Duration::from_secs(1)).await;
    println!("▶ Test finished");
    Ok(())
}
