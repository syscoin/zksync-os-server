use super::{settlement_provider_for_protocol, validate_persisted_direct_frontier};
use alloy::network::EthereumWallet;
use alloy::primitives::{Address, B256, Bytes, U256};
use alloy::providers::ProviderBuilder;
use alloy::rpc::types::Block;
use alloy::sol_types::{SolCall, SolValue};
use axum::{Json, Router, routing::post};
use reth_tasks::Runtime;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use zksync_os_contract_interface::l1_discovery::L1State;
use zksync_os_contract_interface::{IBridgehub, IZKChain, ZkChain};
use zksync_os_l1_watcher::{
    CommittedBatchProvider, L1FinalizedExecuteWatcher, L1PersistBatchWatcher, L1WatcherConfig,
};
use zksync_os_provider::NodeProvider;
use zksync_os_storage::{db::ExecutedBatchStorage, in_memory::Finality};
use zksync_os_storage_api::{FinalityStatus, PersistedBatch, ReadBatch, ReadFinality, WriteBatch};

const EDGE: u64 = 6567;
const LATEST: u64 = 12;

#[derive(Default)]
struct Settlement {
    parent_chain: AtomicU64,
    latest: AtomicU64,
    executed: AtomicU64,
    persisted_hash: Mutex<B256>,
    minor: AtomicU64,
    scheme: AtomicU64,
    certificate: AtomicU64,
    tag_requests: AtomicU64,
    scans: Mutex<Vec<(Value, Value)>>,
    state_reads: Mutex<Vec<Value>>,
}

