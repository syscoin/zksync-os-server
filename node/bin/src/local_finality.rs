use crate::batcher::util::chain_state_commitment;
use alloy::eips::BlockId;
use alloy::primitives::B256;
use anyhow::{Context, ensure};
use std::time::Duration;
use tokio::sync::watch;
use zksync_os_contract_interface::{ZkChain, models::StoredBatchInfo};
use zksync_os_merkle_tree::{MerkleTree, RocksDBWrapper};
use zksync_os_native_pig::{NativeBatchBlock, generate_syscoin_poda_batch_run};
use zksync_os_provider::NodeProvider;
use zksync_os_state_full_diffs::FullDiffsState;
use zksync_os_storage::{
    db::{BlockReplayStorage, ExecutedBatchStorage},
    in_memory::Finality,
    lazy::RepositoryManager,
};
use zksync_os_storage_api::{
    BlockHashes, LocalReplayCheckpoint, PersistedBatch, ReadBatch, ReadFinality, ReadReplay,
    ReadRepository, RepositoryBlock, WriteFinality,
};
use zksync_os_types::ProtocolSemanticVersion;

#[derive(Clone)]
pub(super) struct LocalHistory {
    pub replay: BlockReplayStorage,
    pub repository: RepositoryManager,
    pub state: FullDiffsState,
    pub tree: MerkleTree<RocksDBWrapper>,
    pub chain_id: u64,
    pub sl_chain_id: u64,
}

impl LocalHistory {
    fn header(&self, height: u64) -> anyhow::Result<RepositoryBlock> {
        let header = self
            .repository
            .get_block_by_number(height)?
            .context("missing canonical header")?;
        ensure!(header.number == height, "incorrect canonical block number");
        Ok(header)
    }

    fn history(&self, height: u64) -> anyhow::Result<BlockHashes> {
        let mut hashes = BlockHashes::default();
        let mut parent = None;
        for number in height.saturating_sub(255)..=height {
            let header = self.header(number)?;
            if let Some(parent) = parent {
                ensure!(
                    header.parent_hash == parent,
                    "disconnected local canonical history"
                );
            }
            parent = Some(header.hash());
            hashes = hashes.push(header.hash());
        }
        Ok(hashes)
    }

    fn terminal(&self, height: u64, history: BlockHashes) -> anyhow::Result<B256> {
        let header = self.header(height)?;
        let (root, leaves) = self
            .tree
            .root_info(height)?
            .context("missing local terminal tree")?;
        Ok(chain_state_commitment(
            root,
            leaves,
            height,
            history
                .0
                .into_iter()
                .map(|hash| B256::from(hash.to_be_bytes::<32>())),
            header.timestamp,
        ))
    }

    fn verify(
        &self,
        previous: &StoredBatchInfo,
        previous_block: u64,
        batch: &PersistedBatch,
    ) -> anyhow::Result<B256> {
        let (first, last) = authenticated_range(previous_block, batch, |last| {
            self.terminal(last, self.history(last)?)
        })?;
        let mut hashes = self.history(previous_block)?;
        let mut parent = self.header(previous_block)?;
        let mut records = Vec::new();
        for number in first..=last {
            let header = self.header(number)?;
            let record = self
                .replay
                .get_replay_record(number)
                .context("missing local replay")?;
            ensure!(
                header.parent_hash == parent.hash()
                    && record.block_context.block_hashes == hashes
                    && record.block_context.block_number == number
                    && record.block_context.timestamp == header.timestamp
                    && record.previous_block_timestamp == parent.timestamp,
                "local replay disagrees with canonical header history"
            );
            if let Some(hash) = self.replay.canonical_hash(number) {
                ensure!(hash == header.hash(), "local WAL and repository disagree");
            }
            hashes = hashes.push(header.hash());
            parent = header;
            records.push(record);
        }
        let protocol = &records[0].protocol_version;
        let blocks = records
            .iter()
            .map(|replay_record| NativeBatchBlock {
                replay_record,
                tree_data: None,
            })
            .collect::<Vec<_>>();
        let run = generate_syscoin_poda_batch_run(&blocks, &self.state, self.tree.clone())?;
        let (pending, _) = run.seal_syscoin_poda_batch(
            previous,
            batch.number(),
            first..=last,
            protocol,
            self.chain_id,
            self.sl_chain_id,
        )?;
        check_output(
            pending.into_stored(previous.state_commitment),
            self.terminal(last, hashes)?,
            &batch.batch_info,
        )?;
        Ok(parent.hash())
    }
}

