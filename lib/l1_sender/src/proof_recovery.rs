// SYSCOIN: A Sysgeth pending block can omit a pooled proof. A settled nonce alone
// tells us neither which queued command mined nor whether the call succeeded.
use crate::commands::{L1SenderCommand, SendToL1};
use crate::pipeline_component::L1Sender;
use crate::{L1SenderState, matches_l1_call};
use alloy::consensus::Transaction;
use alloy::eips::{BlockId, BlockNumberOrTag};
use alloy::network::TransactionResponse;
use alloy::primitives::{Address, U256, keccak256};
use alloy::providers::Provider;
use alloy::rpc::types::{Filter, Log};
use anyhow::Context as _;
use tokio::sync::mpsc;
use zksync_os_batch_types::batcher_model::{FriProof, SignedBatchEnvelope};
use zksync_os_contract_interface::ZkChain;
use zksync_os_observability::ComponentStateReporter;
use zksync_os_pipeline::{ComponentId, PeekableReceiver, SendAndRecordExt};

impl<Input: SendToL1 + Send + 'static> L1Sender<Input> {
    pub(super) async fn reconcile_without_nonce_lookup(
        &self,
        operator: Address,
        mut nonce: u64,
        inbound: &mut PeekableReceiver<L1SenderCommand<Input>>,
        outbound: &mpsc::Sender<SignedBatchEnvelope<FriProof>>,
        reporter: &ComponentStateReporter,
    ) -> anyhow::Result<u64> {
        reporter.enter_state(L1SenderState::WaitingL1Inclusion);
        let settled = self.wait_for_in_flight_txs_to_settle(operator).await?;
        anyhow::ensure!(
            settled >= nonce,
            "L1 sender nonce fell behind its startup snapshot"
        );
        if nonce == settled || Input::COMPONENT_ID != ComponentId::L1SenderProve {
            return Ok(settled);
        }

        let Some(Some((diamond, first))) = inbound
            .peek_recv(|command| {
                let L1SenderCommand::SendToL1(cmd) = command else {
                    return None;
                };
                let [batch] = cmd.as_ref() else { return None };
                matches!(batch.data, FriProof::DirectGkrReceipt { .. })
                    .then(|| (batch.batch.chain_address, batch.batch_number()))
            })
            .await
        else {
            return Ok(settled);
        };

        let chain = ZkChain::new(diamond, self.provider.clone());
        let proved = chain.get_total_batches_proved(BlockId::latest()).await?;
        // A dropped or reverted suffix is still queued for the normal send path.
        for number in first..=proved {
            anyhow::ensure!(
                nonce < settled,
                "proof frontier advanced beyond the sender nonces"
            );
            let event = self.last_verification(diamond, number).await?;
            let hash = event
                .transaction_hash
                .context("verification without transaction hash")?;
            let tx = self
                .provider
                .get_transaction_by_hash(hash)
                .await?
                .context("missing mined proof transaction")?;
            anyhow::ensure!(
                tx.tx_hash() == hash
                    && tx.from() == operator
                    && (nonce..settled).contains(&tx.nonce())
                    && tx.block_hash == event.block_hash
                    && tx.block_number == event.block_number,
                "verification does not match the settling transaction for batch {number}"
            );
            let stored = inbound
                .peek_recv(|command| {
                    let L1SenderCommand::SendToL1(cmd) = command else {
                        return None;
                    };
                    let [batch] = cmd.as_ref() else { return None };
                    (batch.batch_number() == number
                        && batch.batch.chain_address == diamond
                        && matches_l1_call(&tx, self.to_address, &cmd.solidity_call(&operator)))
                    .then(|| batch.batch.batch_info.clone().into_stored().hash())
                })
                .await
                .flatten()
                .with_context(|| format!("settled proof differs from queued batch {number}"))?;

            let receipt = self.confirm_receipt(vec![hash], true).await?;
            anyhow::ensure!(
                receipt.status()
                    && receipt.from == operator
                    && receipt.to == Some(self.to_address)
                    && receipt.block_hash == event.block_hash
                    && receipt.block_number == event.block_number
                    && receipt
                        .inner
                        .logs()
                        .iter()
                        .any(|log| log.inner == event.inner && log.log_index == event.log_index),
                "missing successful verification receipt for batch {number}"
            );
            // Confirmation can outlive a settlement revert. The stored hash alone
            // survives that revert, so read both fields against the same live tip.
            let tip = self
                .provider
                .get_block_by_number(BlockNumberOrTag::Latest)
                .await?
                .context("missing settlement tip")?;
            let at = BlockId::hash_canonical(tip.header.hash);
            anyhow::ensure!(
                chain.get_total_batches_proved(at).await? >= number
                    && chain.stored_batch_hash(number, at).await? == stored,
                "proved batch {number} no longer matches the canonical settlement state"
            );

            let Some(L1SenderCommand::SendToL1(cmd)) =
                inbound.recv_and_record_picked(reporter).await
            else {
                unreachable!("peeked proof must still be queued")
            };
            self.validate_tx_receipt(&cmd, receipt).await?;
            tracing::info!(number, %hash, "recovered confirmed proof from the previous session");
            for batch in cmd.into() {
                outbound.send_and_record(batch.with_stage(Input::MINED_STAGE), reporter)?;
            }
            nonce = tx.nonce() + 1;
        }
        Ok(settled)
    }

    // A reverted batch can have been proved again. Search backwards for the
    // last verification, bounding each RPC even if the old transaction stalled.
    async fn last_verification(&self, diamond: Address, number: u64) -> anyhow::Result<Log> {
        let previous = number.checked_sub(1).context("cannot prove genesis")?;
        let filter = Filter::new()
            .address(diamond)
            .event_signature(keccak256(b"BlocksVerification(uint256,uint256)"))
            .topic1(U256::from(previous))
            .topic2(U256::from(number));
        let mut end = self.provider.get_block_number().await?;
        while end > self.l1_block_number {
            let start = (self.l1_block_number + 1).max(end.saturating_sub(999));
            let window = filter.clone().from_block(start).to_block(end);
            if let Some(event) = self
                .provider
                .uncached_mined_logs(&window)
                .await?
                .into_iter()
                .max_by_key(|log| (log.block_number, log.log_index))
            {
                return Ok(event);
            }
            end = start - 1;
        }
        anyhow::bail!("missing verification for proved batch {number}")
    }
}
