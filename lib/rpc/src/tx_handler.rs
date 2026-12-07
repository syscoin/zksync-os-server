use crate::eth_call_handler::build_pending_block_context;
use crate::eth_impl::build_api_receipt;
use crate::metrics::{TX_SUBMISSION, TxRejectionReason};
use crate::tx_forwarder::{SEND_RAW_TRANSACTION_SYNC_MAX_TIMEOUT, TxForwardError, TxForwarder};
use crate::{ReadRpcStorage, RpcConfig};
use alloy::consensus::Transaction;
use alloy::consensus::transaction::SignerRecoverable;
use alloy::eips::Decodable2718;
use alloy::hex;
use alloy::primitives::{Address, B256, Bytes, U256, keccak256};
use alloy::sol_types::SolCall;
use alloy::transports::RpcError;
use bitcoin_da_client::SyscoinClient;
use futures::FutureExt;
use futures::future::{BoxFuture, WeakShared};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{OnceCell, Semaphore, watch};
use zksync_os_contract_interface::calldata::CommitCalldata;
use zksync_os_contract_interface::models::DACommitmentScheme;
use zksync_os_contract_interface::{IExecutor, IMultisigCommitter};
use zksync_os_interface::error::InvalidTransaction;
use zksync_os_mempool::PoolError;
use zksync_os_mempool::subpools::l2::L2Subpool;
use zksync_os_mempool::{InvalidPoolTransactionError, PoolErrorKind, gas_rate_limit_retry_after};
use zksync_os_rpc_api::types::ZkTransactionReceipt;
use zksync_os_storage_api::BlockContext;
use zksync_os_tx_validators::policy_client::{AccessType, PolicyClient};
use zksync_os_types::{
    L2Envelope, L2Transaction, NotAcceptingReason, TransactionAcceptanceState, ZkTransaction,
};

// SYSCOIN: Bitcoin DA supports up to 32 compact blob hashes per edge batch.
const SYSCOIN_DA_MAX_BLOBS_PER_BATCH: usize = 32;
// SYSCOIN: missing compact DA refs are cheap to cache and prevent no-fee exact replay loops from
// repeatedly hitting the operator's Syscoin DA RPC / PoDA fallback before mempool insertion.
const SYSCOIN_EDGE_DA_UNAVAILABLE_REF_CACHE_TTL: Duration = Duration::from_secs(20);
// SYSCOIN: bound attacker-influenced unavailable-ref caching. This cache is an optimization only;
// if it is full, skipping a new entry is safer than allowing unbounded memory or mutex work.
const SYSCOIN_EDGE_DA_UNAVAILABLE_REF_CACHE_MAX_ENTRIES: usize = 8192;

type EdgeDaLookup = BoxFuture<'static, Result<Arc<[String]>, String>>;

#[derive(Default)]
struct EdgeDaChecks {
    unavailable: Mutex<HashMap<String, Instant>>,
    in_flight: Mutex<HashMap<Arc<[String]>, WeakShared<EdgeDaLookup>>>,
}

impl EdgeDaChecks {
    fn reject_cached(&self, refs: &[String]) -> Result<(), EthSendRawTransactionError> {
        let mut cache = self.unavailable.lock().expect("edge DA cache poisoned");
        if let Some(hash) = cached_unavailable_edge_da_ref(&mut cache, refs, Instant::now()) {
            return Err(EthSendRawTransactionError::EdgeDaAdmissionCheckFailed(
                format!("compact edge DA ref {hash} is temporarily cached as not retrievable"),
            ));
        }
        Ok(())
    }

    async fn verify<F>(
        self: &Arc<Self>,
        original_refs: &[String],
        max_concurrent: usize,
        fetch: impl FnOnce(Arc<[String]>) -> F,
    ) -> Result<(), EthSendRawTransactionError>
    where
        F: Future<Output = Result<Vec<bool>, String>> + Send + 'static,
    {
        // Commitments retain their original order. Availability depends only on the set.
        let mut key = original_refs.to_vec();
        key.sort_unstable();
        key.dedup();
        let lookup = {
            let mut active = self.in_flight.lock().expect("edge DA lookup map poisoned");
            self.reject_cached(original_refs)?;
            // Callers own the shared future. Dropping the last waiter cancels its HTTP
            // work; completed results never serve as positive availability evidence.
            if let Some(lookup) = active
                .get(key.as_slice())
                .and_then(WeakShared::upgrade)
                .filter(|lookup| lookup.peek().is_none())
            {
                lookup
            } else {
                active
                    .retain(|_, weak| weak.upgrade().is_some_and(|lookup| lookup.peek().is_none()));
                if active.len() >= max_concurrent {
                    return Err(EthSendRawTransactionError::EdgeDaAdmissionBusy);
                }
                let key: Arc<[String]> = key.into();
                let query = fetch(key.clone());
                let refs = key.clone();
                let checks = self.clone();
                let lookup = async move {
                    let exists = query.await?;
                    if exists.len() != refs.len() {
                        return Err(format!(
                            "Bitcoin DA availability response length mismatch for compact edge refs: requested {}, got {}",
                            refs.len(),
                            exists.len()
                        ));
                    }
                    let missing: Arc<[String]> = refs
                        .iter()
                        .zip(exists)
                        .filter(|(_, found)| !found)
                        .map(|(hash, _)| hash.clone())
                        .collect();
                    let now = Instant::now();
                    let mut cache = checks.unavailable.lock().expect("edge DA cache poisoned");
                    remember_unavailable_edge_da_refs_in_cache(
                        &mut cache,
                        missing.iter().map(String::as_str),
                        now,
                        now + SYSCOIN_EDGE_DA_UNAVAILABLE_REF_CACHE_TTL,
                    );
                    Ok(missing)
                };
                let lookup = lookup.boxed().shared();
                active.insert(
                    key,
                    lookup.downgrade().expect("new unpolled edge DA lookup"),
                );
                lookup
            }
        };
        let missing = lookup
            .await
            .map_err(EthSendRawTransactionError::EdgeDaAdmissionCheckFailed)?;
        if let Some((idx, hash)) = original_refs
            .iter()
            .enumerate()
            .find(|(_, hash)| missing.binary_search(hash).is_ok())
        {
            return Err(EthSendRawTransactionError::EdgeDaAdmissionCheckFailed(
                format!("compact edge DA ref {idx} ({hash}) is not retrievable"),
            ));
        }
        Ok(())
    }
}

/// JSON-RPC error code used by EIP-7966 to signal a sync-send timeout.
const EIP_7966_TIMEOUT_CODE: i64 = 4;

/// SYSCOIN: Reserve synchronously so contention cannot create an unbounded waiting
/// queue. The blocking worker owns its permit even if the RPC future is dropped.
fn spawn_policy_simulation<R: Send + 'static>(
    budget: &Arc<Semaphore>,
    work: impl FnOnce() -> R + Send + 'static,
) -> Result<tokio::task::JoinHandle<R>, EthSendRawTransactionError> {
    let permit = budget
        .clone()
        .try_acquire_owned()
        .map_err(|_| EthSendRawTransactionError::PolicySimulationBusy)?;
    Ok(tokio::task::spawn_blocking(move || {
        let _permit = permit;
        work()
    }))
}