pub(super) struct Verifier {
    pub local: LocalHistory,
    pub batches: ExecutedBatchStorage,
    pub diamond: ZkChain<NodeProvider>,
    pub settled: Finality,
    pub published: Finality,
    pub completed: watch::Receiver<u64>,
}

pub(super) fn rpc_finality(settled: &Finality) -> Finality {
    let mut initial = settled.get_finality_status();
    initial.last_finalized_executed_batch = 0;
    initial.last_finalized_executed_block = 0;
    Finality::new(initial)
}

pub(super) async fn follow_settlement(
    mut settled: watch::Receiver<zksync_os_storage_api::FinalityStatus>,
    published: Finality,
) {
    loop {
        let status = settled.borrow_and_update().clone();
        published.update_finality_status(|current| {
            current.last_committed_batch = status.last_committed_batch;
            current.last_committed_block = status.last_committed_block;
            current.last_executed_batch = status.last_executed_batch;
            current.last_executed_block = status.last_executed_block;
        });
        if settled.changed().await.is_err() {
            break;
        }
    }
}

fn authenticated_range(
    previous_block: u64,
    batch: &PersistedBatch,
    terminal: impl FnOnce(u64) -> anyhow::Result<B256>,
) -> anyhow::Result<(u64, u64)> {
    let first = batch.first_block_number();
    let last = batch.last_block_number();
    ensure!(
        previous_block.checked_add(1) == Some(first) && first <= last,
        "discontinuous certified block range"
    );
    // SYSCOIN: The range is an index hint. Authenticate its terminal height before
    // allocating a batch or executing any WAL records for that interval.
    ensure!(
        terminal(last)? == batch.batch_info.state_commitment,
        "indexed range ends at a different local state"
    );
    Ok((first, last))
}

fn check_output(
    local: StoredBatchInfo,
    terminal: B256,
    certified: &StoredBatchInfo,
) -> anyhow::Result<()> {
    // SYSCOIN: The terminal root alone cannot authenticate the batch output, and the
    // guest alone cannot establish which header the RPC repository serves at this height.
    ensure!(
        local.hash() == certified.hash(),
        "native replay differs from authenticated stored batch"
    );
    ensure!(
        terminal == local.state_commitment,
        "native replay differs from local terminal state"
    );
    Ok(())
}

impl Verifier {
    async fn certified(
        &self,
        batch: &PersistedBatch,
    ) -> anyhow::Result<(ProtocolSemanticVersion, u64, B256)> {
        let head = self.diamond.provider().required_finalized_header().await;
        let height = batch
            .execute_sl_block_number
            .context("missing certified execution height")?;
        let hash = batch
            .execute_sl_block_hash
            .context("missing certified execution hash")?;
        ensure!(height <= head.number, "execution ahead of certificate");
        let at = BlockId::hash_canonical(head.hash);
        ensure!(
            batch.number() <= self.diamond.get_total_batches_executed(at).await?
                && batch.hash() == self.diamond.stored_batch_hash(batch.number(), at).await?,
            "certified stored batch mismatch"
        );
        let (before, after) =
            zksync_os_l1_watcher::util::execution_counts_at(&self.diamond, height, hash).await?;
        ensure!(
            before < batch.number() && batch.number() <= after,
            "batch not executed at certified anchor"
        );
        let version = ProtocolSemanticVersion::try_from(
            self.diamond
                .get_raw_protocol_version(BlockId::hash_canonical(hash))
                .await?,
        )?;
        Ok((version, height, hash))
    }

    fn publish(&self, batch: u64, block: u64) {
        self.published.update_finality_status(|status| {
            status.last_finalized_executed_batch = batch;
            status.last_finalized_executed_block = block;
        });
    }

