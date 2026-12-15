use crate::batcher::batch_deadline_policy::{BatchDeadline, deadline_instant};
use crate::batcher::seal_criteria::BatchInfoAccumulator;
use crate::config::BatcherConfig;
use crate::prover_block::ProverBlock;
use crate::tree_manager::TreeManager;
use alloy::consensus::BlobTransactionSidecar;
use alloy::primitives::Address;
use anyhow::Context as _;
use async_trait::async_trait;
use std::pin::Pin;
use tokio::sync::mpsc;
use tokio::time::{Instant, Sleep};
use tracing;
use zksync_os_batch_types::DiscoveredCommittedBatch;
use zksync_os_batch_types::batcher_model::{
    BatchEnvelope, BatchForSigning, MissingSignature, ProverInput,
};
use zksync_os_batcher_metrics::BATCHER_METRICS;
use zksync_os_contract_interface::models::StoredBatchInfo;
use zksync_os_l1_watcher::CommittedBatchProvider;
use zksync_os_merkle_tree::{MerkleTree, RocksDBWrapper};
use zksync_os_observability::{ComponentStateReporter, GenericComponentState};
use zksync_os_pipeline::{PeekableReceiver, PipelineComponent, SendAndRecordExt};
use zksync_os_storage_api::ReadStateHistory;
use zksync_os_types::PubdataMode;

pub mod batch_builder;
mod batch_deadline_policy;
mod direct_gkr;
pub use direct_gkr::{export_job, write_worker_input};
pub(crate) mod direct_poda;
pub(crate) mod direct_queue;
mod direct_range;
mod seal_criteria;
pub mod util;

type Pending = (
    BatchForSigning<ProverInput>,
    Option<zksync_os_batch_types::SyscoinPodaBlobs>,
);

/// Set of fields to define batcher's behavior on startup (when to replay, when to produce, etc.)
pub struct BatcherStartupConfig {
    pub last_committed_batch: u64,
    pub last_executed_batch: u64,
    /// Last block number already known to this node. On startup, we'll replay all blocks until and including
    /// this - in other words, there will be no arbitrary delays until this block is passed through Batcher.
    /// We do not seal batches by timeout until this block is reached.
    /// This helps to avoid premature sealing due to timeout criterion, since for every tick of the
    /// timer the `should_seal_by_timeout` will often return `true`
    /// (because those blocks were produced during the previous run of the node - maybe some time ago)
    pub last_persisted_block: u64,
}

/// Batcher component - handles batching logic, receives blocks and prepares batch data
pub struct Batcher<ReadState> {
    pub(crate) runtime: reth_tasks::Runtime,
    pub startup_config: BatcherStartupConfig,
    pub chain_id: u64,
    pub sl_chain_id: u64,
    pub chain_address: Address,
    pub pubdata_limit_bytes: u64,
    pub(crate) direct_queue: Option<std::sync::Arc<direct_queue::DirectQueue>>,
    pub(crate) last_proved_batch: u64,
    pub batcher_config: BatcherConfig,
    pub pubdata_mode: PubdataMode,
    pub sidecar_sender: mpsc::Sender<BlobTransactionSidecar>,
    pub committed_batch_provider: CommittedBatchProvider,
    pub read_state: ReadState,
    pub merkle_tree: MerkleTree<RocksDBWrapper>,
}

#[async_trait]
impl<ReadState: ReadStateHistory + Clone + Send + 'static> PipelineComponent
    for Batcher<ReadState>
{
    type Input = ProverBlock;
    type Output = BatchEnvelope<ProverInput, MissingSignature>;

    const COMPONENT_ID: zksync_os_pipeline::ComponentId = zksync_os_pipeline::ComponentId::Batcher;

    async fn run(
        self,
        input: PeekableReceiver<Self::Input>,
        output: mpsc::Sender<Self::Output>,
        state_reporter: ComponentStateReporter,
    ) -> anyhow::Result<()> {
        if self.direct_queue.is_none() {
            return self
                .collect_batches(input, None, &output, state_reporter)
                .await;
        }
        // The wallet journal serializes funding. Overlap ChainLock waits, but
        // release only a contiguous prefix, including batches without new blobs.
        let (tx, rx) = mpsc::channel::<Pending>(1);
        let deployment = self.batcher_config.direct_poda_rehearsal.clone();
        let publish = async {
            use futures::StreamExt;
            let config = deployment.as_ref().context("missing PoDA deployment")?;
            let mut ready = tokio_stream::wrappers::ReceiverStream::new(rx)
                .map(|(batch, blobs)| async move {
                    if let Some(blobs) = blobs {
                        direct_poda::publish(
                            config,
                            &batch.batch.batch_info.operator_da_input,
                            &blobs,
                        )
                        .await?;
                    }
                    anyhow::Ok(batch)
                })
                .buffered(8);
            while let Some(batch) = ready.next().await {
                output.send_and_record(batch?, &state_reporter)?;
            }
            anyhow::Ok(())
        };
        tokio::try_join!(
            self.collect_batches(input, Some(tx), &output, state_reporter.clone()),
            publish
        )?;
        Ok(())
    }
}

