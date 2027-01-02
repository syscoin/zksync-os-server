use super::{
    open_batch_history, settlement_provider_for_protocol, validate_persisted_direct_frontier,
};
use alloy::network::EthereumWallet;
use alloy::primitives::{Address, B256, Bytes, U256};
use alloy::providers::ProviderBuilder;
use alloy::rpc::types::{Block, Filter, Log};
use alloy::sol_types::{SolCall, SolEvent, SolValue};
use axum::{Json, Router, routing::post};
use reth_tasks::Runtime;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use zksync_os_contract_interface::l1_discovery::L1State;
use zksync_os_contract_interface::{IBridgehub, IExecutor, IZKChain, ZkChain};
use zksync_os_l1_watcher::{
    CommittedBatchProvider, L1FinalizedExecuteWatcher, L1PersistBatchWatcher, L1WatcherConfig,
};
use zksync_os_provider::NodeProvider;
use zksync_os_storage::in_memory::Finality;
use zksync_os_storage_api::{FinalityStatus, PersistedBatch, ReadBatch, ReadFinality, WriteBatch};

const EDGE: u64 = 6567;
const LATEST: u64 = 12;

#[derive(Default)]
struct Settlement {
    parent_chain: AtomicU64,
    latest: AtomicU64,
    executed: AtomicU64,
    commit_history: Mutex<Vec<(u64, u64)>>,
    legacy_numeric_only: AtomicBool,
    change_anchor_on_tx_read: AtomicBool,
    extend_tip_on_tx_read: AtomicU64,
    persisted_hash: Mutex<B256>,
    minor: AtomicU64,
    anchored_version_reads: AtomicU64,
    scheme: AtomicU64,
    certificate: AtomicU64,
    conflicting_height: AtomicU64,
    tag_requests: AtomicU64,
    scans: Mutex<Vec<(Value, Value)>>,
    state_reads: Mutex<Vec<Value>>,
    logs: Mutex<Vec<Log>>,
    transaction: Mutex<Value>,
}

fn log_at<E: SolEvent>(address: Address, height: u64, event: E) -> Log {
    Log {
        inner: alloy::primitives::Log {
            address,
            data: event.encode_log_data(),
        },
        block_number: Some(height),
        block_hash: Some(B256::repeat_byte(height as u8)),
        transaction_hash: Some(B256::repeat_byte(height as u8)),
        transaction_index: Some(0),
        log_index: Some(match E::SIGNATURE_HASH {
            IExecutor::BlockCommit::SIGNATURE_HASH => 1,
            IExecutor::ReportCommittedBatchProtocolVersion::SIGNATURE_HASH => 2,
            _ => 0,
        }),
        ..Default::default()
    }
}