async fn wait_until(mut ready: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !ready() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn direct_startup_rpc_and_durable_history_follow_only_the_certified_head() {
    let network = Arc::new(Settlement::default());
    network.latest.store(LATEST, Ordering::SeqCst);
    network.parent_chain.store(31337, Ordering::SeqCst);
    let seen = network.clone();
    let genesis = zksync_os_contract_interface::models::StoredBatchInfo {
        batch_number: 0,
        state_commitment: B256::ZERO,
        number_of_layer1_txs: 0,
        priority_operations_hash: B256::ZERO,
        dependency_roots_rolling_hash: B256::ZERO,
        l2_to_l1_logs_root_hash: B256::ZERO,
        commitment: B256::ZERO,
        last_block_timestamp: None,
    };
    let genesis_hash = genesis.hash();
    let address = Address::repeat_byte(23);
    let rpc = move |Json(req): Json<Value>| {
        let seen = seen.clone();
        async move {
            let params = &req["params"];
            let id = &req["id"];
            let error = || {
                Json(
                    json!({"jsonrpc":"2.0", "id":id, "error":{"code":-32000,"message":"unavailable"}}),
                )
            };
            let value = match req["method"].as_str().unwrap() {
                "eth_chainId" => json!(format!("0x{:x}", seen.parent_chain.load(Ordering::SeqCst))),
                "eth_blockNumber" => json!(format!("0x{:x}", seen.latest.load(Ordering::SeqCst))),
                "eth_getBlockByNumber" => {
                    let number = match params[0].as_str() {
                        Some("latest") => seen.latest.load(Ordering::SeqCst),
                        Some("finalized") => {
                            seen.tag_requests.fetch_add(1, Ordering::SeqCst);
                            let n = seen.certificate.load(Ordering::SeqCst);
                            if n == 0 {
                                return error();
                            }
                            n
                        }
                        _ => return error(),
                    };
                    let mut b: Block = Block::default();
                    b.header.inner.number = number;
                    b.header.hash = B256::repeat_byte(number as u8);
                    json!(b)
                }
                "eth_getCode" => {
                    if params[1].is_object() {
                        seen.state_reads.lock().unwrap().push(params[1].clone());
                    }
                    json!("0x01")
                }
                "eth_call" => {
                    let input: Bytes = serde_json::from_value(params[0]["input"].clone()).unwrap();
                    let selector = &input[..4];
                    if selector == IZKChain::getTotalBatchesExecutedCall::SELECTOR
                        && params[1].is_object()
                    {
                        seen.state_reads.lock().unwrap().push(params[1].clone());
                    }
                    if selector == IBridgehub::getAllZKChainChainIDsCall::SELECTOR {
                        json!(Bytes::from(vec![U256::from(EDGE)].abi_encode()))
                    } else if selector == IBridgehub::getZKChainCall::SELECTOR {
                        json!(address.into_word())
                    } else if selector == IZKChain::storedBatchHashCall::SELECTOR {
                        if params[1].is_object() {
                            json!(*seen.persisted_hash.lock().unwrap())
                        } else {
                            json!(genesis_hash)
                        }
                    } else if selector == IZKChain::getTotalBatchesExecutedCall::SELECTOR {
                        json!(B256::from(
                            U256::from(seen.executed.load(Ordering::SeqCst)).to_be_bytes::<32>()
                        ))
                    } else if selector == IZKChain::getProtocolVersionCall::SELECTOR {
                        json!(B256::from(
                            U256::from(seen.minor.load(Ordering::SeqCst) << 32).to_be_bytes::<32>()
                        ))
                    } else if selector == IZKChain::getDAValidatorPairCall::SELECTOR {
                        json!(Bytes::from(
                            (address, U256::from(seen.scheme.load(Ordering::SeqCst))).abi_encode()
                        ))
                    } else {
                        json!(B256::ZERO)
                    }
                }
                "eth_getLogs" => {
                    seen.scans
                        .lock()
                        .unwrap()
                        .push((params[0]["topics"].clone(), params[0]["toBlock"].clone()));
                    json!([])
                }
                _ => return error(),
            };
            Json(json!({"jsonrpc":"2.0","id":id,"result":value}))
        }
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let rpc = tokio::spawn(async {
        axum::serve(listener, Router::new().route("/", post(rpc)))
            .await
            .unwrap()
    });
    let provider = ProviderBuilder::new()
        .disable_recommended_fillers()
        .wallet(EthereumWallet::default())
        .connect_http(url.parse().unwrap());
    let poll = Duration::from_millis(10);
    let provider = NodeProvider::new_with_features(provider, poll, poll, 4)
        .await
        .unwrap();
    assert!(!provider.capabilities().finalized_tag);
    let chain = ZkChain::new(address, provider);
    network.minor.store(32, Ordering::SeqCst);
    let legacy = settlement_provider_for_protocol(&chain, false)
        .await
        .unwrap();
    assert!(!legacy.requires_finalized_tag());
    network.minor.store(33, Ordering::SeqCst);
    network.scheme.store(4, Ordering::SeqCst);
    assert!(
        !settlement_provider_for_protocol(&chain, false)
            .await
            .unwrap()
            .requires_finalized_tag()
    );
    assert!(
        settlement_provider_for_protocol(&chain, true)
            .await
            .unwrap()
            .requires_finalized_tag()
    );
    for parent in [57, 5700] {
        network.parent_chain.store(parent, Ordering::SeqCst);
        network.scheme.store(4, Ordering::SeqCst);
        assert!(
            settlement_provider_for_protocol(&chain, false)
                .await
                .unwrap()
                .requires_finalized_tag()
        );
    }
    network.parent_chain.store(31337, Ordering::SeqCst);
    network.scheme.store(0, Ordering::SeqCst);
    assert!(
        settlement_provider_for_protocol(&chain, false)
            .await
            .unwrap()
            .requires_finalized_tag()
    );
    network.scheme.store(5, Ordering::SeqCst);
    let direct = settlement_provider_for_protocol(&chain, false)
        .await
        .unwrap();

    let startup = tokio::spawn(L1State::fetch(direct, address, EDGE));
    wait_until(|| network.tag_requests.load(Ordering::SeqCst) >= 3).await;
    assert!(!startup.is_finished());
    network.latest.store(LATEST + 2, Ordering::SeqCst);
    network.certificate.store(5, Ordering::SeqCst);
    let state = tokio::time::timeout(Duration::from_secs(5), startup)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(state.finalized_l1_block_number, 5);
    assert_eq!(state.l1_block_number, LATEST + 2);
    let anchor = json!({"blockHash":B256::repeat_byte(5),"requireCanonical":true});
    assert_eq!(
        *network.state_reads.lock().unwrap(),
        [anchor.clone(), anchor]
    );

    let runtime = Runtime::test();
    let commits = CommittedBatchProvider::new(&runtime, &state, 100, async || genesis.clone())
        .await
        .unwrap();
    let frontier = Finality::new(FinalityStatus {
        last_committed_block: 0,
        last_committed_batch: 0,
        last_executed_block: 0,
        last_executed_batch: 0,
        last_finalized_executed_block: 0,
        last_finalized_executed_batch: 0,
    });
    let temp = tempfile::tempdir().unwrap();
    let batches = ExecutedBatchStorage::new(temp.path());
    let config = L1WatcherConfig {
        confirmations: 0,
        max_blocks_to_process: 100,
        poll_interval: poll,
        finalized_poll_interval: poll,
        logs_cache_capacity: 4,
    };
    network.certificate.store(0, Ordering::SeqCst);
    let before = network.tag_requests.load(Ordering::SeqCst);
    let execute = L1FinalizedExecuteWatcher::create_finalized_watcher(
        config.clone(),
        state.diamond_proxy_l1.clone(),
        commits,
        frontier.clone(),
    )
    .await
    .unwrap();
    let persist = L1PersistBatchWatcher::create_watcher(
        config,
        state.diamond_proxy_l1.clone(),
        batches.clone(),
    );
    let execute = tokio::spawn(execute.run(()));
    let persist = tokio::spawn(persist.run(()));
    wait_until(|| network.tag_requests.load(Ordering::SeqCst) >= before + 5).await;
    assert!(network.scans.lock().unwrap().is_empty());
    assert_eq!(
        frontier.get_finality_status().last_finalized_executed_block,
        0
    );
    assert_eq!(batches.latest_batch(), 0);
    for number in [7, 9] {
        network.certificate.store(number, Ordering::SeqCst);
        let expected = json!(format!("0x{number:x}"));
        wait_until(|| {
            network
                .scans
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, to)| *to == expected)
                .count()
                >= 2
        })
        .await;
        let scans = network.scans.lock().unwrap();
        let at_head: Vec<_> = scans.iter().filter(|(_, to)| *to == expected).collect();
        assert_eq!(at_head.len(), 2);
        assert_ne!(
            at_head[0].0, at_head[1].0,
            "both execute and persist must poll"
        );
        assert!(
            scans
                .iter()
                .all(|(_, to)| *to == json!("0x7") || *to == json!("0x9"))
        );
    }
    execute.abort();
    persist.abort();
    let mut batch_info = genesis;
    batch_info.batch_number = 1;
    let hash = batch_info.hash();
    batches.write(PersistedBatch {
        committed_batch: zksync_os_batch_types::DiscoveredCommittedBatch {
            batch_info,
            block_range: 1..=3,
        },
        execute_sl_block_number: Some(7),
    });
    assert!(
        validate_persisted_direct_frontier(&state.diamond_proxy_l1, &batches)
            .await
            .unwrap_err()
            .to_string()
            .contains("ahead of finalized batch")
    );
    network.executed.store(1, Ordering::SeqCst);
    assert!(
        validate_persisted_direct_frontier(&state.diamond_proxy_l1, &batches)
            .await
            .unwrap_err()
            .to_string()
            .contains("differs from the canonical commitment")
    );
    *network.persisted_hash.lock().unwrap() = hash;
    validate_persisted_direct_frontier(&state.diamond_proxy_l1, &batches)
        .await
        .unwrap();
    rpc.abort();
}
