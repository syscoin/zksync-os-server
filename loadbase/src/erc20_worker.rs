//! ERC‑20 worker; now submits **batches of 10 signed txs** via JSON‑RPC.
//! Adds gas‑price (legacy) so nodes don’t reject with “feeCap 0 below chain minimum”.

use crate::{erc20::SimpleERC20, metrics::Metrics};
use alloy::{
    consensus::{SignableTransaction, TxLegacy},
    eips::eip2718::Encodable2718,
    network::TxSigner,
    primitives::{Address, Bytes, B256, U256},
    providers::{DynProvider, Provider},
    signers::local::PrivateKeySigner,
    sol_types::SolCall,
};
use hex::encode as hex_encode;
use parking_lot::RwLock;
use rand::{rngs::StdRng, seq::SliceRandom};
use rand_distr::{Distribution, Normal};
use reqwest::Client;
use serde_json::{json, Value};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::sync::Semaphore;

const JITTER_SIGMA: f64 = 0.20;
const BATCH_SIZE: usize = 10;

struct PendingTx {
    raw: Bytes,
    permit: tokio::sync::OwnedSemaphorePermit,
    sent_at: Instant,
}

pub struct WorkerConfig {
    pub gas_limit: u64,
    pub mean_amt: U256,
    pub token_addr: Address,
    pub dest_random: bool,
    pub rpc_url: String,
    pub all_addrs: Vec<Address>,
    pub rng: Arc<RwLock<StdRng>>,
}

fn jitter_amount(mean: U256, rng: &RwLock<StdRng>) -> U256 {
    let delta = {
        let mut g = rng.write();
        Normal::new(0.0, JITTER_SIGMA).unwrap().sample(&mut *g)
    };
    if delta == 0.0 {
        return mean;
    }
    let d = U256::from((mean.to::<u128>() as f64 * delta.abs()) as u128);
    if delta.is_sign_positive() {
        mean + d
    } else {
        mean - d
    }
}

fn choose_dest(
    dest_random: bool,
    all_addrs: &[Address],
    self_addr: Address,
    rng: &RwLock<StdRng>,
) -> Address {
    if dest_random {
        return Address::from(rand::random::<[u8; 20]>());
    }
    loop {
        let cand = {
            let mut g = rng.write();
            *all_addrs.choose(&mut *g).unwrap()
        };
        if cand != self_addr {
            return cand;
        }
    }
}

async fn build_batch(
    signer: &PrivateKeySigner,
    sem: &Arc<Semaphore>,
    nonce: &mut u64,
    gas_price: u128,
    cfg: &WorkerConfig,
) -> Vec<PendingTx> {
    let mut batch = Vec::new();

    for _ in 0..BATCH_SIZE {
        let permit = match sem.clone().try_acquire_owned() {
            Ok(p) => p,
            Err(_) => break, // in‑flight limit
        };

        let dest = choose_dest(cfg.dest_random, &cfg.all_addrs, signer.address(), &cfg.rng);
        let amt = jitter_amount(cfg.mean_amt, &cfg.rng);

        let mut tx = TxLegacy {
            chain_id: signer.chain_id(),
            gas_price,
            nonce: *nonce,
            gas_limit: cfg.gas_limit,
            to: cfg.token_addr.into(),
            input: SimpleERC20::transferCall {
                _to: dest,
                _value: amt,
            }
            .abi_encode()
            .into(),
            ..Default::default()
        };
        let sig = signer.sign_transaction(&mut tx).await.expect("sign");
        let raw = tx.into_signed(sig).encoded_2718().into();
        *nonce += 1;

        batch.push(PendingTx {
            raw,
            permit,
            sent_at: Instant::now(),
        });
    }

    batch
}

fn spawn_receipt_waiter(
    tx_hash: B256,
    permit: tokio::sync::OwnedSemaphorePermit,
    provider: DynProvider,
    metrics: Metrics,
) {
    const RECEIPT_TIMEOUT: Duration = Duration::from_secs(5);

    tokio::spawn(async move {
        let t_inc = Instant::now();
        loop {
            if t_inc.elapsed() >= RECEIPT_TIMEOUT {
                panic!(
                    "tx {tx_hash:?} unconfirmed for {}s - node dropped it",
                    RECEIPT_TIMEOUT.as_secs()
                );
            }
            match provider.get_transaction_receipt(tx_hash).await {
                Ok(Some(_)) => {
                    metrics.record_included(t_inc.elapsed().as_millis() as u64);
                    break;
                }
                Ok(None) => tokio::time::sleep(Duration::from_millis(100)).await,
                Err(e) => {
                    eprintln!("receipt poll error for {tx_hash:?}: {e}");
                    break;
                }
            }
        }
        drop(permit); // free slot
    });
}