    async fn restore(&self, genesis: B256) -> anyhow::Result<Option<PersistedBatch>> {
        let stable = *self.completed.borrow();
        let Some(saved) = self.batches.local_replay_at_or_before(stable)? else {
            return Ok(None);
        };
        ensure!(
            saved.genesis == genesis
                && saved.chain_id == self.local.chain_id
                && saved.sl_chain_id == self.local.sl_chain_id
                && saved.diamond == *self.diamond.address(),
            "local replay checkpoint belongs to a different deployment"
        );
        let batch = self
            .batches
            .get_batch_by_number(saved.batch)?
            .context("missing checkpoint batch")?;
        ensure!(
            batch.number() == saved.batch
                && batch.last_block_number() == saved.block
                && batch.hash() == saved.stored
                && batch.execute_sl_block_number == Some(saved.execute_sl_block_number)
                && batch.execute_sl_block_hash == Some(saved.execute_sl_block_hash),
            "checkpoint differs from batch index"
        );
        self.certified(&batch).await?;
        ensure!(
            saved.header == self.local.header(saved.block)?.hash()
                && self
                    .local
                    .terminal(saved.block, self.local.history(saved.block)?)?
                    == batch.batch_info.state_commitment,
            "checkpoint differs from canonical state"
        );
        Ok(Some(batch))
    }

    async fn advance(
        &self,
        previous: &StoredBatchInfo,
        block: u64,
        genesis: B256,
    ) -> anyhow::Result<Option<PersistedBatch>> {
        let next = previous
            .batch_number
            .checked_add(1)
            .context("batch number overflow")?;
        if next
            > self
                .settled
                .get_finality_status()
                .last_finalized_executed_batch
        {
            return Ok(None);
        }
        let Some(batch) = self.batches.get_batch_by_number(next)? else {
            return Ok(None);
        };
        if batch.last_block_number() > *self.completed.borrow() {
            return Ok(None);
        }
        ensure!(batch.number() == next, "incorrect certified batch number");
        let (protocol, execute_sl_block_number, execute_sl_block_hash) =
            self.certified(&batch).await?;
        let local = self.local.clone();
        let previous = previous.clone();
        let candidate = batch.clone();
        let header = tokio::task::spawn_blocking(move || {
            if protocol < ProtocolSemanticVersion::new(0, 33, 0) {
                // SYSCOIN: Older contracts use a different batch program. Anchor their
                // terminal state before accepting it as the parent of a direct v33 batch.
                ensure!(
                    block.checked_add(1) == Some(candidate.first_block_number())
                        && !candidate.block_range.is_empty(),
                    "discontinuous historical batch range"
                );
                let last = candidate.last_block_number();
                ensure!(
                    local.terminal(last, local.history(last)?)?
                        == candidate.batch_info.state_commitment,
                    "historical batch differs from local terminal state"
                );
                Ok(local.header(last)?.hash())
            } else {
                ensure!(
                    protocol.is_direct_poda_v33(),
                    "unsupported direct settlement protocol"
                );
                local.verify(&previous, block, &candidate)
            }
        })
        .await??;
        let saved = LocalReplayCheckpoint {
            chain_id: self.local.chain_id,
            sl_chain_id: self.local.sl_chain_id,
            diamond: *self.diamond.address(),
            execute_sl_block_number,
            execute_sl_block_hash,
            genesis,
            batch: next,
            block: batch.last_block_number(),
            stored: batch.hash(),
            header,
        };
        self.batches.save_local_replay(&saved)?;
        Ok(Some(batch))
    }

    pub async fn start(self, runtime: &reth_tasks::Runtime, mut previous: StoredBatchInfo) {
        let genesis = previous.hash();
        let mut block = 0;
        match self.restore(genesis).await {
            Ok(Some(batch)) => {
                block = batch.last_block_number();
                previous = batch.committed_batch.batch_info;
            }
            Ok(None) => (),
            Err(error) => {
                tracing::warn!(%error, "revalidating external node finality from genesis")
            }
        }
        // SYSCOIN: Restore the last checked prefix before RPC can expose a transient
        // genesis tag on a normal restart. Missing history can catch up in the background.
        self.publish(previous.batch_number, block);
        runtime.spawn_critical_task(
            "external node local finalized replay",
            self.run(previous, block, genesis),
        );
    }