fn executed_fixture(network: &Settlement, address: Address) -> B256 {
    use zksync_os_batch_types::PendingBatchInfo;
    use zksync_os_contract_interface::calldata::encode_commit_batch_data;
    let previous =
        serde_json::from_str(include_str!("../examples/fixtures/registered_batch0.json")).unwrap();
    let pending: PendingBatchInfo =
        serde_json::from_str(include_str!("../examples/fixtures/registered_batch1.json")).unwrap();
    let data = encode_commit_batch_data(&previous, pending.commit_info.clone(), 33);
    let input = IExecutor::commitBatchesSharedBridgeCall::new((
        address,
        U256::from(1),
        U256::from(1),
        data.into(),
    ))
    .abi_encode();
    let protocol = IExecutor::ReportCommittedBatchProtocolVersion {
        batchNumber: pending.batch_number,
        protocolVersion: pending.protocol_version.packed().unwrap(),
        upgradeTxHash: pending.upgrade_tx_hash.unwrap_or_default(),
    };
    let batch = pending.into_stored(previous.state_commitment);
    *network.transaction.lock().unwrap() = json!({
        "hash": B256::repeat_byte(10), "from":address, "to":address, "type":"0x0","nonce":"0x0",
        "gasPrice":"0x1","gas":"0x100000","value":"0x0","v":"0x1b","r":"0x1","s":"0x1",
        "input":Bytes::from(input),"blockNumber":"0xa","blockHash":B256::repeat_byte(10),"transactionIndex":"0x0"
    });
    *network.logs.lock().unwrap() = vec![
        log_at(
            address,
            8,
            IExecutor::ReportCommittedBatchRangeZKsyncOS {
                batchNumber: 1,
                firstBlockNumber: 1,
                lastBlockNumber: 50,
            },
        ),
        log_at(
            address,
            10,
            IExecutor::ReportCommittedBatchRangeZKsyncOS {
                batchNumber: 1,
                firstBlockNumber: 1,
                lastBlockNumber: 1,
            },
        ),
        log_at(
            address,
            10,
            IExecutor::BlockCommit {
                batchNumber: U256::from(1),
                batchHash: batch.state_commitment,
                commitment: batch.commitment,
            },
        ),
        log_at(address, 10, protocol),
        log_at(
            address,
            11,
            IExecutor::BlockExecution {
                batchNumber: U256::from(1),
                batchHash: batch.state_commitment,
                commitment: batch.commitment,
            },
        ),
    ];
    batch.hash()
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
                        Some(tag) if tag.starts_with("0x") => {
                            u64::from_str_radix(&tag[2..], 16).unwrap()
                        }
                        _ => return error(),
                    };
                    let mut b: Block = Block::default();
                    b.header.inner.number = number;
                    b.header.inner.parent_hash = B256::repeat_byte(number.saturating_sub(1) as u8);
                    b.header.hash = B256::repeat_byte(number as u8);
                    if params[0] != "finalized"
                        && number != 0
                        && seen.conflicting_height.load(Ordering::SeqCst) == number
                    {
                        b.header.hash = B256::repeat_byte(250);
                    }
                    json!(b)
                }
                "eth_getCode" => {
                    if params[1].is_object() {
                        seen.state_reads.lock().unwrap().push(params[1].clone());
                    }
                    json!("0x01")
                }
                "eth_call" => {
                    if params[1].is_object() && seen.legacy_numeric_only.load(Ordering::SeqCst) {
                        return error();
                    }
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
                        if params[1].is_object() || !seen.commit_history.lock().unwrap().is_empty()
                        {
                            json!(*seen.persisted_hash.lock().unwrap())
                        } else {
                            json!(genesis_hash)
                        }
                    } else if selector == IZKChain::getTotalBatchesExecutedCall::SELECTOR
                        || selector == IZKChain::getTotalBatchesCommittedCall::SELECTOR
                    {
                        let height = if let Some(hash) = params[1].get("blockHash") {
                            serde_json::from_value::<B256>(hash.clone()).unwrap()[0] as u64
                        } else {
                            params[1]
                                .as_str()
                                .and_then(|tag| tag.strip_prefix("0x"))
                                .and_then(|number| u64::from_str_radix(number, 16).ok())
                                .unwrap_or(u64::MAX)
                        };
                        let count = if selector == IZKChain::getTotalBatchesCommittedCall::SELECTOR
                        {
                            seen.commit_history
                                .lock()
                                .unwrap()
                                .iter()
                                .rev()
                                .find(|(h, _)| *h <= height)
                                .map_or(0, |(_, c)| *c)
                        } else if height < 11 {
                            0
                        } else {
                            seen.executed.load(Ordering::SeqCst)
                        };
                        json!(B256::from(U256::from(count).to_be_bytes::<32>()))
                    } else if selector == IZKChain::getProtocolVersionCall::SELECTOR {
                        if params[1].is_object() {
                            seen.anchored_version_reads.fetch_add(1, Ordering::SeqCst);
                        }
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
                    let filter: Filter = serde_json::from_value(params[0].clone()).unwrap();
                    json!(
                        seen.logs
                            .lock()
                            .unwrap()
                            .iter()
                            .filter(|log| filter.rpc_matches(log))
                            .collect::<Vec<_>>()
                    )
                }
                "eth_getTransactionByHash" => {
                    if seen.change_anchor_on_tx_read.swap(false, Ordering::SeqCst) {
                        seen.conflicting_height
                            .store(seen.latest.load(Ordering::SeqCst), Ordering::SeqCst);
                    }
                    let extension = seen.extend_tip_on_tx_read.swap(0, Ordering::SeqCst);
                    if extension != 0 {
                        seen.latest.store(extension, Ordering::SeqCst);
                    }
                    let mut transaction = seen.transaction.lock().unwrap().clone();
                    if params[0] == json!(B256::repeat_byte(8)) {
                        transaction["hash"] = params[0].clone();
                        transaction["blockNumber"] = json!("0x8");
                        transaction["blockHash"] = json!(B256::repeat_byte(8));
                    }
                    transaction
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
        for minor in [32, 33, 34] {
            network.minor.store(minor, Ordering::SeqCst);
            assert!(
                settlement_provider_for_protocol(&chain, false)
                    .await
                    .unwrap()
                    .requires_finalized_tag()
            );
        }
    }
    network.parent_chain.store(31337, Ordering::SeqCst);
    network.minor.store(33, Ordering::SeqCst);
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

    let startup = tokio::spawn(L1State::fetch(direct.clone(), address, EDGE));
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
    assert!(!super::has_certified_history(temp.path()).unwrap());
    std::fs::create_dir(temp.path().join("batch-certified-v1")).unwrap();
    assert!(super::has_certified_history(temp.path()).unwrap());
    let legacy_history = open_batch_history(temp.path(), &legacy);
    let mut older = genesis.clone();
    older.batch_number = 1;
    legacy_history.write(PersistedBatch {
        committed_batch: zksync_os_batch_types::DiscoveredCommittedBatch {
            batch_info: older,
            block_range: 1..=50,
        },
        execute_sl_block_number: Some(99),
        execute_sl_block_hash: None,
    });
    let batches = open_batch_history(temp.path(), &direct);
    assert_eq!(batches.latest_batch(), 0);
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
        Arc::new(batches.clone()),
    )
    .await
    .unwrap();
    let persist = L1PersistBatchWatcher::create_watcher(
        config.clone(),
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
    let hash = executed_fixture(&network, address);
    *network.persisted_hash.lock().unwrap() = hash;
    network.executed.store(1, Ordering::SeqCst);
    network.certificate.store(11, Ordering::SeqCst);
    wait_until(|| {
        frontier.get_finality_status().last_finalized_executed_block == 1
            && batches.latest_batch() == 1
    })
    .await;
    let batch = batches.get_batch_by_number(1).unwrap().unwrap();
    assert_eq!(batch.block_range, 1..=1);
    assert_eq!(batch.execute_sl_block_number, Some(11));
    assert_eq!(batch.execute_sl_block_hash, Some(B256::repeat_byte(11)));
    assert_eq!(batch.hash(), hash);
    assert_eq!(
        legacy_history
            .get_batch_by_number(1)
            .unwrap()
            .unwrap()
            .execute_sl_block_number,
        Some(99)
    );
    let before_upgrade = ZkChain::new(address, legacy);
    let result =
        zksync_os_l1_watcher::util::reported_executed_batch(&before_upgrade, 1, 11, 11.into(), 2)
            .await
            .unwrap_err();
    assert!(
        result
            .to_string()
            .contains("requires certified settlement finality")
    );
    execute.abort();
    persist.abort();
    let chain = &state.diamond_proxy_l1;
    let tip = (11, B256::repeat_byte(11));
    let missing =
        zksync_os_l1_watcher::util::check_certified_execution_scan(chain, 10, 11, tip, &[])
            .await
            .unwrap_err();
    assert!(missing.to_string().contains("certified batch count"));
    network.conflicting_height.store(10, Ordering::SeqCst);
    let logs: Vec<_> = network
        .logs
        .lock()
        .unwrap()
        .iter()
        .filter(|log| log.block_number >= Some(10))
        .cloned()
        .collect();
    let wrong =
        zksync_os_l1_watcher::util::check_certified_execution_scan(chain, 10, 11, tip, &logs)
            .await
            .unwrap_err();
    assert!(wrong.to_string().contains("disagrees with certified scan"));
    network.conflicting_height.store(0, Ordering::SeqCst);
    let mut reversed = logs.clone();
    reversed.swap(0, 1);
    let wrong_order =
        zksync_os_l1_watcher::util::check_certified_execution_scan(chain, 10, 11, tip, &reversed)
            .await
            .unwrap_err();
    assert!(wrong_order.to_string().contains("log position"));
    let mut late_log = logs.last().unwrap().clone();
    late_log.block_number = Some(12);
    late_log.block_hash = Some(B256::repeat_byte(12));
    let late = zksync_os_l1_watcher::util::check_certified_execution_scan(
        chain,
        10,
        12,
        (12, B256::repeat_byte(12)),
        &[late_log],
    )
    .await
    .unwrap_err();
    assert!(
        late.to_string()
            .contains("do not match their reported block")
    );
    network.conflicting_height.store(11, Ordering::SeqCst);
    assert!(
        validate_persisted_direct_frontier(chain, &batches)
            .await
            .unwrap_err()
            .to_string()
            .contains("noncanonical execution anchor")
    );
    network.conflicting_height.store(0, Ordering::SeqCst);
    let mut later = batch.clone();
    later.execute_sl_block_number = Some(12);
    later.execute_sl_block_hash = Some(B256::repeat_byte(12));
    batches.write(later);
    network.certificate.store(12, Ordering::SeqCst);
    assert!(
        validate_persisted_direct_frontier(chain, &batches)
            .await
            .unwrap_err()
            .to_string()
            .contains("did not execute at its recorded height")
    );
    batches.write(batch);
    network.executed.store(0, Ordering::SeqCst);
    assert!(
        validate_persisted_direct_frontier(&state.diamond_proxy_l1, &batches)
            .await
            .unwrap_err()
            .to_string()
            .contains("ahead of finalized batch")
    );
    network.executed.store(1, Ordering::SeqCst);
    *network.persisted_hash.lock().unwrap() = B256::ZERO;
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
    *network.logs.lock().unwrap() = vec![logs.last().unwrap().clone()];
    let history_dir = tempfile::tempdir().unwrap();
    let history = open_batch_history(history_dir.path(), &direct);
    let reads = network.anchored_version_reads.load(Ordering::SeqCst);
    network.minor.store(29, Ordering::SeqCst);
    let old = tokio::spawn(
        L1PersistBatchWatcher::create_watcher(config.clone(), chain.clone(), history.clone())
            .run(()),
    );
    wait_until(|| network.anchored_version_reads.load(Ordering::SeqCst) > reads).await;
    assert!(!old.is_finished());
    assert_eq!(history.latest_batch(), 0);
    old.abort();
    let _ = old.await;
    network.minor.store(30, Ordering::SeqCst);
    let missing_report = tokio::spawn(
        L1PersistBatchWatcher::create_watcher(config.clone(), chain.clone(), history.clone())
            .run(()),
    );
    assert!(
        tokio::time::timeout(Duration::from_secs(5), missing_report)
            .await
            .unwrap()
            .unwrap_err()
            .is_panic()
    );
    assert_eq!(history.latest_batch(), 0);
    // The two transactions carry identical calldata and stored hashes; only the later
    // transaction remains live after the intervening rollback.
    *network.persisted_hash.lock().unwrap() = executed_fixture(&network, address);
    *network.commit_history.lock().unwrap() = vec![(8, 1), (9, 0), (10, 1)];
    {
        let mut events = network.logs.lock().unwrap();
        events.retain(|log| log.block_number != Some(8));
        let first: Vec<_> = events
            .iter()
            .filter(|log| log.block_number == Some(10))
            .cloned()
            .map(|mut log| {
                log.block_number = Some(8);
                log.block_hash = Some(B256::repeat_byte(8));
                log.transaction_hash = Some(B256::repeat_byte(8));
                log
            })
            .collect();
        events.extend(first);
        events.push(log_at(
            address,
            9,
            IExecutor::BlocksRevert {
                totalBatchesCommitted: U256::ZERO,
                totalBatchesVerified: U256::ZERO,
                totalBatchesExecuted: U256::ZERO,
            },
        ));
        events.reverse();
    }
    network.scans.lock().unwrap().clear();
    L1PersistBatchWatcher::create_watcher(config, chain.clone(), batches.clone())
        .resolve(())
        .await
        .unwrap();
    {
        let scans = network.scans.lock().unwrap();
        assert!(!scans.is_empty());
        assert!(scans.iter().all(|(_, to)| {
            u64::from_str_radix(to.as_str().unwrap().trim_start_matches("0x"), 16).unwrap() <= 11
        }));
    }
    let (found, tx) = zksync_os_l1_watcher::fetch_live_committed_batch(chain, 1, 2)
        .await
        .unwrap();
    assert_eq!(found.batch_info.hash(), hash);
    assert_eq!(tx, B256::repeat_byte(10));

    // Recovery must use this incarnation's upgrade hash, including after a re-commit.
    let protocol = {
        let mut logs = network.logs.lock().unwrap();
        let idx = logs
            .iter()
            .position(|log| {
                log.block_number == Some(10)
                    && log.topic0()
                        == Some(&IExecutor::ReportCommittedBatchProtocolVersion::SIGNATURE_HASH)
            })
            .unwrap();
        logs.remove(idx)
    };
    let missing = zksync_os_l1_watcher::fetch_live_committed_batch(chain, 1, 2)
        .await
        .unwrap_err();
    assert!(
        missing
            .to_string()
            .contains("missing ReportCommittedBatchProtocolVersion")
    );
    let mut mismatch = IExecutor::ReportCommittedBatchProtocolVersion::decode_log(&protocol.inner)
        .unwrap()
        .data;
    mismatch.upgradeTxHash = !mismatch.upgradeTxHash;
    network
        .logs
        .lock()
        .unwrap()
        .push(log_at(address, 10, mismatch));
    let wrong = zksync_os_l1_watcher::fetch_live_committed_batch(chain, 1, 2)
        .await
        .unwrap_err();
    assert!(
        wrong
            .to_string()
            .contains("config-bound commitment mismatch")
    );
    *network.logs.lock().unwrap().last_mut().unwrap() = protocol;
    network
        .change_anchor_on_tx_read
        .store(true, Ordering::SeqCst);
    assert!(
        zksync_os_l1_watcher::fetch_live_committed_batch(chain, 1, 2)
            .await
            .unwrap_err()
            .to_string()
            .contains("settlement anchor changed")
    );
    network.conflicting_height.store(0, Ordering::SeqCst);
    network.legacy_numeric_only.store(true, Ordering::SeqCst);
    assert_eq!(
        zksync_os_l1_watcher::fetch_live_committed_batch(&before_upgrade, 1, 2)
            .await
            .unwrap()
            .1,
        tx
    );
    network.legacy_numeric_only.store(false, Ordering::SeqCst);
    let prior_tip = network.latest.load(Ordering::SeqCst);
    network
        .extend_tip_on_tx_read
        .store(prior_tip + 1, Ordering::SeqCst);
    // A later native block with normal progress does not invalidate the commit.
    assert_eq!(
        zksync_os_l1_watcher::fetch_live_committed_batch(chain, 1, 2)
            .await
            .unwrap()
            .1,
        tx
    );
    network.logs.lock().unwrap().push(log_at(
        address,
        prior_tip + 2,
        IExecutor::BlocksRevert {
            totalBatchesCommitted: U256::ZERO,
            totalBatchesVerified: U256::ZERO,
            totalBatchesExecuted: U256::ZERO,
        },
    ));
    network
        .commit_history
        .lock()
        .unwrap()
        .extend([(prior_tip + 2, 0), (prior_tip + 3, 1)]);
    {
        let mut logs = network.logs.lock().unwrap();
        let replacement: Vec<_> = logs
            .iter()
            .filter(|log| log.block_number == Some(10))
            .cloned()
            .map(|mut log| {
                let at = prior_tip + 3;
                log.block_number = Some(at);
                log.block_hash = Some(B256::repeat_byte(at as u8));
                log.transaction_hash = Some(B256::repeat_byte(at as u8));
                log
            })
            .collect();
        logs.extend(replacement);
    }
    network
        .extend_tip_on_tx_read
        .store(prior_tip + 3, Ordering::SeqCst);
    // The original tip remains canonical and the stored hash and latest counter are unchanged.
    assert!(
        zksync_os_l1_watcher::fetch_live_committed_batch(chain, 1, 2)
            .await
            .unwrap_err()
            .to_string()
            .contains("was reverted after the commit snapshot")
    );
    // Repeat this scripted history through the startup sweep, including the delayed transaction read.
    network.latest.store(prior_tip + 1, Ordering::SeqCst);
    network
        .extend_tip_on_tx_read
        .store(prior_tip + 3, Ordering::SeqCst);
    let mut loaded = state.clone();
    loaded.last_committed_batch = 1;
    loaded.last_proved_batch = 1;
    loaded.last_executed_batch = 1;
    loaded.last_finalized_executed_batch = 1;
    assert!(
        CommittedBatchProvider::new(&runtime, &loaded, 2, async || genesis.clone())
            .await
            .unwrap_err()
            .to_string()
            .contains("was reverted after the commit snapshot")
    );
    network
        .commit_history
        .lock()
        .unwrap()
        .push((prior_tip + 3, 0));
    assert!(
        zksync_os_l1_watcher::fetch_live_committed_batch(chain, 1, 2)
            .await
            .unwrap_err()
            .chain()
            .any(|error| error.to_string().contains("not committed on L1"))
    );
    rpc.abort();
}