fn process_replies(
    batch: Vec<PendingTx>,
    replies: Vec<Value>,
    provider: &DynProvider,
    metrics: &Metrics,
) {
    for (tx, reply) in batch.into_iter().zip(replies) {
        let sub_ms = tx.sent_at.elapsed().as_millis() as u64;

        if let Some(tx_hash_str) = reply.get("result").and_then(|v| v.as_str()) {
            let tx_hash: B256 = tx_hash_str.parse().unwrap_or_default();
            metrics.record_submitted(sub_ms);
            spawn_receipt_waiter(tx_hash, tx.permit, provider.clone(), metrics.clone());
        } else {
            if let Some(err) = reply.get("error") {
                eprintln!("❗ tx error {err}");
            }
            // tx.permit dropped here, freeing the slot
        }
    }
}

async fn send_rpc_batch(http: &Client, url: &str, batch: &[PendingTx]) -> Option<Vec<Value>> {
    let payload: Vec<_> = batch
        .iter()
        .enumerate()
        .map(|(i, tx)| {
            json!({
                "jsonrpc": "2.0",
                "id":      i,
                "method":  "eth_sendRawTransaction",
                "params":  [format!("0x{}", hex_encode(&tx.raw))]
            })
        })
        .collect();

    let resp = http
        .post(url)
        .json(&payload)
        .send()
        .await
        .inspect_err(|e| eprintln!("❗ batch send error {e}"))
        .ok()?;

    resp.json::<Vec<Value>>()
        .await
        .inspect_err(|e| eprintln!("❗ bad JSON reply {e}"))
        .ok()
}

async fn run_wallet(
    wallet: PrivateKeySigner,
    provider: DynProvider,
    sem: Arc<Semaphore>,
    metrics: Metrics,
    running: Arc<AtomicBool>,
    http: Arc<Client>,
    cfg: Arc<WorkerConfig>,
) {
    let mut nonce = provider
        .get_transaction_count(wallet.address())
        .pending()
        .await
        .expect("nonce");
    println!("erc20 wallet {} start‑nonce {nonce}", wallet.address());

    while running.load(Ordering::Relaxed) {
        let gas_price = match provider.get_gas_price().await {
            Ok(p) => p,
            Err(e) => {
                eprintln!("❗ gas‑price fetch error {e} – using 3 gwei");
                3_000_000_000u128 // 3 gwei fallback
            }
        };

        let batch = build_batch(&wallet, &sem, &mut nonce, gas_price, &cfg).await;

        if batch.is_empty() {
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        }

        let Some(replies) = send_rpc_batch(&http, &cfg.rpc_url, &batch).await else {
            continue;
        };

        process_replies(batch, replies, &provider, &metrics);
    }
}

pub fn spawn_erc20_workers(
    provider: DynProvider,
    wallets: Vec<PrivateKeySigner>,
    metrics: Metrics,
    running: Arc<AtomicBool>,
    max_in_flight: u32,
    cfg: WorkerConfig,
) -> Vec<tokio::task::JoinHandle<()>> {
    let cfg = Arc::new(cfg);
    let http = Arc::new(Client::new());
    let sem = Arc::new(Semaphore::new(max_in_flight as usize));

    wallets
        .into_iter()
        .map(|wallet| {
            tokio::spawn(run_wallet(
                wallet,
                provider.clone(),
                sem.clone(),
                metrics.clone(),
                running.clone(),
                http.clone(),
                cfg.clone(),
            ))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::address;
    use rand::SeedableRng;

    #[tokio::test]
    async fn wallet_derivation_and_legacy_erc20_match_ethers() {
        let wallets = crate::wallets::derive(
            "test test test test test test test test test test test junk",
            2,
            5757,
        )
        .unwrap();
        assert_eq!(
            wallets[0].address(),
            address!("f39fd6e51aad88f6f4ce6ab8827279cfffb92266")
        );
        assert_eq!(
            wallets[1].address(),
            address!("70997970c51812dc3a010c7d01b50e0d17dc79c8")
        );
        let mut nonce = 5;
        let cfg = WorkerConfig {
            gas_limit: 120_000,
            mean_amt: U256::ONE,
            token_addr: Address::with_last_byte(7),
            dest_random: false,
            rpc_url: String::new(),
            all_addrs: vec![wallets[1].address()],
            rng: Arc::new(RwLock::new(StdRng::seed_from_u64(15))),
        };
        let sem = Arc::new(Semaphore::new(1));
        let batch = build_batch(&wallets[0], &sem, &mut nonce, 3, &cfg).await;
        assert_eq!(batch.len(), 1);
        assert_eq!(nonce, 6);
        // Captured with the previous Ethers worker for the same mnemonic, nonce and fees.
        assert_eq!(hex_encode(&batch[0].raw), "f8a705038301d4c094000000000000000000000000000000000000000780b844a9059cbb00000000000000000000000070997970c51812dc3a010c7d01b50e0d17dc79c80000000000000000000000000000000000000000000000000000000000000001822d1ea0adcfb9daa394e1c0e04bd6c284626fdd1d9f42df380526143ba5bbbaa340c91ea02385a5d2cf061f017947b540dbe51944c21286f0ae30b38f3450b7c03c8afa71");
    }
}
