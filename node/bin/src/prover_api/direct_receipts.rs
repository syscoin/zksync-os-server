use crate::config::{DirectGkrWorkerConfig, DirectPodaRehearsalConfig};
use alloy::eips::BlockId;
use alloy::primitives::{Address, B256, U256, keccak256};
use alloy::providers::Provider;
use alloy::transports::{RpcError, TransportError};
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
const RECEIPT_GATEWAY_RETRY_DELAY: Duration = Duration::from_secs(2);
const MAX_RECEIPT_GATEWAY_RETRIES: usize = 2;

fn transient_gateway_error(error: &anyhow::Error) -> bool {
    let transport = error
        .downcast_ref::<TransportError>()
        .or_else(|| match error.downcast_ref::<alloy::contract::Error>()? {
            alloy::contract::Error::TransportError(transport) => Some(transport),
            _ => None,
        });
    let Some(RpcError::Transport(kind)) = transport else {
        return false;
    };
    // The node provider already retries timeouts. Do not start a second retry
    // budget when it returns its exhausted-retries error.
    kind.as_http_error()
        .is_some_and(|http| matches!(http.status, 408 | 502..=504))
        || kind.as_custom().is_some_and(|err| {
            err.downcast_ref::<alloy::transports::http::reqwest::Error>()
                .is_some_and(|err| err.is_timeout() || err.is_connect())
                || err
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|err| err.kind() == std::io::ErrorKind::TimedOut)
        })
}

