mod validator;

use crate::metrics::ViseRecorder;
use crate::subpools::rate_limited_l2::{RateLimitedL2Subpool, TxGasRateLimiter};
use crate::{L2PooledTransaction, TxGasRateLimitConfig, TxValidatorConfig};
use alloy::consensus::{Transaction, transaction::Recovered};
use alloy::eips::eip1559::ETHEREUM_BLOCK_GAS_LIMIT_30M;
use alloy::primitives::{Address, B256, TxHash};
use futures::Stream;
use reth_chainspec::ChainSpecProvider;
use reth_ethereum_primitives::Block as EthBlock;
use reth_evm_ethereum::EthEvmConfig;
use reth_primitives_traits::transaction::error::InvalidTransactionError;
use reth_transaction_pool::blobstore::NoopBlobStore;
use reth_transaction_pool::error::{InvalidPoolTransactionError, PoolError};
use reth_transaction_pool::validate::EthTransactionValidatorBuilder;
use reth_transaction_pool::{
    AddedTransactionOutcome, CoinbaseTipOrdering, Pool, PoolConfig, PoolResult, PoolTransaction,
    TransactionListenerKind, TransactionOrigin, TransactionPool, TransactionPoolExt,
};
use reth_transaction_pool::{BestTransactions, ValidPoolTransaction};
use std::collections::HashMap;
use std::fmt::Debug;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use tokio::sync::mpsc;
use validator::ZkTransactionValidator;
use zksync_os_multivm::AdmittedFrame;
use zksync_os_reth_compat::provider::ZkProviderFactory;
use zksync_os_storage_api::{ReadRepository, ReadStateHistory};
use zksync_os_types::{FeeParams, L2Transaction, ProtocolSemanticVersion, ZkTransaction};

pub(crate) type RethPool<State, Repository> = Pool<
    ZkTransactionValidator<ZkProviderFactory<State, Repository>>,
    CoinbaseTipOrdering<L2PooledTransaction>,
    NoopBlobStore,
>;

type Parent = (u64, B256);

#[derive(Default, Debug)]
pub struct FrameGate {
    insertion: tokio::sync::Mutex<()>,
    // Only exact on-chain nonces are admitted, so there is at most one
    // reservation per sender. No scan of the ordinary transaction pool.
    pending: Mutex<HashMap<Address, (TxHash, Parent)>>,
}

impl FrameGate {
    pub(crate) fn retire(&self, parent: Parent) -> Vec<TxHash> {
        let mut expired = vec![];
        self.pending.lock().unwrap().retain(|_, (hash, snapshot)| {
            if *snapshot == parent {
                return true;
            }
            expired.push(*hash);
            false
        });
        expired
    }
}