/// Handles transactions received in API
pub struct TxHandler<RpcStorage, Mempool> {
    config: RpcConfig,
    storage: RpcStorage,
    chain_id: u64,
    mempool: Mempool,
    acceptance_state: watch::Receiver<TransactionAcceptanceState>,
    tx_forwarder: Option<TxForwarder>,
    fixture_insertion: tokio::sync::Mutex<()>,
    edge_da_checks: Arc<EdgeDaChecks>,
    edge_da_client: OnceCell<Arc<SyscoinClient>>,
    /// Optional policy client. When set, each incoming tx is simulated
    /// once with the validator wired in (admit + judge inline). Spares
    /// clients a `pending → no receipt` poll loop on a stable deny.
    /// Block-build remains authoritative.
    policy_client: Option<PolicyClient>,
    /// SYSCOIN: Same process-wide work budget used by heavy blocking RPC methods.
    blocking_rpcs_semaphore: Arc<Semaphore>,
    /// Latest block context constructed by the sequencer. `None` until
    /// the sequencer has built at least one block; in that startup
    /// window we synthesize a pending block context from current state.
    last_constructed_block_context: watch::Receiver<Option<BlockContext>>,
}

impl<RpcStorage: ReadRpcStorage, Mempool: L2Subpool> TxHandler<RpcStorage, Mempool> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        config: RpcConfig,
        storage: RpcStorage,
        chain_id: u64,
        mempool: Mempool,
        acceptance_state: watch::Receiver<TransactionAcceptanceState>,
        tx_forwarder: Option<TxForwarder>,
        policy_client: Option<PolicyClient>,
        blocking_rpcs_semaphore: Arc<Semaphore>,
        last_constructed_block_context: watch::Receiver<Option<BlockContext>>,
    ) -> Self {
        Self {
            config,
            storage,
            chain_id,
            mempool,
            acceptance_state,
            tx_forwarder,
            fixture_insertion: Default::default(),
            edge_da_checks: Arc::default(),
            edge_da_client: OnceCell::new(),
            policy_client,
            blocking_rpcs_semaphore,
            last_constructed_block_context,
        }
    }

    /// Shared prelude of both sync and async send: decode, validate, insert into mempool.
    async fn admit_to_local_mempool(
        &self,
        tx_bytes: &Bytes,
    ) -> Result<B256, EthSendRawTransactionError> {
        if let TransactionAcceptanceState::NotAccepting(reasons) = &*self.acceptance_state.borrow()
        {
            return Err(EthSendRawTransactionError::NotAcceptingTransactions(
                reasons.clone(),
            ));
        }

        // Sample pending before height: the fixture publishes the WAL record before
        // removing the sealed transaction. Concurrent sealing can only overcount.
        let _fixture_guard = if let Some(max) = self.config.ordinary_fixture_max_blocks {
            let guard = self.fixture_insertion.lock().await;
            let pending = self.mempool.pool_size().total as u64;
            if self
                .storage
                .replay_storage()
                .latest_record()
                .saturating_add(pending)
                >= max
            {
                return Err(EthSendRawTransactionError::PrivateFixtureCapacity);
            }
            Some(guard)
        } else {
            None
        };

        let l2_tx = if tx_bytes.first() == Some(&6) {
            if self.chain_id != 31337
                || self.config.local_private_payments_genesis.is_none()
                || self.tx_forwarder.is_some()
                || !self
                    .config
                    .address
                    .parse::<std::net::SocketAddr>()
                    .is_ok_and(|a| a.ip().is_loopback())
            {
                return Err(EthSendRawTransactionError::FailedToDecodeSignedTransaction);
            }
            let genesis = self
                .config
                .local_private_payments_genesis
                .expect("checked above");
            let raw = tx_bytes.clone();
            let storage = self.storage.clone();
            let offset = self.config.block_timestamp_offset_seconds;
            let work = spawn_policy_simulation(
                &self.blocking_rpcs_semaphore,
                move || -> anyhow::Result<L2Transaction> {
                    crate::private_payments::checked_genesis(&storage, genesis)?;
                    let ctx = build_pending_block_context(&storage, 31337, offset)?;
                    let parent = ctx
                        .block_number
                        .checked_sub(1)
                        .ok_or_else(|| anyhow::anyhow!("missing parent"))?;
                    let sealed = storage
                        .replay_storage()
                        .get_context(parent)
                        .ok_or_else(|| anyhow::anyhow!("missing sealed context"))?;
                    anyhow::ensure!(
                        sealed.chain_id == 31337
                            && sealed.execution_version
                                == zksync_os_types::ExecutionVersion::V7 as u32,
                        "private chain context mismatch"
                    );
                    let mut state = storage.state_view_at(parent)?;
                    let mut preimages = state.clone();
                    let verified = zk_os_api::dev_frame::VerifiedLocalCall::parse(&raw, 31337)
                        .map_err(|_| anyhow::anyhow!("invalid private payment signature"))?;
                    anyhow::ensure!(
                        verified.claim().max_gas
                            <= crate::private_payments::tx_gas_limit(ctx.gas_limit),
                        "private call exceeds the block gas limit"
                    );
                    verified
                        .validate_resources(
                            ctx.eip1559_basefee,
                            ctx.native_price,
                            ctx.pubdata_price,
                        )
                        .map_err(|_| anyhow::anyhow!("private call exceeds its resource budget"))?;
                    verified
                        .authorize_from_storage(ctx.eip1559_basefee, &mut state, &mut preimages)
                        .map_err(|_| anyhow::anyhow!("private payment authorization failed"))?;
                    let tx = zksync_os_types::PrivatePayment::from_verified(&verified)
                        .map_err(anyhow::Error::msg)?;
                    let sender = tx.claimed_sender();
                    Ok(L2Transaction::new_unchecked(
                        L2Envelope::PrivatePayment(tx),
                        sender,
                    ))
                },
            )?;
            work.await
                .map_err(|_| EthSendRawTransactionError::InvalidTransactionSignature)?
                .map_err(|_| EthSendRawTransactionError::InvalidTransactionSignature)?
        } else {
            let transaction = L2Envelope::decode_2718(&mut tx_bytes.as_ref())
                .map_err(|_| EthSendRawTransactionError::FailedToDecodeSignedTransaction)?;
            transaction
                .try_into_recovered()
                .map_err(|_| EthSendRawTransactionError::InvalidTransactionSignature)?
        };
        let hash = *l2_tx.hash();
        if self.config.l2_tx_blacklist.contains(&hash) {
            return Err(EthSendRawTransactionError::BlacklistedTransaction);
        }
        if self.config.l2_signer_blacklist.contains(&l2_tx.signer()) {
            return Err(EthSendRawTransactionError::BlacklistedSigner);
        }
        // SYSCOIN: Cheap duplicate / local admission checks precede optional VM work.
        let compact_edge_da_candidate = self.is_compact_edge_da_admission_candidate(&l2_tx);
        if compact_edge_da_candidate || self.policy_client.is_some() {
            if self.mempool.contains(&hash) {
                return Err(PoolError::new(hash, PoolErrorKind::AlreadyImported).into());
            }
            self.mempool.validate_l2_transaction(l2_tx.clone()).await?;
        }
        let compact_edge_da_refs = if compact_edge_da_candidate {
            self.compact_edge_da_refs_after_cache_check(&l2_tx)?
        } else {
            None
        };

        if let Some(policy_client) = &self.policy_client {
            // `last_constructed_block_context` is None until the sequencer has
            // prepared its first block. In that startup window, fall back to a
            // synthesized pending block context derived from current state so
            // the policy is still consulted (block-build remains authoritative).
            // Copy the watch ref before the move so the future stays `Send`.
            let last_block_ctx = *self.last_constructed_block_context.borrow();
            let storage = self.storage.clone();
            let chain_id = self.chain_id;
            let block_timestamp_offset_seconds = self.config.block_timestamp_offset_seconds;
            let zk_tx: ZkTransaction = l2_tx.clone().into();
            let policy_client = policy_client.clone();
            // `spawn_blocking`: the body has blocking I/O and VM execution.
            //
            // TODO: dropping the outer future (RPC client disconnect) does not cancel
            // this task; admit and judge fire to completion. Era stops VM execution on
            // disconnect via a stop token embedded in the tracer and checked during
            // storage operations:
            // https://github.com/matter-labs/zksync-era/blob/main/core/lib/vm_executor/src/oneshot/mod.rs
            // To be worth implementing it would also need to cover `eth_call` and
            // `eth_estimateGas`, which currently run under `#[method(blocking)]`.
            // SYSCOIN: Keep the shared admission permit with the worker through caller cancellation.
            let sim = spawn_policy_simulation(&self.blocking_rpcs_semaphore, move || {
                let block_context = match last_block_ctx {
                    Some(block_context) => block_context,
                    None => build_pending_block_context(
                        &storage,
                        chain_id,
                        block_timestamp_offset_seconds,
                    )?,
                };
                let storage_view =
                    storage.state_at_block_number_or_latest(block_context.block_number)?;
                let mut policy_session = policy_client.session(AccessType::Write);
                let mut tracer = policy_session.paired_tracer();
                crate::sandbox::execute_with(
                    zk_tx,
                    block_context,
                    storage_view,
                    &mut tracer,
                    &mut policy_session,
                )
            })?
            .await
            .map_err(|err| EthSendRawTransactionError::JudgeSimFailed(err.into()))?
            .map_err(EthSendRawTransactionError::JudgeSimFailed)?;
            if matches!(sim, Err(InvalidTransaction::FilteredByValidator)) {
                return Err(EthSendRawTransactionError::PolicyDenied);
            }
            // Other sim errors (nonce, gas, etc.) are handled by the
            // mempool / block-build rejection paths.
        }
        if let Some(compact_edge_da_refs) = compact_edge_da_refs.as_ref() {
            self.verify_compact_edge_da_refs_available(compact_edge_da_refs)
                .await?;
        }
        {
            let _guard = MempoolLatencyGuard::new();
            // The gas rate limiter (when enabled) gates admission inside the mempool itself, so
            // every insertion path — this one and, once consensus lands, gossip — is covered by
            // the same gate. Its rejection is carried through `PoolError` and unpacked here into
            // the dedicated variant so `retryAfterMs` still reaches the caller.
            self.mempool
                .add_l2_transaction(l2_tx)
                .await
                .map_err(|err| match gas_rate_limit_retry_after(&err) {
                    Some(retry_after) => EthSendRawTransactionError::GasRateLimited { retry_after },
                    None => EthSendRawTransactionError::PoolError(err),
                })?;
        }
        Ok(hash)
    }

    pub async fn send_raw_transaction_impl(
        &self,
        tx_bytes: Bytes,
    ) -> Result<B256, EthSendRawTransactionError> {
        let hash = self.admit_to_local_mempool(&tx_bytes).await?;

        if let Some(tx_forwarder) = self.tx_forwarder.as_ref() {
            let forwarding_result = forward_with_cleanup(
                tx_forwarder.forward_raw_transaction(hash, &tx_bytes),
                || {
                    self.mempool
                        .remove_forwarding_rollback_transactions(vec![hash])
                },
                false,
            )
            .await;
            // We do not need to wait for pending transaction here, so it's safe to forget about it
            if let Err(err) = forwarding_result {
                tracing::debug!(%err, "forwarding error from main node back to user");
                // SYSCOIN: keep the EN mirror only when the main node definitely accepted the tx
                // or already knows it. Transport failures must not create EN-only pending state.
                if forwarding_error_indicates_main_node_already_knows_tx(&err) {
                    tracing::debug!(%err, %hash, "main node already knows forwarded transaction");
                    return Ok(hash);
                }
                return Err(err.into());
            }
        }

        Ok(hash)
    }
    // SYSCOIN: parse compact edge DA refs and reject cached misses before any non-local checks.
    fn compact_edge_da_refs_after_cache_check(
        &self,
        tx: &L2Transaction,
    ) -> Result<Option<Vec<String>>, EthSendRawTransactionError> {
        let Some(config) = self.config.edge_da_admission.as_ref() else {
            return Ok(None);
        };
        if !is_compact_edge_da_commit_target(tx.to(), config.commit_tx_target) {
            return Ok(None);
        }
        let Some(version_hashes) = compact_edge_da_refs_from_commit_calldata(tx.input())? else {
            return Ok(None);
        };
        self.edge_da_checks.reject_cached(&version_hashes)?;

        Ok(Some(version_hashes))
    }

    // SYSCOIN: verify compact edge DA refs emitted by chains settling to Gateway.
    async fn verify_compact_edge_da_refs_available(
        &self,
        version_hashes: &[String],
    ) -> Result<(), EthSendRawTransactionError> {
        let Some(config) = self.config.edge_da_admission.as_ref() else {
            return Ok(());
        };

        let client = self
            .edge_da_client
            .get_or_try_init(|| async {
                SyscoinClient::new(
                    &config.rpc_url,
                    &config.rpc_user,
                    &config.rpc_password,
                    &config.poda_url,
                    Some(config.request_timeout),
                    &config.wallet_name,
                )
                .map(Arc::new)
                .map_err(|err| {
                    EthSendRawTransactionError::EdgeDaAdmissionCheckFailed(format!(
                        "failed to create Bitcoin DA client: {err}"
                    ))
                })
            })
            .await?
            .clone();
        self.edge_da_checks
            .verify(
                version_hashes,
                config.max_concurrent_checks,
                |refs| async move {
                    client.blobs_exist(refs.iter()).await.map_err(|err| {
                        format!(
                            "failed to check Bitcoin DA availability for compact edge refs: {err}"
                        )
                    })
                },
            )
            .await
    }

    // SYSCOIN: use only cheap structural checks here so invalid raw txs cannot force DA parsing or
    // external Bitcoin DA calls before the mempool validator rejects them.
    fn is_compact_edge_da_admission_candidate(&self, tx: &L2Transaction) -> bool {
        let Some(config) = self.config.edge_da_admission.as_ref() else {
            return false;
        };
        is_compact_edge_da_commit_target(tx.to(), config.commit_tx_target)
            && has_compact_edge_da_commit_selector(tx.input())
    }

    pub async fn send_raw_transaction_sync_impl(
        &self,
        bytes: Bytes,
        max_wait_ms: Option<U256>,
    ) -> Result<ZkTransactionReceipt, EthSendRawTransactionSyncError> {
        let timeout_duration = if let Some(timeout_ms) = max_wait_ms {
            match timeout_ms.try_into() {
                Ok(timeout_u64) => {
                    let requested_timeout = Duration::from_millis(timeout_u64);
                    if requested_timeout > SEND_RAW_TRANSACTION_SYNC_MAX_TIMEOUT {
                        // Per EIP-7966 MUST use default timeout if user provided timeout is invalid
                        self.config.send_raw_transaction_sync_timeout
                    } else {
                        requested_timeout
                    }
                }
                Err(_) => {
                    // Per EIP-7966 MUST use default timeout if user provided timeout is invalid
                    self.config.send_raw_transaction_sync_timeout
                }
            }
        } else {
            self.config.send_raw_transaction_sync_timeout
        };

        // Subscribe before submission so the main-node wait below never misses the block.
        let mut block_rx = self.storage.block_subscriptions().subscribe_to_blocks();

        // Admit outside any deadline so a tight user budget can't leave half-admitted state.
        let tx_hash = self.admit_to_local_mempool(&bytes).await?;

        if let Some(forwarder) = self.tx_forwarder.as_ref() {
            // EN path. Main is the source of truth: forward the sync call and
            // return main's verdict (receipt, rejection, or timeout) directly.
            //
            // SYSCOIN: forward the caller's EIP-7966 timeout so EN callers see the same
            // bounded wait semantics as callers connected to the main node.
            //
            let forwarding_result = forward_with_cleanup(
                forwarder.forward_raw_transaction_sync(
                    tx_hash,
                    &bytes,
                    max_wait_ms,
                    timeout_duration,
                ),
                || {
                    self.mempool
                        .remove_forwarding_rollback_transactions(vec![tx_hash])
                },
                true,
            )
            .await;
            match forwarding_result {
                Ok(Some(receipt)) => return Ok(receipt),
                Ok(None) => {}
                Err(err) => {
                    tracing::debug!(%err, "sync transaction forwarding error back to user");
                    if let Some(RpcError::ErrorResp(payload)) = err.as_rpc_error()
                        && payload.code == EIP_7966_TIMEOUT_CODE
                    {
                        return Err(EthSendRawTransactionSyncError::Timeout(timeout_duration));
                    }
                    // SYSCOIN: if main already knows the tx, keep the local mirror and wait
                    // for the synced block/receipt just like a fresh forwarded sync send.
                    if forwarding_error_indicates_main_node_already_knows_tx(&err) {
                        tracing::debug!(
                            %err,
                            %tx_hash,
                            "main node already knows sync-forwarded transaction; waiting locally"
                        );
                    } else {
                        return Err(EthSendRawTransactionError::ForwardError(err).into());
                    }
                }
            }
        }

        // Main node: wait for the tx to land in a locally-applied block.
        tokio::time::timeout(timeout_duration, async {
            loop {
                let Ok(block) = block_rx.recv().await else {
                    // Channel closed or is lagging, this shouldn't happen in normal operation
                    tracing::warn!("block subscription closed while waiting for tx receipt");
                    return Err(EthSendRawTransactionSyncError::Timeout(timeout_duration));
                };

                let mut l2_to_l1_logs_before_this_tx = 0;
                for block_tx_hash in &block.block.body.transactions {
                    let Some(stored_tx) = block.transactions.get(block_tx_hash) else {
                        continue;
                    };
                    if *block_tx_hash == tx_hash {
                        return Ok(build_api_receipt(
                            tx_hash,
                            stored_tx.receipt.clone(),
                            &stored_tx.tx,
                            &stored_tx.meta,
                            l2_to_l1_logs_before_this_tx,
                        ));
                    }
                    l2_to_l1_logs_before_this_tx += stored_tx.receipt.l2_to_l1_logs().len() as u64;
                }

                if let Some(reason) = block.failed_transactions.get(&tx_hash) {
                    return Err(EthSendRawTransactionSyncError::RejectedDuringExecution(
                        reason.clone(),
                    ));
                }
            }
        })
        .await
        .map_err(|_| EthSendRawTransactionSyncError::Timeout(timeout_duration))?
    }
}

