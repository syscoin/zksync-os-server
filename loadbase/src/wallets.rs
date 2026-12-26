//! Wallet derivation and prefunding with consecutive nonces for the wallets that need funds.

use alloy::{
    primitives::{utils::format_units, Address, U256},
    providers::{DynProvider, Provider},
    rpc::types::TransactionRequest,
    signers::{
        local::{coins_bip39::English, MnemonicBuilder, PrivateKeySigner},
        Signer,
    },
};
use anyhow::{anyhow, Result};
use futures_util::future::join_all;
use std::time::Duration;

/// Derive `n` wallets from the mnemonic (m/44'/60'/0'/0/i).
pub fn derive(mnemonic: &str, n: u32, chain_id: u64) -> Result<Vec<PrivateKeySigner>> {
    let builder = MnemonicBuilder::<English>::default().phrase(mnemonic);
    (0..n)
        .map(|i| {
            Ok(builder
                .clone()
                .index(i)?
                .build()?
                .with_chain_id(Some(chain_id)))
        })
        .collect()
}

/// Prefund wallets concurrently while keeping consecutive nonces.
///
/// Performs an up‑front balance check on the rich account.
pub async fn prefund_varied(
    provider: &DynProvider,
    sender: Address,
    dests: &[Address],
    amounts: &[U256],
) -> Result<()> {
    assert_eq!(dests.len(), amounts.len(), "length mismatch");

    let gas_price = provider.get_gas_price().await.unwrap_or(3_000_000_000); // fallback 3 gwei
    const PREFUND_GAS: u64 = 210_000;
    let per_tx_gas = U256::from(PREFUND_GAS) * U256::from(gas_price);

    // ---------- compute how many txs we need & total ETH ----------
    let mut total_needed = U256::ZERO;
    let mut tx_count = 0u64;

    for (&addr, &target) in dests.iter().zip(amounts) {
        let bal = provider.get_balance(addr).await?;
        if bal < target {
            total_needed += target - bal;
            tx_count += 1;
        }
    }
    let overhead = per_tx_gas * U256::from(tx_count);

    // ---------- make sure rich account can cover it ---------------
    let rich_balance = provider.get_balance(sender).await?;

    if rich_balance < total_needed + overhead {
        return Err(anyhow!(
            "rich account {} balance {} ETH is insufficient.\n\
             Need ≈ {} ETH for transfers + {} ETH gas ({} tx * {PREFUND_GAS} * {} gwei)",
            sender,
            format_units(rich_balance, 18u8)?,
            format_units(total_needed, 18u8)?,
            format_units(overhead, 18u8)?,
            tx_count,
            gas_price / 1_000_000_000u128
        ));
    }

    // ---------- original prefund logic ----------------------------
    let mut next_nonce = provider.get_transaction_count(sender).pending().await?;

    println!("▶ ETH prefund (parallel) …");
    let mut pendings = Vec::new();

    for (idx, (&addr, &target)) in dests.iter().zip(amounts).enumerate() {
        let bal_before = provider.get_balance(addr).await?;
        if bal_before >= target {
            println!(
                "   wallet #{:<4} {} ≥ target ({} ETH)",
                idx,
                addr,
                format_units(target, 18u8)?
            );
            continue; // no tx, nonce not consumed
        }

        let need = target - bal_before;
        let tx = TransactionRequest::default()
            .to(addr)
            .value(need)
            .from(sender)
            .gas_limit(PREFUND_GAS)
            .gas_price(gas_price)
            .nonce(next_nonce);

        println!(
            "   tx #{:<4} nonce {} → {addr:?} need {} wei  hash …",
            idx, next_nonce, need
        );

        let pending = provider.send_transaction(tx).await?;
        println!("      hash 0x{:x}", pending.tx_hash());

        pendings.push(pending);
        next_nonce += 1; // advance only when we send
    }

    // wait receipts in parallel
    for receipt in join_all(pendings.into_iter().map(|p| p.get_receipt())).await {
        anyhow::ensure!(receipt?.status(), "prefunding transaction reverted");
    }
    println!("   all prefund txs mined, verifying …");

    // bounded verification (≤20 s) so we never hang
    const MAX_WAIT: Duration = Duration::from_secs(20);
    let start = tokio::time::Instant::now();
    loop {
        let mut still_low = Vec::new();
        for (idx, (&addr, &target)) in dests.iter().zip(amounts).enumerate() {
            if provider.get_balance(addr).await? < target {
                still_low.push((idx, addr));
            }
        }
        if still_low.is_empty() || start.elapsed() >= MAX_WAIT {
            if still_low.is_empty() {
                println!("   ✅ ETH prefund finished\n");
            } else {
                println!("   ⚠️ still under‑funded after 20 s:");
                for (idx, a) in still_low {
                    println!("      wallet #{idx} {a:?}");
                }
            }
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    Ok(())
}