impl<ReadState: ReadStateHistory + Clone + Send + 'static> Batcher<ReadState> {
    async fn collect_batches(
        mut self,
        mut input: PeekableReceiver<ProverBlock>,
        pending: Option<mpsc::Sender<Pending>>,
        output: &mpsc::Sender<BatchForSigning<ProverInput>>,
        state_reporter: ComponentStateReporter,
    ) -> anyhow::Result<()> {
        // We use last executed batch as the starting point. Next immediate batch we process will be
        // `last_executed_batch + 1`.
        let last_executed_batch = self
            .committed_batch_provider
            .wait_for_batch(self.startup_config.last_executed_batch)
            .await;
        let first_expected_block = last_executed_batch.last_block_number() + 1;
        let mut prev_batch_info = last_executed_batch.batch_info;

        // We might receive some blocks that belong to already executed batches. We can skip these
        // as there is no need to perform any L1 operations on them.
        loop {
            let Some(next_block_number) = input
                .peek_recv(|item| item.record.block_context.block_number)
                .await
            else {
                tracing::info!("inbound channel closed");
                return Ok(());
            };
            if next_block_number >= first_expected_block {
                break;
            }
            tracing::debug!(
                block_number = next_block_number,
                "skipping already executed on L1 block {next_block_number} (first unexecuted on L1 block is {first_expected_block})"
            );
            let skipped = input
                .recv_and_record_picked(&state_reporter)
                .await
                .expect("impossible: missing an already peeked batch");
            state_reporter.record_processed(
                skipped.record.block_context.block_number,
                Some(skipped.record.block_context.timestamp),
                None,
            );
        }

        // Only used for metrics/logs
        let mut last_created_batch_at: Option<Instant> = None;

        loop {
            state_reporter.enter_state(GenericComponentState::Idle);

            // Peek at the next block to decide whether to recreate or create anew.
            let Some(next_block_number) = input
                .peek_recv(|item| item.record.block_context.block_number)
                .await
            else {
                tracing::info!("inbound channel closed");
                return Ok(());
            };
            state_reporter.enter_state(GenericComponentState::Active);

            let recreated;
            let (batch_envelope, publication) =
                if prev_batch_info.batch_number < self.startup_config.last_committed_batch {
                    let committed_batch = self
                        .committed_batch_provider
                        .wait_for_batch(prev_batch_info.batch_number + 1)
                        .await;
                    // Validate that the existing batch's first block matches the next block in the stream
                    anyhow::ensure!(
                        committed_batch.first_block_number() == next_block_number,
                        "Existing batch first block ({}) does not match next block in stream ({})",
                        committed_batch.first_block_number(),
                        next_block_number
                    );

                    let Some(batch_envelope) = self
                        .recreate_existing_batch(
                            &mut input,
                            &prev_batch_info,
                            committed_batch,
                            &state_reporter,
                        )
                        .await?
                    else {
                        return Ok(());
                    };
                    recreated = true;
                    (batch_envelope, None)
                } else {
                    let Some(batch_envelope) = self
                        .create_batch(&mut input, &prev_batch_info, &state_reporter)
                        .await?
                    else {
                        return Ok(());
                    };
                    recreated = false;
                    batch_envelope
                };

            let time_since_last_batch =
                last_created_batch_at.map(|last_created_batch_at| last_created_batch_at.elapsed());
            if let Some(time_since_last_batch) = time_since_last_batch {
                BATCHER_METRICS
                    .time_since_last_batch
                    .observe(time_since_last_batch);
            }

            last_created_batch_at = Some(Instant::now());

            // Update prev_batch_info for the next iteration
            prev_batch_info = batch_envelope.batch.batch_info.clone().into_stored();

            BATCHER_METRICS
                .transactions_per_batch
                .observe(batch_envelope.batch.tx_count as u64);

            tracing::info!(
                batch_number = batch_envelope.batch_number(),
                batch_metadata = ?batch_envelope.batch,
                block_count = batch_envelope.batch.last_block_number - batch_envelope.batch.first_block_number + 1,
                new_state_commitment = ?batch_envelope.batch.batch_info.new_state_commitment,
                time_since_last_batch = ?time_since_last_batch,
                "Batch {}", if recreated { "recreated" } else { "created" }
            );

            tracing::debug!(
                batch_number = batch_envelope.batch_number(),
                da_commitment = ?batch_envelope.batch.batch_info.operator_da_input,
                "Batch da_input",
            );

            if let Some(sidecar) = batch_envelope.batch.blob_sidecar.clone()
                && let Err(err) = self.sidecar_sender.send(sidecar).await
            {
                tracing::warn!(%err, "failed to send blob sidecar to gas adjuster");
            }
            // A batch without new blobs must still follow earlier publications.
            if let Some(tx) = &pending {
                tx.send((batch_envelope, publication))
                    .await
                    .map_err(|_| anyhow::anyhow!("publication queue closed"))?;
            } else {
                output.send_and_record(batch_envelope, &state_reporter)?;
            }
        }
    }

    async fn create_batch(
        &mut self,
        block_receiver: &mut PeekableReceiver<ProverBlock>,
        prev_batch_info: &StoredBatchInfo,
        state_reporter: &ComponentStateReporter,
    ) -> anyhow::Result<Option<Pending>> {
        let mut deadline = BatchDeadline::default();
        let mut timer: Option<(u64, Pin<Box<Sleep>>)> = None;

        let batch_number = prev_batch_info.batch_number + 1;
        let mut blocks = vec![];
        let mut replay = None;
        let mut accumulator = BatchInfoAccumulator::new(
            self.batcher_config.tx_per_batch_limit,
            self.pubdata_limit_bytes,
            self.batcher_config.interop_roots_per_batch_limit,
        );

        loop {
            state_reporter.enter_state(GenericComponentState::Idle);
            tokio::select! {
                /* ---------- check for timeout ---------- */
                _ = async {
                    if let Some((_, sleep)) = &mut timer {
                        sleep.as_mut().await
                    }
                }, if timer.is_some() => {
                    BATCHER_METRICS.seal_reason[&"timeout"].inc();
                    tracing::debug!(batch_number, "Timeout reached, sealing the batch.");
                    break;
                }

                /* ---------- collect blocks ---------- */
               should_seal = block_receiver.peek_recv(|item| {
                    // determine if the block fits into the current batch
                    let mut candidate = accumulator.clone();
                    candidate.add(&item.output, &item.record);
                    candidate.should_seal()
                        || (replay.is_none() && item.record.protocol_version.is_direct_poda_v33()
                            && candidate.exceeds_direct_budget())
                }) => {
                    state_reporter.enter_state(GenericComponentState::Active);
                    match should_seal {
                        Some(true) if !blocks.is_empty() => {
                            anyhow::ensure!(replay.is_none(), "saved PoDA batch no longer fits seal limits");
                            // some of the limits was reached, start sealing the batch
                            break;
                        }
                        Some(seal_after_adding) => {
                            // `seal_after_adding` means the batch is still empty and the peeked
                            // block alone exceeds a seal limit. A batch must contain at least
                            // one block — refusing it would replay the same block forever — so
                            // accept it as a single-block batch.
                            if seal_after_adding {
                                tracing::warn!(
                                    batch_number,
                                    "a single block exceeds batch seal limits; sealing it as its own batch"
                                );
                            }
                            let Some(block) = block_receiver.pop_buffer() else {
                                anyhow::bail!("No block received in buffer after peeking")
                            };

                            let block_number = block.record.block_context.block_number;

                            state_reporter.record_picked(
                                block_number,
                                Some(block.record.block_context.timestamp),
                                None,
                            );

                            tracing::debug!(
                                batch_number,
                                block_number,
                                "Adding block to a pending batch."
                            );

                            if blocks.is_empty()
                                && block.record.protocol_version.is_direct_poda_v33()
                                && let Some(config) = &self.batcher_config.direct_poda_rehearsal
                            {
                                let path = direct_range::path(config, self.chain_id, self.chain_address, prev_batch_info.hash())?;
                                replay = direct_range::Selection::load(&path)?;
                            }
                            // The sequencer may have persisted more blocks while waiting for Core.
                            // Only the saved boundary can reproduce a timeout-sealed opening.
                            if let Some(saved) = &mut replay {
                                accumulator.add(&block.output, &block.record);
                                blocks.push(block);
                                if saved.replay(block_number)? {
                                    break;
                                }
                                continue;
                            }

                            // Reconstruct the same absolute deadline during replay. Allow it to
                            // fire only after the persisted frontier is reached.
                            let unix_deadline = deadline.observe(
                                &block.record,
                                self.batcher_config.batch_timeout,
                                self.batcher_config.direct_poda_rehearsal.is_some(),
                            );
                            if block_number >= self.startup_config.last_persisted_block
                                && timer.as_ref().is_none_or(|(armed, _)| *armed != unix_deadline)
                            {
                                tracing::info!(batch_number, unix_deadline, "Armed batch deadline");
                                let sleep = tokio::time::sleep_until(deadline_instant(unix_deadline));
                                timer = Some((unix_deadline, Box::pin(sleep)));
                            }

                            // ---------- accumulate batch data ----------
                            accumulator.add(&block.output, &block.record);

                            blocks.push(block);

                            if seal_after_adding {
                                break;
                            }
                        }
                        None => {
                            tracing::info!("inbound channel closed");
                            return Ok(None);
                        }
                    }
                }
            }
        }
        BATCHER_METRICS
            .blocks_per_batch
            .observe(blocks.len() as u64);
        accumulator.report_accumulated_resources_to_metrics();

        let protocol_version = &blocks.first().unwrap().record.protocol_version;
        // we need to adapt pubdata mode depending on protocol version, to ensure automatic DA mode change during v30 upgrade
        let pubdata_mode = self
            .pubdata_mode
            .adapt_for_protocol_version(protocol_version);

        if protocol_version.is_direct_poda_v33() {
            let sealed = self
                .seal_direct_batch(blocks, prev_batch_info, batch_number, pubdata_mode, None)
                .await?;
            return Ok(Some(sealed));
        }

        /* ---------- seal the batch ---------- */
        let batch_envelope = self
            .seal_batch_blocking(blocks, prev_batch_info.clone(), batch_number, pubdata_mode)
            .await?;
        Ok(Some((batch_envelope, None)))
    }

    async fn seal_direct_batch(
        &self,
        blocks: Vec<ProverBlock>,
        previous: &StoredBatchInfo,
        batch_number: u64,
        pubdata_mode: PubdataMode,
        committed: Option<alloy::primitives::B256>,
    ) -> anyhow::Result<Pending> {
        let deployment = self
            .batcher_config
            .direct_poda_rehearsal
            .as_ref()
            .context("direct PoDA deployment is not configured")?;
        anyhow::ensure!(
            deployment.settlement_chain_id == self.sl_chain_id,
            "unexpected direct settlement chain"
        );
        let (chain_id, sl_chain_id, diamond) =
            (self.chain_id, self.sl_chain_id, self.chain_address);
        let selection = if committed.is_none() {
            Some(direct_range::path(
                deployment,
                chain_id,
                diamond,
                previous.hash(),
            )?)
        } else {
            None
        };
        let previous = previous.clone();
        let state = self.read_state.clone();
        let tree = self.merkle_tree.clone();
        let worker = deployment.gkr_worker.clone();
        let core_genesis = deployment.core_genesis_hash;
        let seal = TreeManager::spawn_tree_task(&self.runtime, move || {
            let (batch, publication, statement, words) = direct_poda::seal(
                &blocks,
                &previous,
                batch_number,
                chain_id,
                sl_chain_id,
                &state,
                tree,
            )?;
            if let Some(expected) = committed {
                anyhow::ensure!(
                    batch.clone().into_stored().hash() == expected,
                    "replayed direct batch differs from its settlement commitment"
                );
            }
            if let Some(path) = selection {
                direct_range::Selection::pin(
                    &path,
                    batch
                        .first_block_number
                        .context("missing first direct block")?,
                    batch
                        .last_block_number
                        .context("missing last direct block")?,
                    &batch.operator_da_input,
                )?;
            }
            let view = state.state_view_at(
                blocks
                    .last()
                    .context("empty direct batch")?
                    .output
                    .header
                    .number,
            )?;
            let multichain_root = zksync_os_storage_api::read_multichain_root(view);
            let job = worker
                .as_ref()
                .map(|worker| {
                    direct_gkr::export_job(
                        worker,
                        core_genesis,
                        diamond,
                        &previous,
                        &batch,
                        statement,
                        &words,
                    )
                })
                .transpose()?;
            let envelope = batch_builder::finish_envelope(
                &blocks,
                previous,
                batch,
                diamond,
                pubdata_mode,
                None,
                multichain_root,
                ProverInput::DirectGkr(None),
            )?;
            anyhow::Ok((envelope, publication, job))
        });
        let (mut envelope, publication, job) =
            seal.await.context("direct batch seal task stopped")??;
        if let Some(job) = job {
            if batch_number > self.last_proved_batch {
                let queue = self.direct_queue.as_ref().context("missing direct queue")?;
                envelope.data = ProverInput::DirectGkr(Some(queue.announce(&job).await?));
            }
        } else {
            anyhow::ensure!(
                committed.is_none(),
                "direct batch replay requires a GKR receipt worker"
            );
            direct_poda::publish(
                deployment,
                &envelope.batch.batch_info.operator_da_input,
                &publication,
            )
            .await?;
            anyhow::bail!(
                "direct PoDA rehearsal completed; a GKR receipt worker is required for settlement"
            );
        }
        Ok((envelope, committed.is_none().then_some(publication)))
    }

    /// Runs [`batch_builder::seal_batch`] on a blocking thread: sealing runs batch PIG
    /// (for V8 - a full native re-execution of the batch), which must not stall the
    /// async runtime.
    async fn seal_batch_blocking(
        &self,
        blocks: Vec<ProverBlock>,
        prev_batch_info: StoredBatchInfo,
        batch_number: u64,
        pubdata_mode: PubdataMode,
    ) -> anyhow::Result<BatchForSigning<ProverInput>> {
        let chain_id = self.chain_id;
        let chain_address = self.chain_address;
        let sl_chain_id = self.sl_chain_id;
        let read_state = self.read_state.clone();
        let merkle_tree = self.merkle_tree.clone();
        TreeManager::spawn_tree_task(&self.runtime, move || {
            batch_builder::seal_batch(
                &blocks,
                prev_batch_info,
                batch_number,
                chain_id,
                chain_address,
                pubdata_mode,
                sl_chain_id,
                &read_state,
                &merkle_tree,
            )
        })
        .await
        .context("batch seal task stopped")?
    }

    async fn recreate_existing_batch(
        &mut self,
        block_receiver: &mut PeekableReceiver<ProverBlock>,
        prev_batch_info: &StoredBatchInfo,
        existing_batch: DiscoveredCommittedBatch,
        state_reporter: &ComponentStateReporter,
    ) -> anyhow::Result<Option<BatchForSigning<ProverInput>>> {
        let batch_number = existing_batch.number();

        tracing::info!(
            batch_number,
            first_block = existing_batch.first_block_number(),
            last_block = existing_batch.last_block_number(),
            "Recreating existing batch"
        );

        let mut blocks = vec![];

        let expected_block_count = existing_batch.block_count();
        // Collect all blocks in this batch
        while blocks.len() < expected_block_count as usize {
            state_reporter.enter_state(GenericComponentState::Idle);
            let Some(block) = block_receiver.recv().await else {
                tracing::info!("inbound channel closed");
                return Ok(None);
            };
            state_reporter.enter_state(GenericComponentState::Active);

            tracing::debug!(
                batch_number,
                block_number = block.record.block_context.block_number,
                "Adding block to recreated batch"
            );

            // Mirrors the record_picked call in create_batch; needed here too because
            // recreate_existing_batch is a separate code path for already-committed batches.
            state_reporter.record_picked(
                block.record.block_context.block_number,
                Some(block.record.block_context.timestamp),
                None,
            );

            blocks.push(block);
        }
        let last_block_number = blocks.last().unwrap().output.header.number;
        assert_eq!(
            last_block_number,
            existing_batch.last_block_number(),
            "Block number mismatch in last block of a rebuilt batch"
        );

        if blocks[0].record.protocol_version.is_direct_poda_v33() {
            let (envelope, _) = self
                .seal_direct_batch(
                    blocks,
                    prev_batch_info,
                    batch_number,
                    self.pubdata_mode,
                    Some(existing_batch.batch_info.hash()),
                )
                .await?;
            return Ok(Some(envelope));
        }

        // Rebuild the batch from blocks.
        // Assume pubdata mode does not change
        let rebuilt_batch = self
            .seal_batch_blocking(
                blocks,
                prev_batch_info.clone(),
                batch_number,
                self.pubdata_mode,
            )
            .await?;

        // Verify that the rebuilt batch matches the stored batch by comparing hashes
        if self.batcher_config.assert_rebuilt_batch_hashes {
            let rebuilt_stored_batch_info = rebuilt_batch.batch.batch_info.clone().into_stored();

            anyhow::ensure!(
                rebuilt_stored_batch_info.hash() == existing_batch.batch_info.hash(),
                "Rebuilt batch info does not match stored batch info for batch {}. \
                 Rebuilt info: {:?}, Stored info: {:?}",
                batch_number,
                rebuilt_stored_batch_info,
                existing_batch.batch_info
            );
        } else {
            tracing::warn!(
                batch_number,
                "Batch hash verification is disabled - skipping verification of rebuilt batch"
            );
        }

        Ok(Some(rebuilt_batch))
    }
}
