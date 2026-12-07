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
use zksync_os_contract_interface::IL2InteropCommitmentTree;
use zksync_os_types::L2_INTEROP_COMMITMENT_TREE_ADDRESS;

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

    pub(crate) fn find_leaf(
        &self,
        block: BlockId,
        predicate: impl Fn(&ImtLeaf) -> bool,
    ) -> Result<Option<(u64, ImtLeaf)>, InteropCommitmentTreeError> {
        for index in 0..self.leaf_count(block)? {
            let leaf = self.leaf_at(index, block)?;
            if predicate(&leaf) {
                return Ok(Some((index, leaf)));
            }
        }
        Ok(None)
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

    pub(crate) fn read_legacy(
        &self,
        block: BlockId,
    ) -> Result<IndexedMerkleTree, InteropCommitmentTreeError> {
        let leaves = (0..self.leaf_count(block)?)
            .map(|index| self.leaf_at(index, block))
            .collect::<Result<_, _>>()?;
        Ok(IndexedMerkleTree::new(leaves))
    }
}