#[allow(async_fn_in_trait)]
#[auto_impl::auto_impl(&, Box, Arc)]
pub trait L2Subpool:
    TransactionPoolExt<Transaction = L2PooledTransaction, Block = EthBlock>
    + Send
    + Sync
    + Debug
    + 'static
{
    /// Propagates the latest pending block fee params to the validator so that subsequent
    /// validations use up-to-date prices.
    fn update_pending_fee_params(&self, fee_params: FeeParams);

    /// Propagates the protocol version expected for the next produced block to the
    /// validator, so version-gated stateless checks can be enabled accordingly.
    fn update_pending_protocol_version(&self, protocol_version: ProtocolSemanticVersion);

    /// Convenience method to add a local L2 transaction
    fn add_l2_transaction(
        &self,
        transaction: L2Transaction,
    ) -> impl Future<Output = PoolResult<AddedTransactionOutcome>> + Send {
        self.add_transaction(
            TransactionOrigin::Local,
            L2PooledTransaction::from_pooled(transaction),
        )
    }

    fn frame_gate(&self) -> &FrameGate;
    fn current_frame(&self, admission: &AdmittedFrame) -> bool;

    fn add_admitted_frame(
        &self,
        transaction: L2Transaction,
        admission: AdmittedFrame,
    ) -> impl Future<Output = PoolResult<AddedTransactionOutcome>> + Send {
        async move {
            let sender = transaction.signer();
            let hash = *transaction.hash();
            let gate = self.frame_gate();
            // Reth remains responsible for the fee bump and atomic slot swap.
            let _guard = gate.insertion.lock().await;
            if let Some(old) = self.get_transaction_by_sender_and_nonce(sender, transaction.nonce())
                && !old
                    .transaction
                    .frame_admission
                    .as_ref()
                    .is_some_and(|held| admission.compatible_replacement(held))
            {
                return Err(PoolError::other(
                    hash,
                    std::io::Error::other("frame replacement changed fee asset or parent"),
                ));
            }
            let accepted = self
                .add_transaction(
                    TransactionOrigin::Private,
                    L2PooledTransaction::from_frame_admission(transaction, admission.clone()),
                )
                .await?;
            let mut pending = gate.pending.lock().unwrap();
            if !self.current_frame(&admission) || self.get(&hash).is_none() {
                drop(pending);
                self.remove_transactions(vec![hash]);
                return Err(PoolError::other(
                    hash,
                    std::io::Error::other("frame parent changed during admission"),
                ));
            }
            pending.insert(sender, (hash, admission.parent()));
            Ok(accepted)
        }
    }

    /// Arms the (optional) executed-gas rate limiter: from this moment on, canonical blocks
    /// drain its bank. Call once the node is caught up and about to start serving live
    /// traffic — never before, since blocks committed during WAL replay / EN catch-up arrive
    /// at replay speed and would otherwise double-charge the bank and pin the gate shut.
    ///
    /// No-op unless the limiter is enabled; safe to call multiple times or never.
    fn arm_gas_rate_limiter(&self) {}

    fn best_transactions_stream(&self) -> L2TransactionsStream {
        let pool = self.clone();
        // SYSCOIN: Subscribe first so a transaction inserted during the best-tx snapshot still wakes the stream.
        let pending_txs_listener =
            self.pending_transactions_listener_for(TransactionListenerKind::All);
        L2TransactionsStream {
            current: Box::new(move |admission| {
                pool.get(&admission.hash()).is_some() && pool.current_frame(admission)
            }),
            inner: Arc::new(Mutex::new(Inner {
                last_polled_tx: None,
                txs: self.best_transactions(),
            })),
            pending_txs_listener,
        }
    }
}

impl<State: ReadStateHistory + Clone, Repository: ReadRepository + Clone> L2Subpool
    for RethPool<State, Repository>
{
    fn frame_gate(&self) -> &FrameGate {
        &self.validator().frames
    }
    fn current_frame(&self, admission: &AdmittedFrame) -> bool {
        let head = self.block_info();
        let tip = (head.last_seen_block_number, head.last_seen_block_hash);
        // Before the first reth head update, only the canonical repository is initialized.
        (tip == Parent::default() || tip == admission.parent())
            && self.validator().current_frame(admission)
    }
    fn update_pending_fee_params(&self, fee_params: FeeParams) {
        self.validator().update_fee_params(fee_params);
    }

    fn update_pending_protocol_version(&self, protocol_version: ProtocolSemanticVersion) {
        self.validator().update_protocol_version(protocol_version);
    }
}

pub struct L2TransactionsStream {
    current: Box<dyn Fn(&AdmittedFrame) -> bool + Send + Sync>,
    inner: Arc<Mutex<Inner>>,
    pending_txs_listener: mpsc::Receiver<TxHash>,
}

pub(crate) struct L2TransactionsStreamMarker {
    inner: Arc<Mutex<Inner>>,
}

struct Inner {
    last_polled_tx: Option<Arc<ValidPoolTransaction<L2PooledTransaction>>>,
    txs: Box<dyn BestTransactions<Item = Arc<ValidPoolTransaction<L2PooledTransaction>>>>,
}

