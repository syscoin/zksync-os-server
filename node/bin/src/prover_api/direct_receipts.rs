use crate::config::DirectGkrWorkerConfig;
use alloy::eips::BlockId;
use alloy::primitives::{Address, B256, U256, keccak256};
use alloy::providers::Provider;
use anyhow::{Context, ensure};
use std::future::Future;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use zksync_os_batch_types::batcher_model::{BatchMetadata, FriProof};
use zksync_os_provider::NodeProvider;

alloy::sol! {
    #[sol(rpc)]
    interface SettlementDiamond {
        function getVerifier() external view returns (address);
        function getChainId() external view returns (uint256);
    }

    #[sol(rpc)]
    interface GkrAdapter {
        function verificationKeyHash() external view returns (bytes32);
        function verify(uint256[] calldata inputs, uint256[] calldata proof) external view returns (bool);
    }
}

const RECEIPT_WAIT_REPORT_INTERVAL: Duration = Duration::from_secs(60);

// Keep the exact waiter alive: cancelling its consumer would drop the in-order batch.
async fn report_while_waiting<T>(
    wait: impl Future<Output = T>,
    interval: Duration,
    mut report_pending: impl FnMut(),
) -> T {
    tokio::pin!(wait);
    loop {
        match tokio::time::timeout(interval, wait.as_mut()).await {
            Ok(result) => return result,
            Err(_) => report_pending(),
        }
    }
}

pub(crate) struct DirectReceipts {
    provider: NodeProvider,
    worker: DirectGkrWorkerConfig,
    settlement_chain_id: u64,
}

impl DirectReceipts {
    pub(crate) fn new(
        provider: NodeProvider,
        worker: DirectGkrWorkerConfig,
        settlement_chain_id: u64,
    ) -> Self {
        Self {
            provider,
            worker,
            settlement_chain_id,
        }
    }

    pub(super) async fn wait(&self, metadata: &BatchMetadata) -> anyhow::Result<FriProof> {
        let batch = &metadata.batch_info;
        self.worker.check_identity()?;
        ensure!(
            batch.sl_chain_id == self.settlement_chain_id
                && self.provider.get_chain_id().await? == self.settlement_chain_id,
            "direct batch settlement chain differs from provider"
        );
        let chain_config =
            B256::from(zksync_os_native_pig::v33_chain_config(batch.chain_id)?.hash());
        let statement = batch.guest_public_input(
            metadata.previous_stored_batch_info.state_commitment,
            chain_config,
        );
        report_while_waiting(
            self.wait_for_receipt(metadata, statement, chain_config),
            RECEIPT_WAIT_REPORT_INTERVAL,
            || {
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                tracing::warn!(
                    batch_number = batch.batch_number,
                    batch_age_secs = now.saturating_sub(batch.commit_info.first_block_timestamp),
                    %statement,
                    retryable = true,
                    "direct GKR receipt pending at the certified settlement head; preserving batch order"
                );
            },
        )
        .await
    }

    async fn wait_for_receipt(
        &self,
        metadata: &BatchMetadata,
        statement: B256,
        chain_config: B256,
    ) -> anyhow::Result<FriProof> {
        let batch = &metadata.batch_info;
        let mut finalized = self.provider.required_finalized_header_watcher().await;
        loop {
            // Bind every read to one canonical block, even if finality advances between requests.
            let hash = finalized.borrow_and_update().hash;
            if self
                .check_at(hash, metadata.chain_address, batch.chain_id, statement)
                .await?
            {
                return Ok(FriProof::DirectGkrReceipt {
                    statement,
                    chain_config,
                });
            }
            finalized
                .changed()
                .await
                .context("settlement finality watcher stopped")?;
        }
    }
    async fn check_at(
        &self,
        hash: B256,
        chain_address: Address,
        chain_id: u64,
        statement: B256,
    ) -> anyhow::Result<bool> {
        let diamond = SettlementDiamond::new(chain_address, &self.provider);
        let adapter = GkrAdapter::new(self.worker.adapter, &self.provider);
        let block = BlockId::hash_canonical(hash);
        ensure!(
            diamond.getChainId().block(block).call().await? == U256::from(chain_id),
            "direct diamond chain ID mismatch"
        );
        ensure!(
            diamond.getVerifier().block(block).call().await? == self.worker.adapter,
            "direct diamond verifier mismatch"
        );
        let code = self
            .provider
            .get_code_at(self.worker.adapter)
            .block_id(block)
            .await?;
        ensure!(
            !code.is_empty() && keccak256(code) == self.worker.adapter_code_hash,
            "direct GKR adapter runtime mismatch"
        );
        ensure!(
            adapter.verificationKeyHash().block(block).call().await?
                == self.worker.verification_key_hash,
            "direct GKR verification key mismatch"
        );
        Ok(adapter
            .verify(vec![U256::from_be_bytes(statement.0)], Vec::new())
            .block(block)
            .call()
            .await?)
    }
}