// SYSCOIN: only Gateway validator timelock commit transactions can carry compact edge DA refs.
fn is_compact_edge_da_commit_target(tx_to: Option<Address>, commit_tx_target: Address) -> bool {
    tx_to == Some(commit_tx_target)
}

// SYSCOIN: keep this deliberately cheap; full calldata decoding happens only after mempool
// validation for commit candidates.
fn has_compact_edge_da_commit_selector(input: &[u8]) -> bool {
    input.len() >= 4
        && (input[..4] == IExecutor::commitBatchesSharedBridgeCall::SELECTOR
            || input[..4] == IMultisigCommitter::commitBatchesMultisigCall::SELECTOR)
}

// SYSCOIN: parse Gateway child-chain commit calldata and return compact Bitcoin DA refs
// that must be finalized before admitting the tx to the Gateway mempool.
fn compact_edge_da_refs_from_commit_calldata(
    input: &[u8],
) -> Result<Option<Vec<String>>, EthSendRawTransactionError> {
    if !has_compact_edge_da_commit_selector(input) {
        return Ok(None);
    }

    let commit = CommitCalldata::decode(input).map_err(|err| {
        EthSendRawTransactionError::EdgeDaAdmissionCheckFailed(format!(
            "failed to decode compact edge DA commit calldata: {err}"
        ))
    })?;
    match commit.commit_batch_info.l2_da_commitment_scheme {
        DACommitmentScheme::BlobsZKsyncOS => {}
        scheme => {
            return Err(EthSendRawTransactionError::EdgeDaAdmissionCheckFailed(
                format!("unsupported child-chain DA commitment scheme for Gateway: {scheme:?}"),
            ));
        }
    }

    let operator_da_input = &commit.commit_batch_info.operator_da_input;
    let blob_hash_count = operator_da_input.len() / 32;
    if operator_da_input.is_empty()
        || !operator_da_input.len().is_multiple_of(32)
        || blob_hash_count > SYSCOIN_DA_MAX_BLOBS_PER_BATCH
    {
        return Err(EthSendRawTransactionError::EdgeDaAdmissionCheckFailed(
            format!(
                "compact edge DA operator input must be a non-empty array of at most {SYSCOIN_DA_MAX_BLOBS_PER_BATCH} 32-byte hashes"
            ),
        ));
    }
    let actual_commitment = keccak256(operator_da_input);
    if actual_commitment != commit.commit_batch_info.da_commitment {
        return Err(EthSendRawTransactionError::EdgeDaAdmissionCheckFailed(
            format!(
                "compact edge DA commitment mismatch: expected {}, got {}",
                commit.commit_batch_info.da_commitment, actual_commitment
            ),
        ));
    }

    Ok(Some(
        operator_da_input
            .as_chunks::<32>()
            .0
            .iter()
            .map(hex::encode)
            .collect(),
    ))
}

