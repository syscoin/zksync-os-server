//! Reads the atomic-interop commitment tree from historical local L2 state.
//!
//! The authoritative leaf preimages live in the fixed-address `L2InteropCommitmentTree` system
//! contract; the server does not maintain a separate historical copy of the tree. This reader
//! reuses the node's local `eth_call` path to execute `leafCount()` and `leafAt(i)` against the
//! requested block. V33 exposes its canonical Merkle path directly. Older contracts only expose
//! leaves, so historical proofs reconstruct the tree with their original padding.

use crate::eth_call_handler::{EthCallError, EthCallHandler};
use crate::imt::{ImtLeaf, IndexedMerkleTree};
use crate::rpc_storage::ReadRpcStorage;
use alloy::eips::BlockId;
use alloy::primitives::{B256, U256};
use alloy::rpc::types::TransactionRequest;
use alloy::sol_types::SolCall;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;
use zksync_os_contract_interface::IL2InteropCommitmentTree;
use zksync_os_types::L2_INTEROP_COMMITMENT_TREE_ADDRESS;

// Shares capacity across all proof RPC methods and namespace instances in this process.
static HISTORICAL_SCAN_SLOTS: Semaphore = Semaphore::const_new(2);
const HISTORICAL_SCAN_BUDGET: Duration = Duration::from_secs(3);

fn check_scan_budget(start: Instant) -> Result<(), InteropCommitmentTreeError> {
    if start.elapsed() >= HISTORICAL_SCAN_BUDGET {
        return Err(InteropCommitmentTreeError::ScanBudget);
    }
    Ok(())
}

async fn scan_on_worker<T: Send + 'static>(
    work: impl FnOnce(Instant) -> Result<T, InteropCommitmentTreeError> + Send + 'static,
) -> Result<T, InteropCommitmentTreeError> {
    let permit = HISTORICAL_SCAN_SLOTS
        .try_acquire()
        .map_err(|_| InteropCommitmentTreeError::ScanBusy)?;
    let start = Instant::now();
    // A disconnected caller must not return this slot while its blocking work is running.
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        check_scan_budget(start)?;
        work(start)
    })
    .await
    .map_err(InteropCommitmentTreeError::ScanWorker)?
}

/// Failure while reconstructing the atomic-interop commitment tree.
#[derive(Debug, thiserror::Error)]
pub enum InteropCommitmentTreeError {
    #[error("commitment-tree `{method}` call failed")]
    Call {
        method: &'static str,
        #[source]
        source: EthCallError,
    },
    #[error("failed to decode commitment-tree `{method}` response")]
    Decode {
        method: &'static str,
        #[source]
        source: alloy::sol_types::Error,
    },
    #[error("commitment tree leaf count exceeds the RPC index range")]
    IndexOverflow,
    #[error("historical commitment-tree proof workers are busy; retry later")]
    ScanBusy,
    #[error("historical commitment-tree lookup exceeded its work budget")]
    ScanBudget,
    #[error("historical commitment-tree proof worker stopped")]
    ScanWorker(#[source] tokio::task::JoinError),
    #[error("commitment tree has no sentinel leaf")]
    MissingSentinel,
    #[error(
        "IMT inclusion proof failed self-verification for commit value {commit_value} at leaf \
         {leaf_index}: recomputed root {recomputed_root} != tree root {tree_root}"
    )]
    ProofMismatch {
        commit_value: U256,
        leaf_index: u64,
        recomputed_root: B256,
        tree_root: B256,
    },
}

/// Loads index-ordered commitment-tree leaves through this node's local `eth_call` implementation.
pub(crate) struct InteropCommitmentTreeReader<RpcStorage> {
    eth_call_handler: EthCallHandler<RpcStorage>,
}

impl<RpcStorage> InteropCommitmentTreeReader<RpcStorage> {
    pub(crate) fn new(eth_call_handler: EthCallHandler<RpcStorage>) -> Self {
        Self { eth_call_handler }
    }
}

