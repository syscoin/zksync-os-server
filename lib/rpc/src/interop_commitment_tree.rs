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

type LocatedLeafPath = (u64, ImtLeaf, Vec<B256>);

// Runs inside one worker permit, including the optional hint and final path read.
fn find_leaf_with_path(
    start: Instant,
    index_hint: impl FnOnce() -> Option<u64>,
    leaf_count: impl FnOnce() -> Result<u64, InteropCommitmentTreeError>,
    leaf_at: impl Fn(u64) -> Result<ImtLeaf, InteropCommitmentTreeError>,
    merkle_path: impl FnOnce(u64) -> Result<Vec<B256>, InteropCommitmentTreeError>,
    predicate: impl Fn(&ImtLeaf) -> bool,
) -> Result<Option<LocatedLeafPath>, InteropCommitmentTreeError> {
    let hint = index_hint();
    check_scan_budget(start)?;
    let count = leaf_count()?;
    check_scan_budget(start)?;
    let hinted = hint
        .filter(|&index| index != 0 && index < count)
        // A failed speculative lookup provides no evidence of absence.
        .and_then(|index| leaf_at(index).ok().map(|leaf| (index, leaf)))
        .filter(|(_, leaf)| predicate(leaf));
    check_scan_budget(start)?;

    let mut found = hinted;
    if found.is_none() {
        for index in 0..count {
            check_scan_budget(start)?;
            let leaf = leaf_at(index)?;
            check_scan_budget(start)?;
            if predicate(&leaf) {
                found = Some((index, leaf));
                break;
            }
        }
    }
    let Some((index, leaf)) = found else {
        return Ok(None);
    };
    check_scan_budget(start)?;
    let path = merkle_path(index)?;
    check_scan_budget(start)?;
    Ok(Some((index, leaf, path)))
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

    pub(crate) async fn find_leaf_with_path(
        self: &Arc<Self>,
        block: BlockId,
        index_hint: impl FnOnce() -> Option<u64> + Send + 'static,
        predicate: impl Fn(&ImtLeaf) -> bool + Send + 'static,
    ) -> Result<Option<LocatedLeafPath>, InteropCommitmentTreeError> {
        let reader = Arc::clone(self);
        scan_on_worker(move |start| {
            find_leaf_with_path(
                start,
                index_hint,
                || reader.leaf_count(block),
                |index| reader.leaf_at(index, block),
                |index| reader.merkle_path(index, block),
                predicate,
            )
        })
        .await
    }

    fn merkle_path(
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

    #[tokio::test(flavor = "current_thread")]
    async fn hint_leaf_and_path_all_run_off_the_async_executor() {
        let caller = std::thread::current().id();
        let assert_worker = move || assert_ne!(caller, std::thread::current().id());
        let found = scan_on_worker(move |start| {
            find_leaf_with_path(
                start,
                || {
                    assert_worker();
                    Some(1)
                },
                || {
                    assert_worker();
                    Ok(2)
                },
                |index| {
                    assert_worker();
                    assert_eq!(index, 1);
                    Ok(ImtLeaf {
                        value: U256::from(index),
                        next_index: U256::ZERO,
                        next_value: U256::ZERO,
                    })
                },
                |index| {
                    assert_worker();
                    assert_eq!(index, 1);
                    Ok(Vec::new())
                },
                |leaf| leaf.value == U256::from(1),
            )
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(found.0, 1);
    }

    #[test]
    fn wrong_or_unreadable_hint_falls_back_and_keeps_the_matching_path() {
        use std::cell::RefCell;

        for hint in [None, Some(0), Some(2), Some(3), Some(99)] {
            let reads = RefCell::new(Vec::new());
            let found = find_leaf_with_path(
                Instant::now(),
                || hint,
                || Ok(4),
                |index| {
                    reads.borrow_mut().push(index);
                    if index == 3 {
                        return Err(InteropCommitmentTreeError::IndexOverflow);
                    }
                    Ok(ImtLeaf {
                        value: U256::from(index),
                        next_index: U256::ZERO,
                        next_value: U256::ZERO,
                    })
                },
                |index| {
                    assert_eq!(index, 1);
                    Ok(vec![B256::repeat_byte(0x55)])
                },
                |leaf| leaf.value == U256::from(1),
            )
            .unwrap()
            .unwrap();
            assert_eq!(found.0, 1);
            assert_eq!(found.2, vec![B256::repeat_byte(0x55)]);
            assert!(reads.borrow().ends_with(&[0, 1]));
        }
    }

    #[test]
    fn positive_exact_hint_does_not_scan_but_path_error_is_not_absence() {
        let result = find_leaf_with_path(
            Instant::now(),
            || Some(2),
            || Ok(4),
            |index| {
                assert_eq!(index, 2);
                Ok(ImtLeaf {
                    value: U256::from(index),
                    next_index: U256::ZERO,
                    next_value: U256::ZERO,
                })
            },
            |index| {
                assert_eq!(index, 2);
                Err(InteropCommitmentTreeError::IndexOverflow)
            },
            |leaf| leaf.value == U256::from(2),
        );
        assert!(matches!(
            result,
            Err(InteropCommitmentTreeError::IndexOverflow)
        ));
    }

    #[test]
    fn expired_scan_budget_is_an_error_not_an_absent_leaf() {
        let expired = Instant::now() - HISTORICAL_SCAN_BUDGET;
        assert!(matches!(
            check_scan_budget(expired),
            Err(InteropCommitmentTreeError::ScanBudget)
        ));
    }
}
