//! ERC-20 deploy, mint, and sequential variable distribution.

use alloy::{
    primitives::{utils::format_units, Address, U256},
    providers::{DynProvider, Provider},
};
use anyhow::Result;
use std::time::Duration;
use tokio::time::{sleep, timeout};

alloy::sol!(
    #[sol(rpc)]
    SimpleERC20,
    "contracts/out/SimpleERC20.sol/SimpleERC20.json"
);

pub async fn deploy_and_mint(
    provider: DynProvider,
    sender: Address,
    name: &str,
    symbol: &str,
    supply: U256,
) -> Result<Address> {
    println!("▶ Deploying {name}/{symbol} …");
    // An explicit gas price keeps the wallet on legacy transactions on pre-London chains.
    let address = SimpleERC20::deploy_builder(
        &provider,
        U256::from(1_000_000_000u64),
        name.to_owned(),
        symbol.to_owned(),
    )
    .from(sender)
    .gas_price(provider.get_gas_price().await?)
    .deploy()
    .await?;
    println!("   deployed at {address:?}\n");

    let token = SimpleERC20::new(address, &provider);
    let pending_mint = token
        .mint(sender, supply)
        .from(sender)
        .gas_price(provider.get_gas_price().await?)
        .send()
        .await?;
    println!("   mint tx hash {}", pending_mint.tx_hash());
    pending_mint.get_receipt().await?;

    let supply_eth = format_units(token.totalSupply().call().await?, 18u8)?;
    println!("   total supply {supply_eth}\n");
    Ok(address)
}

pub async fn distribute_varied(
    provider: DynProvider,
    token: Address,
    dests: &[Address],
    amounts: &[U256],
) -> Result<()> {
    assert_eq!(dests.len(), amounts.len(), "length mismatch");
    println!("▶ Distributing tokens sequentially …");

    let token = SimpleERC20::new(token, &provider);
    let timeout_s = 30;

    for (i, (&addr, &amt)) in dests.iter().zip(amounts).enumerate() {
        let pending = token
            .transfer(addr, amt)
            .gas_price(provider.get_gas_price().await?)
            .send()
            .await?;
        let tx_hash = *pending.tx_hash();
        println!(
            "   tx #{:<3} → {addr:?}  amt {:>12}  hash {tx_hash}",
            i,
            format_units(amt, 18u8)?
        );

        match timeout(Duration::from_secs(timeout_s), async {
            loop {
                match provider.get_transaction_receipt(tx_hash).await {
                    Ok(Some(rcpt)) => break Ok(rcpt),
                    Ok(None) => sleep(Duration::from_millis(150)).await,
                    Err(e) => break Err(e),
                }
            }
        })
        .await
        {
            Ok(Ok(rcpt)) if rcpt.status() => {
                if let Some(block) = rcpt.block_number {
                    println!("      ✅ tx {tx_hash} success (block {block})");
                } else {
                    println!("      ✅ tx {tx_hash} success");
                }
            }
            Ok(Ok(_)) => {
                println!("      ⚠️ tx {tx_hash} reverted");
            }
            Ok(Err(e)) => {
                println!("      ⚠️ tx {tx_hash} error {e}");
            }
            Err(_) => {
                println!("      ⏳ tx {tx_hash} timed-out after {timeout_s}s");
            }
        }
    }

    println!("   ✅ distribution phase finished\n");
    Ok(())
}
