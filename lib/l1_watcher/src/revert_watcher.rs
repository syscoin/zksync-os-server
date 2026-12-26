use crate::watcher::{L1Watcher, L1WatcherError, require_anchor};
use crate::{L1WatcherConfig, ProcessL1Event};
use alloy::rpc::types::Log;
use zksync_os_contract_interface::IExecutor::BlocksRevert;
use zksync_os_contract_interface::ZkChain;
use zksync_os_provider::NodeProvider;

/// Watches L1 `BlocksRevert` events and crashes the node when the main node reverts
/// committed L1 batches.
pub struct L1RevertWatcher {
    /// L1 block number used to initialize finality at startup. Reverts at or below this block are
    /// already reflected in the startup frontier and must be ignored.
    startup_l1_block: u64,
}

impl L1RevertWatcher {
    pub fn create_watcher(
        config: L1WatcherConfig,
        zk_chain: ZkChain<NodeProvider>,
        startup_l1_block: u64,
    ) -> L1Watcher<L1RevertWatcher> {
        tracing::info!(
            startup_l1_block,
            zk_chain_address = ?zk_chain.address(),
            "initializing L1 revert watcher"
        );
        let this = Self { startup_l1_block };
        // Process forward from the startup L1 block; reverts in earlier blocks are already accounted for.
        L1Watcher::new_confirmed(
            config,
            zk_chain.provider().clone(),
            (*zk_chain.address()).into(),
            startup_l1_block + 1,
            None,
            this,
        )
    }
}

/// Returns true if the revert event happened after startup and therefore requires a restart.
fn should_restart_for_revert(startup_l1_block: u64, log_block_number: Option<u64>) -> bool {
    log_block_number.is_some_and(|log_block_number| log_block_number > startup_l1_block)
}

#[async_trait::async_trait]
impl ProcessL1Event for L1RevertWatcher {
    const NAME: &'static str = "blocks_revert";

    type SolEvent = BlocksRevert;
    type WatchedEvent = BlocksRevert;

    fn anchor_confirmed_scan(&self) -> bool {
        true
    }

    async fn process_event(
        &mut self,
        provider: &NodeProvider,
        revert: BlocksRevert,
        log: Log,
    ) -> Result<(), L1WatcherError> {
        let total_batches_committed = revert.totalBatchesCommitted.to::<u64>();
        if should_restart_for_revert(self.startup_l1_block, log.block_number) {
            let anchor = log.block_number.zip(log.block_hash).ok_or_else(|| {
                L1WatcherError::Other(anyhow::anyhow!("revert log has no mined block hash"))
            })?;
            require_anchor(provider, anchor).await?;
            tracing::error!(
                total_batches_committed,
                total_batches_verified = %revert.totalBatchesVerified,
                total_batches_executed = %revert.totalBatchesExecuted,
                log_block_number = ?log.block_number,
                "detected L1 batch revert; restarting to re-sync from the main node",
            );
            return Err(L1WatcherError::L1Reverted(total_batches_committed));
        }
        tracing::warn!(
            total_batches_committed,
            log_block_number = ?log.block_number,
            startup_l1_block = self.startup_l1_block,
            "skipping historical L1 batch revert at or below startup L1 block; already reflected in startup frontier",
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::should_restart_for_revert;

    #[test]
    fn restarts_for_revert_after_startup_block() {
        assert!(should_restart_for_revert(100, Some(101)));
    }

    #[test]
    fn does_not_restart_for_revert_at_startup_block() {
        assert!(!should_restart_for_revert(100, Some(100)));
    }

    #[test]
    fn does_not_restart_for_revert_below_startup_block() {
        assert!(!should_restart_for_revert(100, Some(99)));
    }

    #[test]
    fn does_not_restart_when_log_has_no_block_number() {
        assert!(!should_restart_for_revert(100, None));
    }

    #[tokio::test]
    async fn empty_confirmed_block_gaining_revert_cannot_be_skipped() {
        use super::*;
        use alloy::network::EthereumWallet;
        use alloy::primitives::{Address, B256, U256};
        use alloy::providers::ProviderBuilder;
        use alloy::sol_types::SolEvent;
        use alloy::transports::mock::Asserter;
        use std::time::Duration;

        let calls = Asserter::new();
        let provider = NodeProvider::new(
            ProviderBuilder::new()
                .disable_recommended_fillers()
                .wallet(EthereumWallet::default())
                .connect_mocked_client(calls.clone()),
        )
        .await
        .unwrap();
        let config = L1WatcherConfig {
            max_blocks_to_process: 5,
            confirmations: 2,
            poll_interval: Duration::from_secs(1),
            finalized_poll_interval: Duration::from_secs(1),
            logs_cache_capacity: 0,
        };
        let chain = ZkChain::new(Address::ZERO, provider);
        let mut scan = L1RevertWatcher::create_watcher(config.clone(), chain.clone(), 99);
        let block = |hash| {
            let mut b: alloy::rpc::types::Block = Default::default();
            b.header.inner.number = 100;
            b.header.hash = hash;
            b
        };
        let old = B256::repeat_byte(10);
        let replacement = B256::repeat_byte(11);
        calls.push_success(&block(old));
        calls.push_success(&Vec::<Log>::new());
        calls.push_success(&block(old));
        calls.push_success(&block(old));
        scan.poll(100, None, true).await.unwrap();
        assert!(calls.read_q().is_empty());

        // SYSCOIN: Block 100 now contains BlocksRevert, but the scan cursor is already 101.
        calls.push_success(&block(replacement));
        assert!(
            scan.poll(100, None, false)
                .await
                .unwrap_err()
                .to_string()
                .contains("reconcile before restart")
        );
        assert!(calls.read_q().is_empty());

        let mut fresh = L1RevertWatcher::create_watcher(config, chain, 99);
        let revert = BlocksRevert {
            totalBatchesCommitted: U256::from(6),
            totalBatchesVerified: U256::ZERO,
            totalBatchesExecuted: U256::ZERO,
        };
        let log = Log {
            inner: alloy::primitives::Log {
                address: Address::ZERO,
                data: revert.encode_log_data(),
            },
            block_number: Some(100),
            block_hash: Some(replacement),
            log_index: Some(0),
            ..Log::default()
        };
        calls.push_success(&block(replacement));
        calls.push_success(&vec![log]);
        calls.push_success(&block(replacement));
        calls.push_success(&block(replacement));
        assert!(matches!(
            fresh.poll(100, None, true).await,
            Err(L1WatcherError::L1Reverted(6))
        ));
        assert!(calls.read_q().is_empty());
    }
}