async fn retry_gateway_read<T, Fut>(
    mut read: impl FnMut() -> Fut,
    delay: Duration,
) -> anyhow::Result<T>
where
    Fut: Future<Output = anyhow::Result<T>>,
{
    let mut retries = 0;
    loop {
        match read().await {
            Err(error)
                if retries < MAX_RECEIPT_GATEWAY_RETRIES && transient_gateway_error(&error) =>
            {
                retries += 1;
                tracing::debug!(retry = retries, "retrying certified receipt read");
                tokio::time::sleep(delay * retries as u32).await;
            }
            result => return result,
        }
    }
}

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

    pub(super) async fn wait(
        &self,
        metadata: &BatchMetadata,
        deployment: &DirectPodaRehearsalConfig,
        manifest: Option<B256>,
    ) -> anyhow::Result<FriProof> {
        let batch = &metadata.batch_info;
        self.worker.check_identity()?;
        ensure!(
            batch.sl_chain_id == self.settlement_chain_id
                && retry_gateway_read(
                    || async { Ok(self.provider.get_chain_id().await?) },
                    RECEIPT_GATEWAY_RETRY_DELAY,
                )
                .await?
                    == self.settlement_chain_id,
            "direct batch settlement chain differs from provider"
        );
        let chain_config =
            B256::from(zksync_os_native_pig::v33_chain_config(batch.chain_id)?.hash());
        let statement = batch.guest_public_input(
            metadata.previous_stored_batch_info.state_commitment,
            chain_config,
        );
        report_while_waiting(
            self.wait_for_receipt(metadata, statement, chain_config, deployment, manifest),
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
        deployment: &DirectPodaRehearsalConfig,
        manifest: Option<B256>,
    ) -> anyhow::Result<FriProof> {
        let batch = &metadata.batch_info;
        // Check the certified adapter first, including on restart. A different publisher
        // can finalize this statement while our worker is still computing it.
        let publish = async {
            if let Some(digest) = manifest {
                crate::batcher::direct_poda::publish_result(
                    deployment,
                    digest,
                    batch.batch_number,
                    statement,
                )
                .await?;
            }
            anyhow::Ok(())
        };
        tokio::pin!(publish);
        let mut published = manifest.is_none();
        let mut finalized = self.provider.required_finalized_header_watcher().await;
        loop {
            // Bind every read to one canonical block, even if finality advances between requests.
            let hash = finalized.borrow_and_update().hash;
            // Retry the full check at the same finalized hash and statement.
            if retry_gateway_read(
                || self.check_at(hash, metadata.chain_address, batch.chain_id, statement),
                RECEIPT_GATEWAY_RETRY_DELAY,
            )
            .await?
            {
                return Ok(FriProof::DirectGkrReceipt {
                    statement,
                    chain_config,
                });
            }
            tokio::select! {
                changed = finalized.changed() => changed.context("settlement finality watcher stopped")?,
                result = &mut publish, if !published => {
                    result?;
                    published = true;
                }
            }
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

    use alloy::transports::TransportErrorKind;

    #[tokio::test]
    async fn transient_gateway_failure_can_resume_receipt_wait() {
        let mut attempts = 0;
        let proof = retry_gateway_read(
            || {
                attempts += 1;
                let outcome = if attempts == 1 {
                    Err(alloy::contract::Error::from(TransportErrorKind::http_error(
                        503,
                        String::new(),
                    ))
                    .into())
                } else {
                    Ok(true)
                };
                std::future::ready(outcome)
            },
            Duration::ZERO,
        )
        .await;
        assert!(proof.unwrap());
        assert_eq!(attempts, 2);
    }

    #[tokio::test]
    async fn absence_and_non_gateway_errors_do_not_retry() {
        let mut attempts = 0;
        let result = retry_gateway_read(
            || {
                attempts += 1;
                std::future::ready(Ok(false))
            },
            Duration::ZERO,
        )
        .await;
        assert!(!result.unwrap());
        assert_eq!(attempts, 1);
        let result = retry_gateway_read(
            || {
                attempts += 1;
                std::future::ready(Err::<(), _>(
                    TransportErrorKind::http_error(403, String::new()).into(),
                ))
            },
            Duration::ZERO,
        )
        .await;
        assert!(result.is_err());
        assert_eq!(attempts, 2);
    }

    #[tokio::test]
    async fn exhausted_gateway_retries_never_return_receipt_absence() {
        let mut attempts = 0;
        let result = retry_gateway_read(
            || {
                attempts += 1;
                std::future::ready(Err::<bool, _>(
                    TransportErrorKind::http_error(504, String::new()).into(),
                ))
            },
            Duration::ZERO,
        )
        .await;
        assert!(result.is_err());
        assert_eq!(attempts, 1 + MAX_RECEIPT_GATEWAY_RETRIES);
    }

    #[test]
    fn only_transient_transport_errors_retry() {
        let timeout = std::io::Error::from(std::io::ErrorKind::TimedOut);
        assert!(transient_gateway_error(
            &TransportErrorKind::custom(timeout).into()
        ));
        let exhausted =
            TransportErrorKind::custom_str("Max retries exceeded L1 RPC request timed out");
        assert!(!transient_gateway_error(&exhausted.into()));
        assert!(!transient_gateway_error(&anyhow::anyhow!(
            "direct GKR verification key mismatch"
        )));
    }

    use alloy::primitives::{Bytes, hex};
    use alloy::sol_types::SolCall;
    use axum::{Json, Router, http::StatusCode, response::IntoResponse, routing::post};
    use serde_json::{Value, json};
    use std::sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    #[tokio::test]
    async fn receipt_requires_the_complete_statement_and_pinned_deployment_at_one_block() {
        let hash = B256::repeat_byte(17);
        let diamond = Address::repeat_byte(18);
        let addr = Address::repeat_byte(19);
        let runtime = Bytes::from_static(&[0x60, 0x00]);
        let mut checker_config = DirectGkrWorkerConfig {
            result_directory: Default::default(),
            qualification_sha256: Default::default(),
            recursion_hash: Default::default(),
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
        let reads = Arc::new(AtomicUsize::default());
        let attempts = reads.clone();
        let rpc = move |Json(request): Json<Value>| {
            let attempts = attempts.clone();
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
                        match attempts.fetch_add(1, Ordering::SeqCst) {
                            // The provider retries the hung RPC. The receipt waiter retries
                            // a subsequent 504 at the same pinned block.
                            0 => return std::future::pending().await,
                            1 => return StatusCode::GATEWAY_TIMEOUT.into_response(),
                            _ => json!(runtime),
                        }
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
                        ).into_response();
                    }
                };
                Json(json!({"jsonrpc":"2.0","id":request["id"],"result":result})).into_response()
            }
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            axum::serve(listener, Router::new().route("/", post(rpc)))
                .await
                .unwrap()
        });
        let mut config = crate::config::ProviderConfig::new(url, Duration::from_secs(1));
        config.max_retries = 1;
        config.retry_backoff = Duration::from_millis(1);
        config.request_timeout = Duration::from_millis(500);
        let provider = crate::provider::build_node_provider(
            &config,
            Duration::from_secs(1),
            Duration::from_secs(1),
            0,
            crate::provider::ProviderKind::L1,
        )
        .await;
        let mut checker = DirectReceipts::new(provider, checker_config.clone(), 31337);
        assert!(
            !retry_gateway_read(
                || checker.check_at(hash, diamond, 6565, statement),
                Duration::ZERO,
            )
            .await
            .unwrap()
        );
        assert_eq!(reads.load(Ordering::SeqCst), 3);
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
