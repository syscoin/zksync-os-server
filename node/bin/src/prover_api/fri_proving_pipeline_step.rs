use super::proof_storage::ProofStorage;
use crate::prover_api::fri_job_manager::FriJobManager;
use async_trait::async_trait;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use zksync_os_batch_types::batcher_model::{FriProof, ProverInput, SignedBatchEnvelope};
use zksync_os_observability::ComponentStateReporter;
use zksync_os_pipeline::{PeekableReceiver, PipelineComponent, SendAndRecordExt};

type DirectProver = (
    super::direct_receipts::DirectReceipts,
    Arc<crate::batcher::direct_queue::DirectQueue>,
    crate::config::DirectPodaRehearsalConfig,
);

/// Pipeline step that waits for batches to be FRI proved.
///
/// This component:
/// - Receives batches with ProverInput from the batcher
/// - Adds them directly to FriJobManager (which makes them available via HTTP API)
/// - Receives proofs from FriJobManager (submitted via HTTP API or fake provers)
/// - Forwards the proofs downstream in the pipeline
///
/// The FriJobManager itself is purely reactive (no run loop), accessed/driven by:
/// - HTTP server (provers call pick_next_job, submit_proof, etc.)
/// - Fake provers pool
/// - This pipeline step (adds jobs via add_job)
pub struct FriProvingPipelineStep {
    last_proved_batch_number: u64,
    direct_receipts: Option<DirectProver>,
    fri_job_manager: Arc<FriJobManager>,
    batches_with_proof_receiver: mpsc::Receiver<SignedBatchEnvelope<FriProof>>,
}

impl FriProvingPipelineStep {
    pub(crate) fn with_direct_receipts(mut self, direct: Option<DirectProver>) -> Self {
        self.direct_receipts = direct;
        self
    }

    pub fn new(
        proof_storage: ProofStorage,
        last_proved_batch_number: u64,
        assignment_timeout: Duration,
        max_assigned_batch_range: usize,
    ) -> (Self, Arc<FriJobManager>) {
        // Create channel for completed proofs - between FriProveManager and GaplessCommitter
        let (batches_with_proof_sender, batches_with_proof_receiver) =
            mpsc::channel::<SignedBatchEnvelope<FriProof>>(5);

        let fri_job_manager = Arc::new(FriJobManager::new(
            batches_with_proof_sender,
            proof_storage,
            assignment_timeout,
            max_assigned_batch_range,
        ));

        let result = Self {
            last_proved_batch_number,
            direct_receipts: None,
            fri_job_manager: fri_job_manager.clone(),
            batches_with_proof_receiver,
        };

        (result, fri_job_manager)
    }
}

#[async_trait]
impl PipelineComponent for FriProvingPipelineStep {
    type Input = SignedBatchEnvelope<ProverInput>;
    type Output = SignedBatchEnvelope<FriProof>;

    const COMPONENT_ID: zksync_os_pipeline::ComponentId =
        zksync_os_pipeline::ComponentId::FriJobManager;

    async fn run(
        mut self,
        mut input: PeekableReceiver<Self::Input>,
        output: mpsc::Sender<Self::Output>,
        state_reporter: ComponentStateReporter,
    ) -> anyhow::Result<()> {
        // Forward batches: pipeline input → FriJobManager (add_job) → pipeline output (via proofs channel)
        // Two concurrent tasks handle the bidirectional flow
        tokio::select! {
            result = async {
                while let Some(batch) = input.recv_and_record_picked(&state_reporter).await {
                    // The startup proof cursor also controls job assignment. A proved
                    // batch awaiting execution can outlive its NEVM receipt.
                    if batch.batch_number() <= self.last_proved_batch_number {
                        output.send_and_record(batch.with_data(FriProof::AlreadySubmittedToL1), &state_reporter)?;
                    } else if batch.batch.batch_info.protocol_version.is_direct_poda_v33() {
                        let (checker, queue, deployment) = self.direct_receipts.as_ref().ok_or_else(|| anyhow::anyhow!("missing direct GKR receipt verifier"))?;
                        let ProverInput::DirectGkr(job) = &batch.data else {
                            anyhow::bail!("missing direct batch assignment");
                        };
                        let manifest = job.as_ref().map(|name| queue.assignment(name)).transpose()?;
                        let receipt = checker.wait(&batch.batch, deployment, manifest).await?;
                        if let Some(name) = job {
                            queue.complete(name)?;
                        }
                        output.send_and_record(batch.with_data(receipt), &state_reporter)?;
                    } else {
                        tracing::info!(
                            "Received batch for FRI proving: {:?}",
                            batch.batch_number()
                        );
                        // Add job directly to FriJobManager - this will await if queue is full
                        self.fri_job_manager.add_job(batch).await
                    }
                }
                Ok::<(), anyhow::Error>(())
            } => {
                result?;
                tracing::info!("inbound channel closed");
                return Ok(());
            },
            result = async {
                while let Some(proof) = self.batches_with_proof_receiver.recv().await {
                    tracing::info!(
                        "Received batch after FRI proving: {:?}",
                        proof.batch_number()
                    );
                    output.send_and_record(proof, &state_reporter)?;
                }
                Ok::<(), anyhow::Error>(())
            } => {
                result?;
                tracing::info!("outbound channel closed");
                return Ok(());
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ProofStorageConfig;
    use crate::prover_api::test_util::create_test_batch_envelope_with_data;
    use zksync_os_types::ProtocolSemanticVersion;

    #[tokio::test]
    async fn restart_passes_proved_batches_without_receipts_and_checks_the_next_batch() {
        let dir = tempfile::tempdir().unwrap();
        let storage = ProofStorage::new(ProofStorageConfig {
            path: dir.path().to_owned(),
            ..Default::default()
        })
        .await
        .unwrap();
        let (step, _manager) = FriProvingPipelineStep::new(storage, 3, Duration::from_secs(30), 1);
        let (sender, input) = mpsc::channel(4);
        let (output, mut proofs) = mpsc::channel(4);
        let (reporter, _state) = ComponentStateReporter::new("fri_restart");

        // L1 already accepted the first three proofs. There is no new assignment
        // for them and the corresponding NEVM receipts can have expired.
        for (number, minor, data) in [
            (1, 32, ProverInput::Fake),
            (2, 33, ProverInput::DirectGkr(None)),
            (3, 33, ProverInput::DirectGkr(None)),
            (4, 33, ProverInput::DirectGkr(Some("job4".into()))),
        ] {
            let batch = create_test_batch_envelope_with_data(
                number,
                ProtocolSemanticVersion::new(0, minor, 0),
                data,
            );
            sender.send(batch).await.unwrap();
        }
        drop(sender);

        // A missing verifier must still stop the first *unproved* batch.
        let err = step
            .run(PeekableReceiver::new(input), output, reporter)
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "missing direct GKR receipt verifier");
        for number in 1..=3 {
            let proof = proofs.try_recv().expect("proved batch must pass through");
            assert_eq!(proof.batch_number(), number);
            assert!(matches!(proof.data, FriProof::AlreadySubmittedToL1));
        }
        assert!(proofs.recv().await.is_none());
    }
}