impl DirectGkrWorkerConfig {
    pub(crate) fn check_identity(&self) -> anyhow::Result<()> {
        ensure!(
            self.adapter != Address::ZERO
                && self.guest_sha256 != B256::ZERO
                && self.adapter_code_hash != B256::ZERO
                && self.verification_key_hash != B256::ZERO,
            "incomplete direct GKR deployment identity"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reports_pending_without_dropping_the_receipt_waiter() {
        let (ready, receipt) = tokio::sync::oneshot::channel();
        let mut ready = Some(ready);
        let result = report_while_waiting(receipt, Duration::from_millis(1), || {
            ready.take().unwrap().send(42).unwrap();
        })
        .await;
        assert_eq!(result.unwrap(), 42);
    }

    use alloy::network::EthereumWallet;
    use alloy::primitives::{Bytes, hex};
    use alloy::providers::ProviderBuilder;
    use alloy::sol_types::SolCall;
    use axum::{Json, Router, routing::post};
    use serde_json::{Value, json};
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    #[tokio::test]
    async fn receipt_requires_the_complete_statement_and_pinned_deployment_at_one_block() {
        let hash = B256::repeat_byte(17);
        let diamond = Address::repeat_byte(18);
        let addr = Address::repeat_byte(19);
        let runtime = Bytes::from_static(&[0x60, 0x00]);
        let mut checker_config = DirectGkrWorkerConfig {
            job_directory: Default::default(),
            guest_sha256: B256::repeat_byte(20),
            adapter: addr,
            adapter_code_hash: keccak256(&runtime),
            verification_key_hash: B256::repeat_byte(21),
        };
        let vk = checker_config.verification_key_hash;
        let statement = B256::repeat_byte(22);
        let included = Arc::new(AtomicBool::default());
        let seen = included.clone();
        let seen_runtime = runtime.clone();
        let rpc = move |Json(request): Json<Value>| {
            let seen = seen.clone();
            let runtime = seen_runtime.clone();
            async move {
                let method = request["method"].as_str().unwrap();
                let params = &request["params"];
                let expected_block = json!({"blockHash":hash, "requireCanonical":true});
                let result = match method {
                    "eth_chainId" => json!("0x7a69"),
                    "eth_getCode" => {
                        assert_eq!(params, &json!([addr, expected_block]));
                        json!(runtime)
                    }
                    "eth_call" => {
                        assert_eq!(params[1], expected_block);
                        let tx = &params[0];
                        let bytes =
                            hex::decode(tx["input"].as_str().or(tx["data"].as_str()).unwrap())
                                .unwrap();
                        let to: Address = serde_json::from_value(tx["to"].clone()).unwrap();
                        let word = if bytes == (SettlementDiamond::getChainIdCall {}).abi_encode() {
                            assert_eq!(to, diamond);
                            U256::from(6565).to_be_bytes::<32>()
                        } else if bytes == (SettlementDiamond::getVerifierCall {}).abi_encode() {
                            assert_eq!(to, diamond);
                            addr.into_word().0
                        } else if bytes == (GkrAdapter::verificationKeyHashCall {}).abi_encode() {
                            assert_eq!(to, addr);
                            vk.0
                        } else {
                            assert_eq!(to, addr);
                            let call = GkrAdapter::verifyCall::abi_decode_validate(&bytes).unwrap();
                            assert!(call.proof.is_empty());
                            let active = seen.load(Ordering::SeqCst)
                                && call.inputs == [U256::from_be_bytes(statement.0)];
                            U256::from(u8::from(active)).to_be_bytes::<32>()
                        };
                        json!(B256::from(word))
                    }
                    _ => {
                        return Json(
                            json!({"jsonrpc":"2.0","id":request["id"],"error":{"code":-32601,"message":"unsupported"}}),
                        );
                    }
                };
                Json(json!({"jsonrpc":"2.0","id":request["id"],"result":result}))
            }
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            axum::serve(listener, Router::new().route("/", post(rpc)))
                .await
                .unwrap()
        });
        let provider = ProviderBuilder::new()
            .disable_recommended_fillers()
            .wallet(EthereumWallet::default())
            .connect_http(url.parse().unwrap());
        let provider = NodeProvider::new(provider).await.unwrap();
        let mut checker = DirectReceipts::new(provider, checker_config.clone(), 31337);
        assert!(
            !checker
                .check_at(hash, diamond, 6565, statement)
                .await
                .unwrap()
        );
        included.store(true, Ordering::SeqCst);
        assert!(
            checker
                .check_at(hash, diamond, 6565, statement)
                .await
                .unwrap()
        );
        assert!(
            !checker
                .check_at(hash, diamond, 6565, !statement)
                .await
                .unwrap()
        );
        assert!(
            checker
                .check_at(hash, diamond, 6566, statement)
                .await
                .is_err()
        );
        checker_config.verification_key_hash = !vk;
        checker.worker = checker_config;
        assert!(
            checker
                .check_at(hash, diamond, 6565, statement)
                .await
                .is_err()
        );
        checker.worker.verification_key_hash = vk;
        checker.worker.adapter_code_hash = B256::ZERO;
        assert!(
            checker
                .check_at(hash, diamond, 6565, statement)
                .await
                .is_err()
        );
        task.abort();
    }
}