fn cached_unavailable_edge_da_ref(
    cache: &mut HashMap<String, Instant>,
    version_hashes: &[String],
    now: Instant,
) -> Option<String> {
    for version_hash in version_hashes {
        let Some(expires_at) = cache.get(version_hash).copied() else {
            continue;
        };
        if expires_at > now {
            return Some(version_hash.clone());
        }
        cache.remove(version_hash);
    }
    None
}

fn remember_unavailable_edge_da_refs_in_cache<'a>(
    cache: &mut HashMap<String, Instant>,
    version_hashes: impl IntoIterator<Item = &'a str>,
    now: Instant,
    expires_at: Instant,
) {
    let mut pruned_expired_entries = false;
    for version_hash in version_hashes {
        if !cache.contains_key(version_hash)
            && cache.len() >= SYSCOIN_EDGE_DA_UNAVAILABLE_REF_CACHE_MAX_ENTRIES
        {
            if !pruned_expired_entries {
                cache.retain(|_, expires_at| *expires_at > now);
                pruned_expired_entries = true;
            }
            if cache.len() >= SYSCOIN_EDGE_DA_UNAVAILABLE_REF_CACHE_MAX_ENTRIES {
                tracing::debug!(
                    version_hash,
                    cache_len = cache.len(),
                    "edge DA unavailable ref cache is full; skipping new entry"
                );
                continue;
            }
        }
        cache.insert(version_hash.to_owned(), expires_at);
    }
}

