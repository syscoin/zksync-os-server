use crate::eth_call_handler::pending_context;
use crate::eth_impl::build_api_receipt;
use crate::metrics::{TX_SUBMISSION, TxRejectionReason};
use crate::tx_forwarder::{TxForwardError, TxForwarder};
use crate::{ReadRpcStorage, RpcConfig};
use alloy::consensus::transaction::SignerRecoverable;
use alloy::eips::Decodable2718;
use alloy::primitives::{B256, Bytes, U256};
use alloy::transports::RpcError;
use std::time::{Duration, Instant};
use tokio::sync::watch;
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

/// Maximum user provided timeout for `eth_sendRawTransactionSync`. Chosen liberally as waiting is
/// inexpensive.
const SEND_RAW_TRANSACTION_SYNC_MAX_TIMEOUT: Duration = Duration::from_secs(30);

/// JSON-RPC error code used by EIP-7966 to signal a sync-send timeout.
const EIP_7966_TIMEOUT_CODE: i64 = 4;

/// Handles transactions received in API
pub struct TxHandler<RpcStorage, Mempool> {
    config: RpcConfig,
    storage: RpcStorage,
    frame_profile: zk_os_api_0_5_6::frame_profile::FrameProfile,
    chain_id: u64,
    mempool: Mempool,
    acceptance_state: watch::Receiver<TransactionAcceptanceState>,
    tx_forwarder: Option<TxForwarder>,
    fixture_insertion: tokio::sync::Mutex<()>,
    private_verification: crate::frame_admission_queue::FrameAdmissionQueue,
    /// Optional policy client. When set, each incoming tx is simulated
    /// once with the validator wired in (admit + judge inline). Spares
    /// clients a `pending → no receipt` poll loop on a stable deny.
    /// Block-build remains authoritative.
    policy_client: Option<PolicyClient>,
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
        frame_profile: zk_os_api_0_5_6::frame_profile::FrameProfile,
        chain_id: u64,
        mempool: Mempool,
        acceptance_state: watch::Receiver<TransactionAcceptanceState>,
        tx_forwarder: Option<TxForwarder>,
        policy_client: Option<PolicyClient>,
        last_constructed_block_context: watch::Receiver<Option<BlockContext>>,
    ) -> Self {
        let private_verification =
            crate::frame_admission_queue::FrameAdmissionQueue::new(config.max_request_size_bytes());
        Self {
            config,
            storage,
            frame_profile,
            chain_id,
            mempool,
            acceptance_state,
            tx_forwarder,
            fixture_insertion: Default::default(),
            private_verification,
            policy_client,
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

        // Sample pending before height: the fixture publishes the applied head before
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

        let (l2_tx, frame_admission, frame_lease) = if tx_bytes.first() == Some(&6) {
            use zk_os_api_0_5_6::frame_profile::{FrameProfile, ZKSYS_CHAIN_ID};
            let chain_id = self.chain_id;
            let genesis = match (chain_id, self.config.local_private_payments_genesis) {
                (ZKSYS_CHAIN_ID, None)
                    if self.frame_profile == FrameProfile::Canonical
                        && self.config.ordinary_fixture_max_blocks.is_none() =>
                {
                    None
                }
                (31337, Some(root))
                    if self.tx_forwarder.is_none()
                        && self
                            .config
                            .address
                            .parse::<std::net::SocketAddr>()
                            .is_ok_and(|addr| addr.ip().is_loopback()) =>
                {
                    Some(root)
                }
                _ => return Err(EthSendRawTransactionError::FailedToDecodeSignedTransaction),
            };
            let selected_profile = self.frame_profile;
            let fixture = self.config.ordinary_fixture_max_blocks.is_some();
            let raw = tx_bytes.clone();
            let storage = self.storage.clone();
            let permit = self
                .private_verification
                .acquire(raw.len())
                .await
                .map_err(|_| EthSendRawTransactionError::PrivateVerificationBusy)?;
            let lease = permit.lease();
            // Select the parent only after waiting for a worker. The permit
            // remains owned by the blocking work if the RPC caller disconnects.
            let prepared = *self.last_constructed_block_context.borrow();
            let work = tokio::task::spawn_blocking(move || -> anyhow::Result<(L2Transaction, Option<zksync_os_multivm::AdmittedFrame>)> {
                let _permit = permit.start();
                use zk_os_api_0_5_6::frame_profile::{self, FrameProfile};
                use zksync_os_interface::traits::ReadStorage as _;
                // Public registration is checked when the listener starts. The parent's
                // marker must still select that immutable profile on every send.
                let genesis_profile = match genesis {
                    Some(root) => crate::private_payments::checked_genesis(chain_id, &storage, root)?,
                    None => FrameProfile::Canonical,
                };
                let ctx = if fixture {
                    crate::ordinary_fixture_context(storage.replay_storage())?
                } else {
                    pending_context(&storage, chain_id, prepared)?.block_context
                };
                let parent = ctx
                    .block_number
                    .checked_sub(1)
                    .ok_or_else(|| anyhow::anyhow!("missing parent"))?;
                let sealed = storage
                    .replay_storage()
                    .get_context(parent)
                    .ok_or_else(|| anyhow::anyhow!("missing sealed context"))?;
                anyhow::ensure!(
                    sealed.chain_id == chain_id
                        && sealed.execution_version == zksync_os_types::ExecutionVersion::V8 as u32,
                    "Frame chain context mismatch"
                );
                let mut state = storage.state_view_at(parent)?;
                let key = B256::from(frame_profile::marker_key().as_u8_array());
                let profile =
                    frame_profile::from_marker(ctx.chain_id, state.read(key).unwrap_or_default().0);
                anyhow::ensure!(
                    profile == genesis_profile && profile == selected_profile,
                    "block-start frame profile mismatch"
                );
                if profile == FrameProfile::Canonical {
                    let frame = zksync_os_types::FrameEnvelope::parse_general(raw)
                        .map_err(anyhow::Error::msg)?;
                    anyhow::ensure!(
                        alloy::consensus::Transaction::chain_id(&frame) == Some(ctx.chain_id),
                        "Frame chain mismatch"
                    );
                    let sender = frame.claimed_sender();
                    let recovered = L2Transaction::new_unchecked(L2Envelope::Frame(frame), sender);
                    let admission = zksync_os_multivm::AdmittedFrame::execute(&recovered, ctx, state)
                        .map_err(EthSendRawTransactionError::FrameRejected)?;
                    anyhow::ensure!(
                        storage.replay_storage().latest_record() == parent
                            && U256::from_be_bytes(crate::eth_call_handler::canonical_block_hash(&storage, parent)?.0)
                                == ctx.block_hashes.0[255],
                        "Frame parent changed during verification"
                    );
                    return Ok((recovered, Some(admission)));
                }
                anyhow::ensure!(profile == FrameProfile::Legacy, "unsupported frame profile");
                let mut preimages = state.clone();
                let verified = zk_os_api_0_5_6::dev_frame::VerifiedLocalCall::parse(&raw, 31337)
                    .map_err(|_| anyhow::anyhow!("invalid private payment signature"))?;
                anyhow::ensure!(
                    verified.claim().max_gas
                        <= crate::private_payments::tx_gas_limit(ctx.gas_limit),
                    "private call exceeds the block gas limit"
                );
                verified
                    .validate_resources(ctx.eip1559_basefee, ctx.native_price, ctx.pubdata_price)
                    .map_err(|_| anyhow::anyhow!("private call exceeds its resource budget"))?;
                verified
                    .authorize_from_storage(ctx.eip1559_basefee, &mut state, &mut preimages)
                    .map_err(|_| anyhow::anyhow!("private payment authorization failed"))?;
                let tx = zksync_os_types::FrameEnvelope::from_verified(&verified)
                    .map_err(anyhow::Error::msg)?;
                let sender = tx.claimed_sender();
                Ok((L2Transaction::new_unchecked(L2Envelope::Frame(tx), sender), None))
            });
            let (tx, admission) = work
                .await
                .map_err(|_| EthSendRawTransactionError::InvalidTransactionSignature)?
                .map_err(|error| {
                    error
                        .downcast()
                        .unwrap_or(EthSendRawTransactionError::InvalidTransactionSignature)
                })?;
            (tx, admission, Some(lease))
        } else {
            if self.frame_profile == zk_os_api_0_5_6::frame_profile::FrameProfile::Canonical {
                return Err(EthSendRawTransactionError::FrameRejected(anyhow::anyhow!(
                    "the canonical guest only admits type-6 user transactions"
                )));
            }
            let transaction = L2Envelope::decode_2718(&mut tx_bytes.as_ref())
                .map_err(|_| EthSendRawTransactionError::FailedToDecodeSignedTransaction)?;
            (
                transaction
                    .try_into_recovered()
                    .map_err(|_| EthSendRawTransactionError::InvalidTransactionSignature)?,
                None,
                None,
            )
        };
        let hash = *l2_tx.hash();
        if self.config.l2_signer_blacklist.contains(&l2_tx.signer()) {
            return Err(EthSendRawTransactionError::BlacklistedSigner);
        }

        if let Some(policy_client) = &self.policy_client {
            // The optional second Frame VM shares authorization's work budget,
            // including failed policy checks and caller disconnects. Keep the
            // accepted intake lease so later arrivals cannot evict this stage.
            let permit = if let Some(lease) = frame_lease {
                Some(
                    self.private_verification
                        .resume(lease)
                        .await
                        .map_err(|_| EthSendRawTransactionError::PrivateVerificationBusy)?,
                )
            } else {
                None
            };
            // `last_constructed_block_context` is None until the sequencer has
            // prepared its first block. In that startup window, fall back to a
            // synthesized pending block context derived from current state so
            // the policy is still consulted (block-build remains authoritative).
            // Copy the watch ref before the move so the future stays `Send`.
            let last_block_ctx = *self.last_constructed_block_context.borrow();
            let storage = self.storage.clone();
            let chain_id = self.chain_id;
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
            let sim = tokio::task::spawn_blocking(move || {
                let _permit = permit.map(|permit| permit.start());
                let pending = pending_context(&storage, chain_id, last_block_ctx)?;
                let block_context = pending.block_context;
                let storage_view = storage.state_view_at(pending.parent_block_number)?;
                let mut policy_session = policy_client.session(AccessType::Write);
                let mut tracer = policy_session.paired_tracer();
                crate::sandbox::execute_with(
                    zk_tx,
                    block_context,
                    storage_view,
                    &mut tracer,
                    &mut policy_session,
                )
            })
            .await
            .map_err(|err| EthSendRawTransactionError::JudgeSimFailed(err.into()))?
            .map_err(EthSendRawTransactionError::JudgeSimFailed)?;
            if matches!(sim, Err(InvalidTransaction::FilteredByValidator)) {
                return Err(EthSendRawTransactionError::PolicyDenied);
            }
            // Other sim errors (nonce, gas, etc.) are handled by the
            // mempool / block-build rejection paths.
        }
        {
            let _guard = MempoolLatencyGuard::new();
            // The gas rate limiter (when enabled) gates admission inside the mempool itself, so
            // every insertion path — this one and, once consensus lands, gossip — is covered by
            // the same gate. Its rejection is carried through `PoolError` and unpacked here into
            // the dedicated variant so `retryAfterMs` still reaches the caller.
            let submitted = match frame_admission {
                Some(approval) => self.mempool.add_admitted_frame(l2_tx, approval).await,
                None => self.mempool.add_l2_transaction(l2_tx).await,
            };
            submitted.map_err(|err| match gas_rate_limit_retry_after(&err) {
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
            // If the handler future is dropped before the forward returns
            // (e.g. client disconnect), `local_cleanup` removes the orphaned
            // local mempool entry on drop. Disarm only on a successful forward.
            let mut local_cleanup = RemoveOnDrop::new(&self.mempool, hash);
            let forwarding_result = {
                let _guard = ForwardingLatencyGuard::new();
                tx_forwarder.forward_raw_transaction(hash, &tx_bytes).await
            };
            // We do not need to wait for pending transaction here, so it's safe to forget about it
            if let Err(err) = forwarding_result {
                tracing::debug!(%err, "transaction forwarding error back to user");
                // `local_cleanup` removes the local mirror as it drops.
                return Err(err.into());
            }
            local_cleanup.disarm();
        }

        Ok(hash)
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
            // No client-side timeout wraps this call so the EN cannot disagree
            // with main on the outcome. The trade-off is that main's config
            // default bounds the wait, not the caller's max_wait_ms.
            //
            // If the future is dropped before we learn main's verdict (e.g.,
            // client disconnect), `local_cleanup` removes the orphaned local
            // mempool entry on drop. Disarm only when we explicitly want to
            // keep the local mirror: forward succeeded, or main reported an
            // EIP-7966 timeout (tx still pending on main).
            let mut local_cleanup = RemoveOnDrop::new(&self.mempool, tx_hash);
            let forwarding_result = {
                let _guard = ForwardingLatencyGuard::new();
                forwarder
                    .forward_raw_transaction_sync(tx_hash, &bytes)
                    .await
            };
            match forwarding_result {
                Ok(Some(receipt)) => {
                    local_cleanup.disarm();
                    return Ok(receipt);
                }
                Ok(None) => {
                    local_cleanup.disarm();
                }
                Err(err) => {
                    tracing::debug!(%err, "sync transaction forwarding error back to user");
                    if let Some(RpcError::ErrorResp(payload)) = err.as_rpc_error()
                        && payload.code == EIP_7966_TIMEOUT_CODE
                    {
                        local_cleanup.disarm();
                        return Err(EthSendRawTransactionSyncError::Timeout(timeout_duration));
                    }
                    // Real rejection or transport failure. Let `local_cleanup`
                    // remove the local mirror as it drops.
                    return Err(EthSendRawTransactionError::ForwardError(err).into());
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

                if let Some(stored_tx) = block.transactions.get(&tx_hash) {
                    return Ok(build_api_receipt(
                        tx_hash,
                        stored_tx.receipt.clone(),
                        &stored_tx.tx,
                        &stored_tx.meta,
                    ));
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

/// Error types returned by `eth_sendRawTransaction` implementation
#[derive(Debug, thiserror::Error)]
pub enum EthSendRawTransactionError {
    /// When decoding a signed transaction fails
    #[error("failed to decode signed transaction")]
    FailedToDecodeSignedTransaction,
    /// When the transaction signature is invalid
    #[error("invalid transaction signature")]
    InvalidTransactionSignature,
    #[error("frame transaction rejected: {0}")]
    FrameRejected(#[source] anyhow::Error),
    /// When the node is not accepting new transactions
    #[error("{}", .0.iter().map(|r| r.to_string()).collect::<Vec<_>>().join("; "))]
    NotAcceptingTransactions(Vec<NotAcceptingReason>),
    #[error("ordinary fixture block capacity exhausted or reserved by pending transactions")]
    PrivateFixtureCapacity,
    #[error("Frame admission queue is full")]
    PrivateVerificationBusy,
    /// Errors related to the transaction pool
    #[error(transparent)]
    PoolError(#[from] PoolError),
    /// Error while forwarding transaction
    #[error(transparent)]
    ForwardError(#[from] TxForwardError),
    #[error("Signer is blacklisted")]
    BlacklistedSigner,
    /// The executed-gas rate limiter is exhausted; retriable.
    #[error(
        "transaction gas rate limit exceeded: node is at capacity, retry in ~{}ms",
        .retry_after.as_millis()
    )]
    GasRateLimited { retry_after: Duration },
    /// Policy service rejected the transaction.
    #[error("transaction denied by policy service")]
    PolicyDenied,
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
            EthSendRawTransactionError::FrameRejected(_) => Self::FrameRejected,
            EthSendRawTransactionError::NotAcceptingTransactions(_)
            | EthSendRawTransactionError::PrivateVerificationBusy
            | EthSendRawTransactionError::PrivateFixtureCapacity => Self::NotAccepting,
            EthSendRawTransactionError::BlacklistedSigner => Self::BlacklistedSigner,
            EthSendRawTransactionError::GasRateLimited { .. } => Self::GasRateLimited,
            EthSendRawTransactionError::ForwardError(err) => match err {
                TxForwardError::Rpc(RpcError::ErrorResp(_)) => Self::ForwardRejected,
                _ => Self::ForwardTransportError,
            },
            EthSendRawTransactionError::PoolError(pool_err) => Self::from(&pool_err.kind),
            EthSendRawTransactionError::PolicyDenied => Self::PolicyDenied,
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

/// Removes a tx from the local mempool on drop, unless explicitly disarmed.
/// Lets callers reconcile a half-finished forward with the local mirror:
/// if the handler future is dropped (e.g., client disconnect) before the
/// forward returns a verdict, the orphan entry is cleaned up.
struct RemoveOnDrop<'a, Mempool: L2Subpool> {
    mempool: &'a Mempool,
    tx_hash: B256,
    armed: bool,
}

impl<'a, Mempool: L2Subpool> RemoveOnDrop<'a, Mempool> {
    fn new(mempool: &'a Mempool, tx_hash: B256) -> Self {
        Self {
            mempool,
            tx_hash,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl<Mempool: L2Subpool> Drop for RemoveOnDrop<'_, Mempool> {
    fn drop(&mut self) {
        if self.armed {
            self.mempool.remove_transactions(vec![self.tx_hash]);
        }
    }
}
