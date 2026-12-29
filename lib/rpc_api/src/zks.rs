use crate::types::{
    BatchStorageProof, BlockMetadata, ImtEndTimeoutAnchor, ImtInclusionResponse, ImtProof,
    L2ToL1LogProof, LogProofTarget,
};
use alloy::primitives::{Address, B256, TxHash, U256};
use alloy::rpc::types::Index;
// In client-only mode the `rpc` macro replaces `RpcResult` return types with
// `Result<_, ClientError>`, leaving this import unused.
#[cfg(feature = "server")]
use jsonrpsee::core::RpcResult;
use jsonrpsee::proc_macros::rpc;
use zksync_os_genesis::GenesisInput;
use zksync_os_storage_api::PersistedBatch;

#[cfg_attr(not(feature = "server"), rpc(client, namespace = "zks"))]
#[cfg_attr(feature = "server", rpc(server, client, namespace = "zks"))]
pub trait ZksApi {
    #[method(name = "getBridgehubContract")]
    fn get_bridgehub_contract(&self) -> RpcResult<Address>;

    #[method(name = "getBytecodeSupplierContract")]
    fn get_bytecode_supplier_contract(&self) -> RpcResult<Address>;

    /// Returns the merkle proof for an L2->L1 log emitted in a given transaction.
    ///
    /// `proof_target` selects which root the proof anchors to (see [`LogProofTarget`]).
    /// If omitted, [`LogProofTarget::L1BatchRoot`] is used. A `MessageRoot` proof is available only
    /// after the source batch has executed on L1 and only for protocol versions that support L1
    /// interop.
    #[method(name = "getL2ToL1LogProof")]
    async fn get_l2_to_l1_log_proof(
        &self,
        tx_hash: TxHash,
        index: Index,
        proof_target: Option<LogProofTarget>,
    ) -> RpcResult<Option<L2ToL1LogProof>>;

    /// Returns the complete atomic-interop inclusion proof for the leaf holding `commit_value`:
    /// the IMT membership half against the **batch-end** IMT root of the batch containing
    /// `block_number` (normally the atomic-send block), plus the settlement half authenticating
    /// that root as chain-batch-root leaf 3 against the imported interop root.
    ///
    /// Pre-v33 blocks retain their block-local membership-only response.
    /// The v33 batch must be executed on the settlement layer (the settlement half anchors at the
    /// execution block). Returns `None` if no leaf holds `commit_value` in that batch.
    #[method(name = "getImtInclusionProof")]
    async fn get_imt_inclusion_proof(
        &self,
        commit_value: U256,
        block_number: u64,
    ) -> RpcResult<Option<ImtInclusionResponse>>;

    /// By default prove absence at the begin root of a batch executed after the deadline.
    /// To recover when the chain stops batching, pass the last in-time batch and an end anchor
    /// containing the deadline and a later L1 block that published a shared root. The client must
    /// wait for the verifying chain to import that same root. A present value yields null.
    #[method(name = "getImtNonInclusionProof")]
    async fn get_imt_non_inclusion_proof(
        &self,
        commit_value: U256,
        batch_number: u64,
        end_anchor: Option<ImtEndTimeoutAnchor>,
    ) -> RpcResult<Option<ImtProof>>;

    /// Returns the low-nullifier leaf index needed to insert `value` against the tree state at
    /// `block_number`.
    ///
    /// This is the predecessor that brackets the new value in the IMT's sorted linked list. For
    /// leaves `5 -> 9`, inserting `7` returns the index of leaf `5`. Clients use this before the
    /// atomic-send transaction instead of reconstructing the tree themselves.
    #[method(name = "getImtLowNullifierIndex")]
    async fn get_imt_low_nullifier_index(
        &self,
        value: U256,
        block_number: u64,
    ) -> RpcResult<Option<u64>>;

    #[method(name = "getGenesis")]
    async fn get_genesis(&self) -> RpcResult<GenesisInput>;

    #[method(name = "getBlockMetadataByNumber")]
    fn get_block_metadata_by_number(&self, block_number: u64) -> RpcResult<Option<BlockMetadata>>;

    #[method(name = "getBatchByNumber")]
    fn get_batch_by_number(&self, batch_number: u64) -> RpcResult<Option<PersistedBatch>>;

    /// Stable replacement for `unstable_getBatchByBlockNumber`, which stays supported for now.
    #[method(name = "getBatchByBlockNumber")]
    fn get_batch_by_block_number(&self, block_number: u64) -> RpcResult<Option<PersistedBatch>>;

    #[method(name = "batchNumber")]
    fn batch_number(&self) -> RpcResult<u64>;

    /// Returns storage proofs for at most 256 keys, counting duplicates.
    /// Capacity exhaustion returns retryable error -32005.
    // SYSCOIN: reserve proof capacity before blocking work is scheduled.
    #[method(name = "getProof")]
    async fn get_proof(
        &self,
        account: Address,
        keys: Vec<B256>,
        batch_number: u64,
    ) -> RpcResult<Option<BatchStorageProof>>;
}