impl Stream for L2TransactionsStream {
    type Item = ZkTransaction;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        loop {
            {
                let mut inner = this.inner.lock().unwrap();
                if let Some(tx) = inner.txs.next() {
                    // A best-tx iterator may outlive a replacement or a reorg.
                    if let Some(admission) = &tx.transaction.frame_admission
                        && !(this.current)(admission)
                    {
                        continue;
                    }
                    inner.last_polled_tx = Some(tx.clone());
                    let (tx, signer) = tx.to_consensus().into_parts();
                    return Poll::Ready(Some(Recovered::new_unchecked(tx, signer).into()));
                }
            }

            match this.pending_txs_listener.poll_recv(cx) {
                // Try to take the next best transaction again
                Poll::Ready(_) => continue,
                // Defer until there is a new pending transaction
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

impl L2TransactionsStream {
    pub(crate) fn marker(&self) -> L2TransactionsStreamMarker {
        let inner = self.inner.clone();
        L2TransactionsStreamMarker { inner }
    }
}

impl L2TransactionsStreamMarker {
    pub(crate) fn mark_last_tx_as_invalid(&self) {
        let mut inner = self.inner.lock().unwrap();
        let Some(tx) = inner.last_polled_tx.take() else {
            tracing::error!("tried to mark non-existing L2 transaction as invalid");
            return;
        };
        // Error kind is actually not used internally, but we need to provide it.
        // Reth provides `TxTypeNotSupported` and we do the same just in case.
        inner.txs.mark_invalid(
            &tx,
            InvalidPoolTransactionError::Consensus(InvalidTransactionError::TxTypeNotSupported),
        );
    }
}

/// `gas_rate_limit`: `None` disables the executed-gas rate limiter (e.g. non-main nodes, or the
/// feature turned off in config); `Some` enables it on this pool instance.
pub fn in_memory(
    zk_provider_factory: ZkProviderFactory<
        impl ReadStateHistory + Clone,
        impl ReadRepository + Clone,
    >,
    pool_config: PoolConfig,
    validator_config: TxValidatorConfig,
    gas_rate_limit: Option<TxGasRateLimitConfig>,
) -> impl L2Subpool {
    let blob_store = NoopBlobStore::default();
    // Use `ViseRecorder` during mempool initialization to register metrics. This will make sure
    // reth mempool metrics are propagated to `vise` collector. Only code inside the closure is
    // affected.
    let pool = ::metrics::with_local_recorder(&ViseRecorder, move || {
        let chain_spec = zk_provider_factory.chain_spec();
        let frame_chain = matches!(chain_spec.chain().id(), 31337 | 5757);
        let builder =
            EthTransactionValidatorBuilder::new(zk_provider_factory, EthEvmConfig::new(chain_spec));
        let builder = if frame_chain {
            builder.with_custom_tx_type(6)
        } else {
            builder
        };
        let eth_validator = builder
            .no_prague()
            // Keep the startup ceiling independent of the stored tip until the first head update.
            .set_block_gas_limit(ETHEREUM_BLOCK_GAS_LIMIT_30M)
            .with_max_tx_input_bytes(validator_config.max_input_bytes)
            // set tx_fee_cap to 0, effectively disabling the tx fee checks in the reth mempool
            // this is necessary to process transactions with more than 1e18 tx fee
            .set_tx_fee_cap(0)
            .build(blob_store);
        RethPool::new(
            ZkTransactionValidator::new(eth_validator),
            CoinbaseTipOrdering::default(),
            blob_store,
            pool_config,
        )
    });
    RateLimitedL2Subpool::new(
        pool,
        gas_rate_limit.map(|config| Arc::new(TxGasRateLimiter::new(&config))),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_holds_follow_replacements_and_same_height_reorgs() {
        let gate = FrameGate::default();
        let sender = Address::with_last_byte(1);
        let parent = (10, B256::with_last_byte(2));
        let replacement = B256::with_last_byte(4);
        {
            let mut pending = gate.pending.lock().unwrap();
            pending.insert(sender, (B256::with_last_byte(3), parent));
            pending.insert(sender, (replacement, parent));
        }
        assert!(gate.retire(parent).is_empty());
        assert_eq!(
            gate.retire((10, B256::with_last_byte(5))),
            vec![replacement]
        );
        assert!(gate.retire(parent).is_empty());
        gate.pending
            .lock()
            .unwrap()
            .insert(sender, (replacement, parent));
        assert_eq!(gate.retire((11, parent.1)), vec![replacement]);
    }
}
