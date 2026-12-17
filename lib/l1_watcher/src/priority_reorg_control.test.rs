// SYSCOIN: Exercise the production L1 subpool handoff without compiling the multivm node.
mod priority_pool {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../mempool/src/subpools/l1.rs"
    ));
}

#[derive(Clone)]
struct PausedPoolSink {
    pool: priority_pool::L1Subpool,
    reached: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

#[async_trait::async_trait]
impl EventSink<Arc<L1PriorityEnvelope>> for PausedPoolSink {
    async fn push(&mut self, item: Arc<L1PriorityEnvelope>) {
        self.reached.notify_one();
        self.release.notified().await;
        self.pool.insert(item).await;
    }
}

#[tokio::test]
async fn confirmed_postcheck_reorg_reaches_active_pool_before_next_anchor_check() {
    use alloy::network::EthereumWallet;
    use alloy::primitives::Address;
    use alloy::providers::ProviderBuilder;
    use alloy::sol_types::SolEvent;
    use alloy::transports::mock::Asserter;
    use futures::{FutureExt, StreamExt};

    let mock = Asserter::new();
    let provider = NodeProvider::new(
        ProviderBuilder::new()
            .disable_recommended_fillers()
            .wallet(EthereumWallet::default())
            .connect_mocked_client(mock.clone()),
    )
    .await
    .unwrap();
    let pool = priority_pool::L1Subpool::new(2);
    let mut active_producer = pool.best_transactions_stream().await;
    let reached = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let sink = PausedPoolSink {
        pool: pool.clone(),
        reached: reached.clone(),
        release: release.clone(),
    };
    let mut watcher = L1TxWatcher {
        next_l1_priority_id: 5,
        next_position: (9, 0),
        delivered_block_hash: Some(B256::repeat_byte(9)),
        max_blocks: 5,
        zk_chain: ZkChain::new(Address::ZERO, provider.clone()),
        cached_total_priority_ops_resp: None,
        confirmations: 2,
        finalized_priority: false,
        finalized_poll_interval: Duration::from_secs(1),
        refresh_suffix: None,
        sink: Box::new(sink),
    };
    let old_block = B256::repeat_byte(10);
    let new_block = B256::repeat_byte(110);
    let (old_log, old_hash) = priority_log(5, 55, 10, old_block);
    let old_tx =
        L1PriorityEnvelope::try_from(NewPriorityRequest::decode_log(&old_log.inner).unwrap().data)
            .unwrap();
    let (new_log, new_hash) = priority_log(5, 56, 10, new_block);
    let new_tx =
        L1PriorityEnvelope::try_from(NewPriorityRequest::decode_log(&new_log.inner).unwrap().data)
            .unwrap();
    assert_ne!(old_hash, new_hash);

    // Old Confirmed mode sees two confirmations and the old canonical block.
    mock.push_success(&count(6));
    mock.push_success(&alloy::primitives::U64::from(12));
    mock.push_success(&block(10, old_block));
    mock.push_success(&block(9, B256::repeat_byte(9)));
    let queued = tokio::spawn(async move {
        let result = watcher.enqueue(&provider, old_tx, &old_log).await;
        (watcher, provider, result)
    });
    tokio::time::timeout(Duration::from_secs(2), reached.notified())
        .await
        .expect("watcher must finish its last hash read before the reorg");
    assert!(mock.read_q().is_empty());

    // A deeper L1 reorg occurs while the sink is suspended. The subpool sends
    // the stale transaction into the producer's live stream before replay checks.
    mock.push_success(&block(10, new_block));
    release.notify_one();
    let (mut watcher, provider, result) = queued.await.unwrap();
    result.unwrap();
    let produced = tokio::time::timeout(Duration::from_secs(2), active_producer.next())
        .await
        .expect("active producer must receive the stale priority request")
        .unwrap();
    assert_eq!(*produced.hash(), old_hash);
    assert_eq!(watcher.next_l1_priority_id, 6);

    // The next watcher read detects the fork, but the old request already
    // reached the producer. Replay against the replacement cannot reconcile it.
    let err = watcher
        .check_priority_anchor(&provider, 10, old_block)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("reconcile before restart"));
    let mismatch = std::panic::AssertUnwindSafe(pool.on_canonical_state_change(vec![&new_tx]))
        .catch_unwind()
        .await;
    assert!(mismatch.is_err());
    assert!(mock.read_q().is_empty());
}

#[tokio::test]
async fn finalized_priority_does_not_offer_prefinalized_request_to_active_pool() {
    use alloy::network::EthereumWallet;
    use alloy::primitives::Address;
    use alloy::providers::ProviderBuilder;
    use alloy::sol_types::SolEvent;
    use alloy::transports::mock::Asserter;
    use futures::{FutureExt, StreamExt};

    let mock = Asserter::new();
    let provider = NodeProvider::new(
        ProviderBuilder::new()
            .disable_recommended_fillers()
            .wallet(EthereumWallet::default())
            .connect_mocked_client(mock.clone()),
    )
    .await
    .unwrap()
    .with_required_finalized_tag();
    let pool = priority_pool::L1Subpool::new(2);
    let mut active_producer = pool.best_transactions_stream().await;
    let sink = PausedPoolSink {
        pool: pool.clone(),
        reached: Arc::new(tokio::sync::Notify::new()),
        release: Arc::new(tokio::sync::Notify::new()),
    };
    let mut watcher = L1TxWatcher {
        next_l1_priority_id: 5,
        next_position: (9, 0),
        delivered_block_hash: Some(B256::repeat_byte(9)),
        max_blocks: 5,
        zk_chain: ZkChain::new(Address::ZERO, provider.clone()),
        cached_total_priority_ops_resp: None,
        confirmations: 2,
        finalized_priority: true,
        finalized_poll_interval: Duration::from_secs(1),
        refresh_suffix: None,
        sink: Box::new(sink),
    };
    let (log, _) = priority_log(5, 55, 10, B256::repeat_byte(10));
    let tx = L1PriorityEnvelope::try_from(NewPriorityRequest::decode_log(&log.inner).unwrap().data)
        .unwrap();

    // Latest may already be 12, but the certified prefix stops at 9.
    mock.push_success(&count(5));
    mock.push_success(&block(9, B256::repeat_byte(9)));
    let err = tokio::time::timeout(Duration::from_secs(2), watcher.enqueue(&provider, tx, &log))
        .await
        .expect("an unfinalized priority request must not reach the paused sink")
        .unwrap_err();
    assert!(matches!(err, L1WatcherError::PriorityReorg(9)));
    assert_eq!(watcher.next_l1_priority_id, 5);
    assert!(active_producer.next().now_or_never().is_none());
    assert!(mock.read_q().is_empty());
}
