// The code in this file was copied from reth with some minor changes. Source:
// https://github.com/paradigmxyz/reth/blob/fcf58cb5acc2825e7c046f6741e90a8c5dab7847/crates/rpc/rpc-api/src/otterscan.rs

use crate::types::ZkApiTransaction;
use alloy::eips::eip1898::LenientBlockNumberOrTag;
use alloy::primitives::{Address, BlockHash, Bytes, TxHash, U256};
use alloy::rpc::types::Header;
use alloy::rpc::types::trace::otterscan::{
    ContractCreator, InternalOperation, OtsBlock, TraceEntry,
};
// In client-only mode the `rpc` macro replaces `RpcResult` return types with
// `Result<_, ClientError>`, leaving this import unused.
#[cfg(feature = "server")]
use jsonrpsee::core::RpcResult;
use jsonrpsee::proc_macros::rpc;
use serde::{Deserialize, Serialize};
use zksync_os_types::FrameFeeAsset;

// SYSCOIN: Keep Otterscan's existing JSON fields. The execution price
// alone does not determine the amount or asset charged for a Frame.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OtsTransactionReceipt {
    #[serde(flatten)]
    pub receipt: alloy::rpc::types::trace::otterscan::OtsTransactionReceipt,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payer: Option<Address>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_fee_paid: Option<U256>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_fee_asset: Option<FrameFeeAsset>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OtsBlockTransactions {
    pub fullblock: OtsBlock<ZkApiTransaction>,
    pub receipts: Vec<OtsTransactionReceipt>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransactionsWithReceipts {
    pub txs: Vec<ZkApiTransaction>,
    pub receipts: Vec<OtsTransactionReceipt>,
    pub first_page: bool,
    pub last_page: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct OtsFeeTotal {
    /// Historical Frames may lack an observed fee asset.
    pub asset: Option<FrameFeeAsset>,
    pub total_fees: U256,
    pub transaction_count: usize,
    pub estimated_count: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BlockDetails {
    /// totalFees remains the compatibility sum even across unlike assets.
    #[serde(flatten)]
    pub details: alloy::rpc::types::trace::otterscan::BlockDetails,
    #[serde(default)]
    pub total_fees_by_asset: Vec<OtsFeeTotal>,
    #[serde(default)]
    pub estimated_fee_count: usize,
}

#[cfg_attr(not(feature = "server"), rpc(client, namespace = "ots"))]
#[cfg_attr(feature = "server", rpc(server, client, namespace = "ots"))]
pub trait OtsApi {
    /// Get the block header by block number, required by otterscan.
    /// Otterscan currently requires this endpoint, used as:
    ///
    /// 1. check if the node is Erigon or not
    /// 2. get block header instead of the full block
    ///
    /// Ref: <https://github.com/otterscan/otterscan/blob/071d8c55202badf01804f6f8d53ef9311d4a9e47/src/useProvider.ts#L71>
    #[method(name = "getHeaderByNumber", aliases = ["erigon_getHeaderByNumber"])]
    fn get_header_by_number(
        &self,
        block_number: LenientBlockNumberOrTag,
    ) -> RpcResult<Option<Header>>;

    /// Check if a certain address contains a deployed code.
    #[method(name = "hasCode")]
    fn has_code(
        &self,
        address: Address,
        block_id: Option<LenientBlockNumberOrTag>,
    ) -> RpcResult<bool>;

    /// Very simple API versioning scheme. Every time we add a new capability, the number is
    /// incremented. This allows for Otterscan to check if the node contains all API it
    /// needs.
    #[method(name = "getApiLevel")]
    fn get_api_level(&self) -> RpcResult<u64>;

    /// Return the internal ETH transfers inside a transaction.
    #[method(name = "getInternalOperations")]
    fn get_internal_operations(&self, tx_hash: TxHash) -> RpcResult<Vec<InternalOperation>>;

    /// Given a transaction hash, returns its raw revert reason.
    #[method(name = "getTransactionError")]
    fn get_transaction_error(&self, tx_hash: TxHash) -> RpcResult<Option<Bytes>>;

    /// Extract all variations of calls, contract creation and self-destructs and returns a call
    /// tree.
    #[method(name = "traceTransaction")]
    fn trace_transaction(&self, tx_hash: TxHash) -> RpcResult<Option<Vec<TraceEntry>>>;

    /// Tailor-made and expanded version of `eth_getBlockByNumber` for block details page in
    /// Otterscan.
    #[method(name = "getBlockDetails", blocking)]
    fn get_block_details(&self, block_number: LenientBlockNumberOrTag) -> RpcResult<BlockDetails>;

    /// Tailor-made and expanded version of `eth_getBlockByHash` for block details page in
    /// Otterscan.
    #[method(name = "getBlockDetailsByHash", blocking)]
    fn get_block_details_by_hash(&self, block_hash: BlockHash) -> RpcResult<BlockDetails>;

    /// Get paginated transactions for a certain block. Also remove some verbose fields like logs.
    /// SYSCOIN: page_size is limited to 500.
    #[method(name = "getBlockTransactions", blocking)]
    fn get_block_transactions(
        &self,
        block_number: LenientBlockNumberOrTag,
        page_number: usize,
        page_size: usize,
    ) -> RpcResult<OtsBlockTransactions>;

    /// Gets paginated inbound/outbound transaction calls for a certain address.
    /// SYSCOIN: page_size is limited to 500. The final block is returned whole,
    /// so its matching transactions can take the response past that target.
    #[method(name = "searchTransactionsBefore", blocking)]
    fn search_transactions_before(
        &self,
        address: Address,
        block_number: LenientBlockNumberOrTag,
        page_size: usize,
    ) -> RpcResult<TransactionsWithReceipts>;

    /// Gets paginated inbound/outbound transaction calls for a certain address.
    /// SYSCOIN: page_size is limited to 500. The final block is returned whole,
    /// so its matching transactions can take the response past that target.
    #[method(name = "searchTransactionsAfter", blocking)]
    fn search_transactions_after(
        &self,
        address: Address,
        block_number: LenientBlockNumberOrTag,
        page_size: usize,
    ) -> RpcResult<TransactionsWithReceipts>;

    /// Gets the transaction hash for a certain sender address, given its nonce.
    #[method(name = "getTransactionBySenderAndNonce")]
    fn get_transaction_by_sender_and_nonce(
        &self,
        sender: Address,
        nonce: u64,
    ) -> RpcResult<Option<TxHash>>;

    /// Gets the transaction hash and the address who created a contract.
    #[method(name = "getContractCreator")]
    fn get_contract_creator(&self, address: Address) -> RpcResult<Option<ContractCreator>>;
}