    async fn run(self, mut previous: StoredBatchInfo, mut block: u64, genesis: B256) {
        loop {
            match self.advance(&previous, block, genesis).await {
                Ok(Some(batch)) => {
                    block = batch.last_block_number();
                    previous = batch.committed_batch.batch_info;
                    self.publish(previous.batch_number, block);
                    continue;
                }
                Ok(None) => (),
                Err(error) => {
                    tracing::warn!(%error, block, "holding external node finalized frontier")
                }
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zksync_os_storage_api::FinalityStatus;

    #[tokio::test]
    async fn local_finality_keeps_settlement_progress_out_of_rpc_finalized() {
        let settled = Finality::new(FinalityStatus {
            last_committed_batch: 3,
            last_committed_block: 30,
            last_executed_batch: 2,
            last_executed_block: 20,
            last_finalized_executed_batch: 2,
            last_finalized_executed_block: 20,
        });
        let published = rpc_finality(&settled);
        assert_eq!(
            published
                .get_finality_status()
                .last_finalized_executed_block,
            0
        );
        let follower = tokio::spawn(follow_settlement(settled.subscribe(), published.clone()));
        published.update_finality_status(|status| {
            status.last_finalized_executed_batch = 1;
            status.last_finalized_executed_block = 10;
        });
        settled.update_finality_status(|status| {
            status.last_committed_block = 40;
            status.last_finalized_executed_block = 30;
        });
        drop(settled);
        follower.await.unwrap();
        let status = published.get_finality_status();
        assert_eq!(status.last_committed_block, 40);
        assert_eq!(
            (
                status.last_finalized_executed_batch,
                status.last_finalized_executed_block
            ),
            (1, 10)
        );
    }

    #[test]
    fn local_finality_requires_authenticated_output_and_local_terminal_state() {
        let pending: zksync_os_batch_types::PendingBatchInfo =
            serde_json::from_str(include_str!("../examples/fixtures/registered_batch1.json"))
                .unwrap();
        let previous: StoredBatchInfo =
            serde_json::from_str(include_str!("../examples/fixtures/registered_batch0.json"))
                .unwrap();
        let stored = pending.into_stored(previous.state_commitment);
        check_output(stored.clone(), stored.state_commitment, &stored).unwrap();
        let mut different = stored.clone();
        different.commitment = !different.commitment;
        assert!(check_output(different, stored.state_commitment, &stored).is_err());
        assert!(check_output(stored.clone(), !stored.state_commitment, &stored).is_err());
    }

    #[test]
    fn local_finality_checks_indexed_end_before_returning_a_replay_range() {
        let pending: zksync_os_batch_types::PendingBatchInfo =
            serde_json::from_str(include_str!("../examples/fixtures/registered_batch1.json"))
                .unwrap();
        let previous: StoredBatchInfo =
            serde_json::from_str(include_str!("../examples/fixtures/registered_batch0.json"))
                .unwrap();
        let stored = pending.into_stored(previous.state_commitment);
        let mut batch = PersistedBatch {
            committed_batch: zksync_os_batch_types::DiscoveredCommittedBatch {
                batch_info: stored.clone(),
                block_range: 1..=1_000_000,
            },
            execute_sl_block_hash: None,
            execute_sl_block_number: None,
        };
        let err = authenticated_range(0, &batch, |last| {
            assert_eq!(last, 1_000_000);
            Ok(!stored.state_commitment)
        })
        .unwrap_err();
        assert!(err.to_string().contains("indexed range ends"));
        batch.block_range = 2..=2;
        assert!(
            authenticated_range(0, &batch, |_| panic!(
                "discontinuous range reached terminal lookup"
            ))
            .is_err()
        );
        batch.block_range = 1..=1;
        assert_eq!(
            authenticated_range(0, &batch, |_| Ok(stored.state_commitment)).unwrap(),
            (1, 1)
        );
    }

    #[test]
    fn local_finality_restart_uses_last_verified_prefix_before_rebuild() {
        let dir = tempfile::tempdir().unwrap();
        {
            let batches = ExecutedBatchStorage::new(dir.path());
            for (batch, block) in [(1, 10), (2, 20)] {
                batches
                    .save_local_replay(&LocalReplayCheckpoint {
                        chain_id: 5757,
                        sl_chain_id: 57,
                        diamond: alloy::primitives::Address::repeat_byte(3),
                        execute_sl_block_number: 50,
                        execute_sl_block_hash: B256::repeat_byte(4),
                        genesis: B256::repeat_byte(1),
                        batch,
                        block,
                        stored: B256::repeat_byte(2),
                        header: B256::repeat_byte(3),
                    })
                    .unwrap();
            }
        }
        let batches = ExecutedBatchStorage::new(dir.path());
        assert!(batches.local_replay_at_or_before(9).unwrap().is_none());
        assert_eq!(
            batches
                .local_replay_at_or_before(19)
                .unwrap()
                .unwrap()
                .batch,
            1
        );
        assert_eq!(
            batches
                .local_replay_at_or_before(20)
                .unwrap()
                .unwrap()
                .batch,
            2
        );
    }
}