// SYSCOIN: forwarding can fail after local mempool insertion. Keep the local mirror only when main
// definitely accepted the tx or reports it already known; otherwise rollback so EN pending state
// cannot advance independently of the sequencer.
fn forwarding_error_should_rollback_local_tx(err: &TxForwardError) -> bool {
    match err {
        TxForwardError::Rpc(RpcError::ErrorResp(_)) => {
            !forwarding_error_indicates_main_node_already_knows_tx(err)
        }
        TxForwardError::Rpc(
            RpcError::SerError(_) | RpcError::UnsupportedFeature(_) | RpcError::LocalUsageError(_),
        )
        | TxForwardError::NoKnownLeader
        | TxForwardError::NoProvider(_)
        | TxForwardError::Timeout { .. } => true,
        TxForwardError::Rpc(
            RpcError::Transport(_) | RpcError::NullResp | RpcError::DeserError { .. },
        ) => true,
    }
}

fn forwarding_error_indicates_main_node_already_knows_tx(err: &TxForwardError) -> bool {
    let Some(payload) = err
        .as_rpc_error()
        .and_then(|rpc_err| rpc_err.as_error_resp())
    else {
        return false;
    };
    contains_known_transaction_error(payload.message.as_ref())
        || payload
            .data
            .as_ref()
            .is_some_and(|data| contains_known_transaction_error(data.get()))
}

fn contains_known_transaction_error(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    message.contains("already known")
        || message.contains("already imported")
        || message.contains("already in the pool")
        || message.contains("transaction already")
        || message.trim_start().starts_with("known transaction")
}