impl<RpcStorage: ReadRpcStorage> InteropCommitmentTreeReader<RpcStorage> {
    fn call<C: SolCall>(
        &self,
        call: C,
        block: BlockId,
    ) -> Result<C::Return, InteropCommitmentTreeError> {
        let request = TransactionRequest::default()
            .to(L2_INTEROP_COMMITMENT_TREE_ADDRESS)
            .input(call.abi_encode().into());
        let output = self
            .eth_call_handler
            .call_impl(request, Some(block), None, None)
            .map_err(|source| InteropCommitmentTreeError::Call {
                method: C::SIGNATURE,
                source,
            })?;
        C::abi_decode_returns(&output).map_err(|source| InteropCommitmentTreeError::Decode {
            method: C::SIGNATURE,
            source,
        })
    }

    fn leaf_count(&self, block: BlockId) -> Result<u64, InteropCommitmentTreeError> {
        let count = self.call(IL2InteropCommitmentTree::leafCountCall {}, block)?;
        if count.is_zero() {
            return Err(InteropCommitmentTreeError::MissingSentinel);
        }
        count
            .try_into()
            .map_err(|_| InteropCommitmentTreeError::IndexOverflow)
    }

    fn leaf_at(&self, index: u64, block: BlockId) -> Result<ImtLeaf, InteropCommitmentTreeError> {
        let leaf = self.call(
            IL2InteropCommitmentTree::leafAtCall {
                index: U256::from(index),
            },
            block,
        )?;
        Ok(ImtLeaf {
            value: leaf.value,
            next_index: leaf.nextIndex,
            next_value: leaf.nextValue,
        })
    }

    pub(crate) fn leaf_at_if_present(
        &self,
        index: u64,
        block: BlockId,
    ) -> Result<Option<ImtLeaf>, InteropCommitmentTreeError> {
        if index >= self.leaf_count(block)? {
            return Ok(None);
        }
        self.leaf_at(index, block).map(Some)
    }

    pub(crate) async fn find_leaf(
        self: &Arc<Self>,
        block: BlockId,
        predicate: impl Fn(&ImtLeaf) -> bool + Send + 'static,
    ) -> Result<Option<(u64, ImtLeaf)>, InteropCommitmentTreeError> {
        let reader = Arc::clone(self);
        scan_on_worker(move |start| {
            for index in 0..reader.leaf_count(block)? {
                check_scan_budget(start)?;
                let leaf = reader.leaf_at(index, block)?;
                check_scan_budget(start)?;
                if predicate(&leaf) {
                    return Ok(Some((index, leaf)));
                }
            }
            Ok(None)
        })
        .await
    }

    pub(crate) fn merkle_path(
        &self,
        index: u64,
        block: BlockId,
    ) -> Result<Vec<B256>, InteropCommitmentTreeError> {
        self.call(
            IL2InteropCommitmentTree::merklePathCall {
                index: U256::from(index),
            },
            block,
        )
    }

    pub(crate) async fn read_legacy(
        self: &Arc<Self>,
        block: BlockId,
    ) -> Result<IndexedMerkleTree, InteropCommitmentTreeError> {
        let reader = Arc::clone(self);
        scan_on_worker(move |start| {
            let mut leaves = Vec::new();
            for index in 0..reader.leaf_count(block)? {
                check_scan_budget(start)?;
                leaves.push(reader.leaf_at(index, block)?);
            }
            check_scan_budget(start)?;
            let tree = IndexedMerkleTree::new(leaves);
            check_scan_budget(start)?;
            Ok(tree)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expired_scan_budget_is_an_error_not_an_absent_leaf() {
        let expired = Instant::now() - HISTORICAL_SCAN_BUDGET;
        assert!(matches!(
            check_scan_budget(expired),
            Err(InteropCommitmentTreeError::ScanBudget)
        ));
    }
}