/// Error types returned by `eth_sendRawTransaction` implementation
#[derive(Debug, thiserror::Error)]
pub enum EthSendRawTransactionError {
    /// When decoding a signed transaction fails
    #[error("failed to decode signed transaction")]
    FailedToDecodeSignedTransaction,
    /// When the transaction signature is invalid
    #[error("invalid transaction signature")]
    InvalidTransactionSignature,
    /// When the node is not accepting new transactions
    #[error("{}", .0.iter().map(|r| r.to_string()).collect::<Vec<_>>().join("; "))]
    NotAcceptingTransactions(Vec<NotAcceptingReason>),
    #[error("ordinary fixture block capacity exhausted or reserved by pending transactions")]
    PrivateFixtureCapacity,
    /// Errors related to the transaction pool
    #[error(transparent)]
    PoolError(#[from] PoolError),
    /// Error while forwarding transaction
    #[error(transparent)]
    ForwardError(#[from] TxForwardError),
    #[error("Signer is blacklisted")]
    BlacklistedSigner,
    #[error("Transaction is blacklisted")]
    BlacklistedTransaction,
    #[error("compact edge DA admission check failed: {0}")]
    EdgeDaAdmissionCheckFailed(String),
    #[error("compact edge DA admission is busy")]
    EdgeDaAdmissionBusy,
    /// The executed-gas rate limiter is exhausted; retriable.
    #[error(
        "transaction gas rate limit exceeded: node is at capacity, retry in ~{}ms",
        .retry_after.as_millis()
    )]
    GasRateLimited { retry_after: Duration },
    /// Policy service rejected the transaction.
    #[error("transaction denied by policy service")]
    PolicyDenied,
    /// SYSCOIN: Retriable local capacity outcome; no policy worker has been queued.
    #[error("policy simulation service is busy")]
    PolicySimulationBusy,
    /// Local simulation for the RPC-side judge call failed for an internal
    /// reason (storage error, etc.). Clean tx rejections fall through and
    /// surface via the mempool / block-build paths instead.
    #[error("failed to simulate transaction: {0}")]
    JudgeSimFailed(#[source] anyhow::Error),
}

impl From<&EthSendRawTransactionError> for TxRejectionReason {
    fn from(err: &EthSendRawTransactionError) -> Self {
        match err {
            EthSendRawTransactionError::FailedToDecodeSignedTransaction => Self::DecodeFailed,
            EthSendRawTransactionError::InvalidTransactionSignature => Self::InvalidSignature,
            EthSendRawTransactionError::NotAcceptingTransactions(_)
            | EthSendRawTransactionError::PrivateFixtureCapacity => Self::NotAccepting,
            EthSendRawTransactionError::BlacklistedSigner => Self::BlacklistedSigner,
            EthSendRawTransactionError::BlacklistedTransaction => Self::BlacklistedTransaction,
            EthSendRawTransactionError::EdgeDaAdmissionCheckFailed(_)
            | EthSendRawTransactionError::EdgeDaAdmissionBusy => Self::PoolOther,
            EthSendRawTransactionError::GasRateLimited { .. } => Self::GasRateLimited,
            EthSendRawTransactionError::ForwardError(err) => match err {
                TxForwardError::Rpc(RpcError::ErrorResp(_)) => Self::ForwardRejected,
                _ => Self::ForwardTransportError,
            },
            EthSendRawTransactionError::PoolError(pool_err) => Self::from(&pool_err.kind),
            EthSendRawTransactionError::PolicyDenied => Self::PolicyDenied,
            // SYSCOIN: Local capacity contention is not a policy rejection verdict.
            EthSendRawTransactionError::PolicySimulationBusy => Self::PoolOther,
            EthSendRawTransactionError::JudgeSimFailed(_) => Self::JudgeSimFailed,
        }
    }
}

impl From<&PoolErrorKind> for TxRejectionReason {
    fn from(kind: &PoolErrorKind) -> Self {
        match kind {
            PoolErrorKind::AlreadyImported => Self::PoolAlreadyImported,
            PoolErrorKind::ReplacementUnderpriced => Self::PoolReplacementUnderpriced,
            PoolErrorKind::FeeCapBelowMinimumProtocolFeeCap(_) => Self::PoolFeeCapBelowMinimum,
            PoolErrorKind::SpammerExceededCapacity(_) => Self::PoolSpammerExceededCapacity,
            PoolErrorKind::DiscardedOnInsert => Self::PoolDiscardedOnInsert,
            PoolErrorKind::ExistingConflictingTransactionType(_, _) => Self::PoolConflictingTxType,
            PoolErrorKind::InvalidTransaction(invalid) => Self::from(invalid),
            PoolErrorKind::Other(_) => Self::PoolOther,
        }
    }
}

impl From<&InvalidPoolTransactionError> for TxRejectionReason {
    fn from(err: &InvalidPoolTransactionError) -> Self {
        match err {
            InvalidPoolTransactionError::Consensus(_) => Self::PoolConsensusError,
            InvalidPoolTransactionError::ExceedsGasLimit(_, _) => Self::PoolExceedsGasLimit,
            InvalidPoolTransactionError::MaxTxGasLimitExceeded(_, _) => {
                Self::PoolMaxTxGasLimitExceeded
            }
            InvalidPoolTransactionError::ExceedsFeeCap { .. } => Self::PoolExceedsFeeCap,
            InvalidPoolTransactionError::ExceedsMaxInitCodeSize(_, _) => {
                Self::PoolExceedsMaxInitCodeSize
            }
            InvalidPoolTransactionError::OversizedData { .. } => Self::PoolOversizedData,
            InvalidPoolTransactionError::Underpriced => Self::PoolUnderpriced,
            InvalidPoolTransactionError::Overdraft { .. } => Self::PoolOverdraft,
            InvalidPoolTransactionError::Eip2681 => Self::PoolNonceOverflow,
            InvalidPoolTransactionError::Eip4844(_) => Self::PoolEip4844Error,
            InvalidPoolTransactionError::Eip7702(_) => Self::PoolEip7702Error,
            InvalidPoolTransactionError::Other(_) => Self::PoolOther,
            InvalidPoolTransactionError::IntrinsicGasTooLow => Self::PoolIntrinsicGasTooLow,
            InvalidPoolTransactionError::PriorityFeeBelowMinimum { .. } => {
                Self::PoolPriorityFeeBelowMinimum
            }
        }
    }
}

/// Error types returned by `eth_sendRawTransactionSync` implementation
#[derive(Debug, thiserror::Error)]
pub enum EthSendRawTransactionSyncError {
    /// Regular `eth_sendRawTransaction` errors
    #[error(transparent)]
    Regular(#[from] EthSendRawTransactionError),
    /// Timeout while waiting for transaction receipt.
    #[error("The transaction was added to the mempool but wasn't processed within {0:?}.")]
    Timeout(Duration),
    /// VM rejected the tx during block building. It will not be mined.
    #[error("transaction rejected during execution: {0}")]
    RejectedDuringExecution(InvalidTransaction),
}

/// Records mempool insertion latency on drop, capturing errors and async cancellations.
struct MempoolLatencyGuard(Instant);

impl MempoolLatencyGuard {
    fn new() -> Self {
        Self(Instant::now())
    }
}

impl Drop for MempoolLatencyGuard {
    fn drop(&mut self) {
        TX_SUBMISSION.mempool_latency.observe(self.0.elapsed());
    }
}

/// Records forwarding latency on drop, capturing errors and async cancellations.
struct ForwardingLatencyGuard(Instant);

impl ForwardingLatencyGuard {
    fn new() -> Self {
        Self(Instant::now())
    }
}

impl Drop for ForwardingLatencyGuard {
    fn drop(&mut self) {
        TX_SUBMISSION.forwarding_latency.observe(self.0.elapsed());
    }
}

/// Own the post-admission cleanup across the complete forwarding await. Dropping either
/// handler future removes its local mirror; only a definite acceptance keeps it. An EIP-7966
/// timeout means accepted-but-pending only for the synchronous RPC method.
async fn forward_with_cleanup<T>(
    forward: impl Future<Output = Result<T, TxForwardError>>,
    rollback: impl FnOnce(),
    preserve_sync_timeout: bool,
) -> Result<T, TxForwardError> {
    let mut cleanup = RemoveOnDrop(Some(rollback));
    let _latency = ForwardingLatencyGuard::new();
    let result = forward.await;
    let keep_local = match &result {
        Ok(_) => true,
        Err(err) => {
            !forwarding_error_should_rollback_local_tx(err)
                || (preserve_sync_timeout
                    && err
                        .as_rpc_error()
                        .and_then(RpcError::as_error_resp)
                        .is_some_and(|payload| payload.code == EIP_7966_TIMEOUT_CODE))
        }
    };
    if keep_local {
        drop(cleanup.0.take());
    }
    result
}

struct RemoveOnDrop<F: FnOnce()>(Option<F>);

impl<F: FnOnce()> Drop for RemoveOnDrop<F> {
    fn drop(&mut self) {
        if let Some(rollback) = self.0.take() {
            rollback();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::transports::TransportErrorKind;
    use zksync_os_contract_interface::calldata::encode_commit_batch_data;
    use zksync_os_contract_interface::models::{CommitBatchInfo, StoredBatchInfo};

    fn dummy_stored_batch_info() -> StoredBatchInfo {
        StoredBatchInfo {
            batch_number: 0,
            state_commitment: B256::ZERO,
            number_of_layer1_txs: 0,
            priority_operations_hash: B256::ZERO,
            dependency_roots_rolling_hash: B256::ZERO,
            l2_to_l1_logs_root_hash: B256::ZERO,
            commitment: B256::ZERO,
            last_block_timestamp: Some(0),
        }
    }

    fn dummy_commit_batch_info(
        scheme: DACommitmentScheme,
        da_commitment: B256,
        operator_da_input: Vec<u8>,
    ) -> CommitBatchInfo {
        CommitBatchInfo {
            batch_number: 1,
            new_state_commitment: B256::ZERO,
            number_of_layer1_txs: 0,
            number_of_layer2_txs: 0,
            priority_operations_hash: B256::ZERO,
            dependency_roots_rolling_hash: B256::ZERO,
            l2_to_l1_logs_root_hash: B256::ZERO,
            l2_da_commitment_scheme: scheme,
            da_commitment,
            first_block_timestamp: 1,
            first_block_number: Some(1),
            last_block_timestamp: 1,
            last_block_number: Some(1),
            chain_id: 1,
            operator_da_input,
            edge_da_refs_input: Vec::new(),
            edge_da_refs_root: B256::ZERO,
            sl_chain_id: 1,
        }
    }

    fn commit_call_data(commit_info: CommitBatchInfo) -> Vec<u8> {
        let commit_data = encode_commit_batch_data(&dummy_stored_batch_info(), commit_info, 32);
        IExecutor::commitBatchesSharedBridgeCall {
            _chainAddress: Address::ZERO,
            _processFrom: U256::ZERO,
            _processTo: U256::from(1),
            _commitData: Bytes::from(commit_data),
        }
        .abi_encode()
    }

    fn multisig_commit_call_data(commit_info: CommitBatchInfo) -> Vec<u8> {
        let commit_data = encode_commit_batch_data(&dummy_stored_batch_info(), commit_info, 32);
        IMultisigCommitter::commitBatchesMultisigCall {
            chainAddress: Address::ZERO,
            _processBatchFrom: U256::ZERO,
            _processBatchTo: U256::from(1),
            _batchData: Bytes::from(commit_data),
            signers: Vec::new(),
            signatures: Vec::new(),
        }
        .abi_encode()
    }

    #[test]
    fn compact_edge_da_guard_only_routes_target_validator_timelock() {
        let validator_timelock = Address::repeat_byte(0x11);
        assert!(is_compact_edge_da_commit_target(
            Some(validator_timelock),
            validator_timelock
        ));
        assert!(!is_compact_edge_da_commit_target(
            Some(Address::repeat_byte(0x22)),
            validator_timelock
        ));
        assert!(!is_compact_edge_da_commit_target(None, validator_timelock));
    }

    #[test]
    fn compact_edge_da_refs_extracts_blob_hashes() {
        let mut operator_da_input = vec![0x11; 32];
        operator_da_input.extend([0x22; 32]);
        let expected = vec![hex::encode([0x11; 32]), hex::encode([0x22; 32])];
        let input = commit_call_data(dummy_commit_batch_info(
            DACommitmentScheme::BlobsZKsyncOS,
            keccak256(&operator_da_input),
            operator_da_input,
        ));

        let refs = compact_edge_da_refs_from_commit_calldata(&input)
            .unwrap()
            .unwrap();

        assert_eq!(refs, expected);
    }

    #[test]
    fn compact_edge_da_refs_extracts_multisig_commit_blob_hashes() {
        let operator_da_input = vec![0x33; 32];
        let expected = vec![hex::encode([0x33; 32])];
        let input = multisig_commit_call_data(dummy_commit_batch_info(
            DACommitmentScheme::BlobsZKsyncOS,
            keccak256(&operator_da_input),
            operator_da_input,
        ));

        let refs = compact_edge_da_refs_from_commit_calldata(&input)
            .unwrap()
            .unwrap();

        assert_eq!(refs, expected);
    }

    #[test]
    fn compact_edge_da_refs_rejects_empty_multisig_batch_data() {
        let input = IMultisigCommitter::commitBatchesMultisigCall {
            chainAddress: Address::ZERO,
            _processBatchFrom: U256::ZERO,
            _processBatchTo: U256::from(1),
            _batchData: Bytes::new(),
            signers: Vec::new(),
            signatures: Vec::new(),
        }
        .abi_encode();

        let err = compact_edge_da_refs_from_commit_calldata(&input).unwrap_err();

        assert!(err.to_string().contains("commit data is empty"));
    }

    #[test]
    fn compact_edge_da_refs_rejects_validium() {
        let input = commit_call_data(dummy_commit_batch_info(
            DACommitmentScheme::EmptyNoDA,
            B256::ZERO,
            vec![0; 32],
        ));

        let err = compact_edge_da_refs_from_commit_calldata(&input).unwrap_err();

        assert!(
            err.to_string()
                .contains("unsupported child-chain DA commitment scheme")
        );
    }

    #[test]
    fn compact_edge_da_refs_rejects_unsupported_scheme() {
        let input = commit_call_data(dummy_commit_batch_info(
            DACommitmentScheme::BlobsAndPubdataKeccak256,
            B256::ZERO,
            Vec::new(),
        ));

        let err = compact_edge_da_refs_from_commit_calldata(&input).unwrap_err();

        assert!(
            err.to_string()
                .contains("unsupported child-chain DA commitment scheme")
        );
    }

    #[test]
    fn compact_edge_da_refs_rejects_commitment_mismatch() {
        let input = commit_call_data(dummy_commit_batch_info(
            DACommitmentScheme::BlobsZKsyncOS,
            B256::ZERO,
            vec![0x11; 32],
        ));

        let err = compact_edge_da_refs_from_commit_calldata(&input).unwrap_err();

        assert!(
            err.to_string()
                .contains("compact edge DA commitment mismatch")
        );
    }

    #[test]
    fn compact_edge_da_refs_rejects_oversized_hash_array() {
        let operator_da_input = vec![0x11; 32 * (SYSCOIN_DA_MAX_BLOBS_PER_BATCH + 1)];
        let input = commit_call_data(dummy_commit_batch_info(
            DACommitmentScheme::BlobsZKsyncOS,
            keccak256(&operator_da_input),
            operator_da_input,
        ));

        let err = compact_edge_da_refs_from_commit_calldata(&input).unwrap_err();

        assert!(err.to_string().contains("at most 32 32-byte hashes"));
    }

    #[tokio::test]
    async fn duplicate_da_checks_share_a_full_slot_and_preserve_each_commit_order() {
        let checks = Arc::new(EdgeDaChecks::default());
        let (finish, released) = tokio::sync::oneshot::channel();
        let first_refs = vec!["a".to_owned(), "b".to_owned(), "a".to_owned()];
        let second_refs = vec!["b".to_owned(), "a".to_owned()];
        let mut first = Box::pin(checks.verify(&first_refs, 1, |refs| async move {
            assert_eq!(&*refs, ["a", "b"]);
            released.await.unwrap();
            Ok(vec![true, false])
        }));
        assert!(futures::poll!(first.as_mut()).is_pending());
        let mut second = Box::pin(checks.verify(&second_refs, 1, |_| async {
            panic!("identical DA refs started another lookup")
        }));
        assert!(futures::poll!(second.as_mut()).is_pending());
        let busy = checks
            .verify(&["c".to_owned()], 1, |_| async {
                panic!("distinct lookup started without capacity")
            })
            .await
            .unwrap_err();
        assert!(matches!(
            busy,
            EthSendRawTransactionError::EdgeDaAdmissionBusy
        ));

        finish.send(()).unwrap();
        assert!(first.await.unwrap_err().to_string().contains("ref 1 (b)"));
        assert!(second.await.unwrap_err().to_string().contains("ref 0 (b)"));
        assert!(checks.reject_cached(&second_refs).is_err());
        checks
            .verify(&["a".to_owned()], 1, |_| async { Ok(vec![true]) })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn da_lookup_cancellation_errors_and_completion_release_capacity() {
        let checks = Arc::new(EdgeDaChecks::default());
        let refs = vec!["a".to_owned()];
        let (finish, released) = tokio::sync::oneshot::channel();
        let mut first = Box::pin(checks.verify(&refs, 1, |_| async move {
            released.await.unwrap();
            Err("backend unavailable".into())
        }));
        assert!(futures::poll!(first.as_mut()).is_pending());
        let mut duplicate = Box::pin(checks.verify(&refs, 1, |_| async {
            panic!("disconnected caller restarted a shared DA lookup")
        }));
        assert!(futures::poll!(duplicate.as_mut()).is_pending());
        drop(first);
        finish.send(()).unwrap();
        assert!(
            duplicate
                .await
                .unwrap_err()
                .to_string()
                .contains("backend unavailable")
        );

        let (finish, released) = tokio::sync::oneshot::channel();
        let mut last = Box::pin(checks.verify(&refs, 1, |_| async move {
            released.await.unwrap();
            Ok(vec![true])
        }));
        assert!(futures::poll!(last.as_mut()).is_pending());
        drop(last);
        assert!(finish.send(()).is_err());
        checks
            .verify(&refs, 1, |_| async { Ok(vec![true]) })
            .await
            .unwrap();
        let err = checks
            .verify(&refs, 1, |_| async { Ok(vec![]) })
            .await
            .unwrap_err();
        assert!(err.to_string().contains("response length mismatch"));
    }

    #[test]
    fn edge_da_unavailable_cache_is_capacity_bounded() {
        let now = Instant::now();
        let expires_at = now + SYSCOIN_EDGE_DA_UNAVAILABLE_REF_CACHE_TTL;
        let mut cache = HashMap::new();
        let hashes: Vec<_> = (0..(SYSCOIN_EDGE_DA_UNAVAILABLE_REF_CACHE_MAX_ENTRIES + 32))
            .map(|idx| format!("{idx:064x}"))
            .collect();

        remember_unavailable_edge_da_refs_in_cache(
            &mut cache,
            hashes.iter().map(String::as_str),
            now,
            expires_at,
        );

        assert_eq!(
            cache.len(),
            SYSCOIN_EDGE_DA_UNAVAILABLE_REF_CACHE_MAX_ENTRIES
        );
    }

    #[test]
    fn edge_da_unavailable_cache_removes_expired_queried_refs() {
        let now = Instant::now();
        let expired_hash = hex::encode([0x11; 32]);
        let live_hash = hex::encode([0x22; 32]);
        let mut cache = HashMap::from([
            (expired_hash.clone(), now - Duration::from_secs(1)),
            (
                live_hash.clone(),
                now + SYSCOIN_EDGE_DA_UNAVAILABLE_REF_CACHE_TTL,
            ),
        ]);

        assert_eq!(
            cached_unavailable_edge_da_ref(&mut cache, std::slice::from_ref(&expired_hash), now),
            None
        );
        assert!(!cache.contains_key(&expired_hash));
        assert_eq!(
            cached_unavailable_edge_da_ref(&mut cache, std::slice::from_ref(&live_hash), now),
            Some(live_hash)
        );
    }

    #[test]
    fn forwarding_duplicate_errors_are_known_transaction_errors() {
        assert!(contains_known_transaction_error("already known"));
        assert!(contains_known_transaction_error(
            "transaction already imported"
        ));
        assert!(contains_known_transaction_error(
            "transaction already in the pool"
        ));
        assert!(contains_known_transaction_error(
            "transaction already exists"
        ));
        assert!(contains_known_transaction_error(
            "known transaction: 0x1234"
        ));
        assert!(!contains_known_transaction_error("nonce too low"));
        assert!(!contains_known_transaction_error(
            "unknown transaction type"
        ));
    }

    #[test]
    fn forwarding_ambiguous_errors_rollback_local_tx() {
        let null_response = TxForwardError::Rpc(RpcError::<TransportErrorKind>::NullResp);

        assert!(forwarding_error_should_rollback_local_tx(&null_response));
        let deadline = TxForwardError::Timeout {
            tx_hash: B256::ZERO,
        };
        assert!(forwarding_error_should_rollback_local_tx(&deadline));
        assert!(!forwarding_error_indicates_main_node_already_knows_tx(
            &deadline
        ));
    }

    #[derive(Default)]
    struct ForwardingMirror {
        pending: std::collections::HashSet<B256>,
        rollbacks: Vec<B256>,
    }

    fn admitted_mirror(hash: B256) -> Arc<Mutex<ForwardingMirror>> {
        Arc::new(Mutex::new(ForwardingMirror {
            pending: [hash].into(),
            rollbacks: Vec::new(),
        }))
    }

    fn mirror_rollback(mirror: Arc<Mutex<ForwardingMirror>>, hash: B256) -> impl FnOnce() {
        move || {
            let mut mirror = mirror.lock().unwrap();
            assert!(mirror.pending.remove(&hash));
            mirror.rollbacks.push(hash);
        }
    }

    fn remote_forwarding_error(code: i64, message: &str) -> TxForwardError {
        TxForwardError::Rpc(RpcError::ErrorResp(
            serde_json::from_value(serde_json::json!({"code": code, "message": message})).unwrap(),
        ))
    }

    #[tokio::test]
    async fn forwarding_deadline_rolls_back_admitted_mirror_once_for_both_handlers() {
        for sync in [false, true] {
            let hash = B256::repeat_byte(1);
            let mirror = admitted_mirror(hash);
            let result = forward_with_cleanup(
                async {
                    tokio::time::timeout(
                        Duration::from_millis(1),
                        std::future::pending::<Result<(), TxForwardError>>(),
                    )
                    .await
                    .map_err(|_| TxForwardError::Timeout { tx_hash: hash })?
                },
                mirror_rollback(mirror.clone(), hash),
                sync,
            )
            .await;
            assert!(matches!(result, Err(TxForwardError::Timeout { tx_hash }) if tx_hash == hash));
            let mirror = mirror.lock().unwrap();
            assert!(mirror.pending.is_empty());
            assert_eq!(mirror.rollbacks, [hash]);
        }
    }

    #[tokio::test]
    async fn forwarding_cancellation_rolls_back_admitted_mirror_once_for_both_handlers() {
        for sync in [false, true] {
            let hash = B256::repeat_byte(2);
            let mirror = admitted_mirror(hash);
            let (started, received) = tokio::sync::oneshot::channel();
            let forward = async move {
                started.send(()).unwrap();
                std::future::pending::<Result<(), TxForwardError>>().await
            };
            let call = tokio::spawn(forward_with_cleanup(
                forward,
                mirror_rollback(mirror.clone(), hash),
                sync,
            ));
            received.await.unwrap();
            assert!(mirror.lock().unwrap().pending.contains(&hash));
            call.abort();
            assert!(call.await.unwrap_err().is_cancelled());
            let mirror = mirror.lock().unwrap();
            assert!(mirror.pending.is_empty());
            assert_eq!(mirror.rollbacks, [hash]);
        }
    }

    #[tokio::test]
    async fn forwarding_success_and_already_known_keep_admitted_mirror() {
        for sync in [false, true] {
            for result in [
                Ok(()),
                Err(remote_forwarding_error(-32000, "already known")),
            ] {
                let hash = B256::repeat_byte(3);
                let mirror = admitted_mirror(hash);
                let was_success = result.is_ok();
                let result = forward_with_cleanup(
                    std::future::ready(result),
                    mirror_rollback(mirror.clone(), hash),
                    sync,
                )
                .await;
                assert_eq!(result.is_ok(), was_success);
                let mirror = mirror.lock().unwrap();
                assert!(mirror.pending.contains(&hash));
                assert!(mirror.rollbacks.is_empty());
            }
        }
    }

    #[tokio::test]
    async fn remote_receipt_timeout_keeps_mirror_only_for_sync_handler() {
        for sync in [false, true] {
            let hash = B256::repeat_byte(4);
            let mirror = admitted_mirror(hash);
            let result = forward_with_cleanup(
                std::future::ready(Err::<(), _>(remote_forwarding_error(
                    EIP_7966_TIMEOUT_CODE,
                    "receipt wait expired",
                ))),
                mirror_rollback(mirror.clone(), hash),
                sync,
            )
            .await;
            assert_eq!(
                result
                    .unwrap_err()
                    .as_rpc_error()
                    .unwrap()
                    .as_error_resp()
                    .unwrap()
                    .code,
                EIP_7966_TIMEOUT_CODE
            );
            let mirror = mirror.lock().unwrap();
            assert_eq!(mirror.pending.contains(&hash), sync);
            assert_eq!(mirror.rollbacks.len(), usize::from(!sync));
        }
    }

    #[tokio::test]
    async fn policy_worker_owns_shared_permit_after_caller_drop() {
        // SYSCOIN: Caller cancellation cannot release a running worker's budget.
        let budget = Arc::new(Semaphore::new(1));
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (finish_tx, finish_rx) = std::sync::mpsc::channel();
        let worker = spawn_policy_simulation(&budget, move || {
            started_tx.send(()).unwrap();
            finish_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        })
        .unwrap();
        started_rx.await.unwrap();
        drop(worker); // RPC cancellation detaches an already-running worker.
        assert_eq!(budget.available_permits(), 0);
        assert!(matches!(
            spawn_policy_simulation(&budget, || ()),
            Err(EthSendRawTransactionError::PolicySimulationBusy)
        ));
        let waiting = budget.clone().acquire_owned();
        finish_tx.send(()).unwrap();
        let returned = tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .unwrap()
            .unwrap();
        drop(returned);
        let worker = spawn_policy_simulation(&budget, || 7).unwrap();
        assert_eq!(worker.await.unwrap(), 7);
        assert_eq!(budget.available_permits(), 1);
    }

    #[tokio::test]
    async fn policy_worker_panic_releases_shared_permit() {
        // SYSCOIN: Unwinding releases the reservation just like ordinary completion.
        let budget = Arc::new(Semaphore::new(1));
        let worker = spawn_policy_simulation(&budget, || panic!("bounded test worker")).unwrap();
        assert!(worker.await.unwrap_err().is_panic());
        assert_eq!(budget.available_permits(), 1);
    }

    #[test]
    fn queued_policy_worker_keeps_its_reservation_when_caller_drops() {
        // SYSCOIN: Even a queued blocking worker retains its bounded reservation.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let (started_tx, started_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let blocker = tokio::task::spawn_blocking(move || {
                started_tx.send(()).unwrap();
                release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            });
            started_rx.await.unwrap();
            let budget = Arc::new(Semaphore::new(1));
            let worker = spawn_policy_simulation(&budget, || ()).unwrap();
            drop(worker);
            assert_eq!(budget.available_permits(), 0);
            assert!(matches!(
                spawn_policy_simulation(&budget, || ()),
                Err(EthSendRawTransactionError::PolicySimulationBusy)
            ));
            release_tx.send(()).unwrap();
            blocker.await.unwrap();
            let returned =
                tokio::time::timeout(Duration::from_secs(5), budget.clone().acquire_owned())
                    .await
                    .unwrap()
                    .unwrap();
            drop(returned);
            assert_eq!(budget.available_permits(), 1);
        });
    }
}
