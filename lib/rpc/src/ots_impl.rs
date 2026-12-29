use crate::eth_impl::{EthError, EthResult, build_api_receipt, build_api_tx};
use crate::result::ToRpcResult;
use crate::rpc_storage::ReadRpcStorage;
use alloy::consensus::Typed2718;
use alloy::eips::BlockId;
use alloy::eips::eip1898::LenientBlockNumberOrTag;
use alloy::network::primitives::BlockTransactions;
use alloy::primitives::{Address, BlockHash, BlockNumber, Bytes, TxHash, U256};
use alloy::rpc::types::trace::otterscan::{
    ContractCreator, InternalOperation, OtsBlock, OtsReceipt, OtsSlimBlock, TraceEntry,
};
use alloy::rpc::types::{Header, Log};
use jsonrpsee::core::RpcResult;
use std::collections::BTreeMap;
use zksync_os_rpc_api::ots::{
    BlockDetails, OtsApiServer, OtsBlockTransactions, OtsFeeTotal, OtsTransactionReceipt,
    TransactionsWithReceipts,
};
use zksync_os_rpc_api::types::{
    L2ToL1Log, RpcBlockConvert, ZkApiTransaction, ZkTransactionReceipt,
};
use zksync_os_storage_api::{StoredTxData, TxMeta, ViewState};
use zksync_os_types::{
    FrameFeeAsset, L1PriorityTxType, L1TxType, UpgradeTxType, ZkReceiptEnvelope,
};

/// Max Otterscan API level we support.
const API_LEVEL: u64 = 8;

/// Maximum number of blocks to scan in `ots_searchTransactionsBefore` and `ots_searchTransactionsAfter`.
/// We do not have proper indices on tx's from/to so the implementation employs linear scanning
/// which works for simple cases that we currently use Otterscan for.
const MAX_BLOCKS_TO_SCAN: u64 = 1000;

// SYSCOIN: a small numeric request must not control infallible allocation size.
const MAX_TRANSACTIONS_PAGE_SIZE: usize = 500;

fn validate_page_size(page_size: usize) -> EthResult<()> {
    if page_size > MAX_TRANSACTIONS_PAGE_SIZE {
        return Err(EthError::PageSizeTooLarge {
            page_size,
            max_page_size: MAX_TRANSACTIONS_PAGE_SIZE,
        });
    }
    Ok(())
}

fn reserve_page<T>(page_size: usize) -> EthResult<Vec<T>> {
    validate_page_size(page_size)?;
    let mut result = Vec::new();
    result.try_reserve_exact(page_size)?;
    Ok(result)
}

fn block_page_range(
    transaction_count: usize,
    page_number: usize,
    page_size: usize,
) -> std::ops::Range<usize> {
    let end = transaction_count.saturating_sub(page_number.saturating_mul(page_size));
    end.saturating_sub(page_size)..end
}

pub struct OtsNamespace<RpcStorage> {
    storage: RpcStorage,
}

impl<RpcStorage> OtsNamespace<RpcStorage> {
    pub fn new(storage: RpcStorage) -> Self {
        Self { storage }
    }
}

impl<RpcStorage: ReadRpcStorage> OtsNamespace<RpcStorage> {
    fn get_header_by_number_impl(
        &self,
        block_number: LenientBlockNumberOrTag,
    ) -> EthResult<Option<Header>> {
        let Some(block) = self.storage.get_block_by_id(block_number.into())? else {
            return Ok(None);
        };
        Ok(Some(block.into_rpc().header))
    }

    fn has_code_impl(
        &self,
        address: Address,
        block_id: Option<LenientBlockNumberOrTag>,
    ) -> EthResult<bool> {
        // todo(#36): re-implement, move to a state handler
        let block_id = block_id.unwrap_or_default().into();
        let Some(block_number) = self.storage.resolve_block_number(block_id)? else {
            return Err(EthError::BlockNotFound(block_id));
        };

        // todo(#36): distinguish between N/A blocks and actual missing accounts
        let mut view = self.storage.state_view_at(block_number)?;
        let Some(props) = view.get_account(address) else {
            return Ok(false);
        };
        Ok(!props.bytecode_hash.is_zero())
    }

    fn get_block_details_by_id_impl(&self, block_id: BlockId) -> EthResult<BlockDetails> {
        let block = self
            .storage
            .get_block_by_id(block_id)?
            .ok_or(EthError::BlockNotFound(block_id))?;
        let block = block.into_rpc();
        let transaction_count = block.transactions.len();
        let mut fees = BlockFees::default();
        for tx_hash in block.transactions.hashes() {
            let meta = self
                .storage
                .repository()
                .get_transaction_meta(tx_hash)?
                .ok_or(EthError::BlockNotFound(block_id))?;
            // Only metadata with no recorded amount needs the raw type byte.
            // Do not attribute a historical Frame fallback to native SYS.
            let raw = if meta.frame_fee_bytes.is_none() {
                self.storage.repository().get_raw_transaction(tx_hash)?
            } else {
                None
            };
            fees.add(&meta, raw.as_deref());
        }
        Ok(BlockDetails {
            details: alloy::rpc::types::trace::otterscan::BlockDetails {
                block: OtsSlimBlock {
                    header: block.header,
                    uncles: vec![],
                    withdrawals: None,
                    transaction_count,
                },
                issuance: Default::default(),
                total_fees: fees.total,
            },
            total_fees_by_asset: fees.by_asset.into_values().collect(),
            estimated_fee_count: fees.estimated,
        })
    }

    fn get_block_transactions_impl(
        &self,
        block_number: LenientBlockNumberOrTag,
        page_number: usize,
        page_size: usize,
    ) -> EthResult<OtsBlockTransactions> {
        validate_page_size(page_size)?;
        let block_id = block_number.into();
        let block = self
            .storage
            .get_block_by_id(block_id)?
            .ok_or(EthError::BlockNotFound(block_id))?;
        let block = block.into_rpc();
        let transaction_count = block.transactions.len();

        // Crop page
        let page = block_page_range(transaction_count, page_number, page_size);

        // Crop transactions
        let mut transactions = reserve_page(page.len())?;
        transactions.extend(
            block
                .transactions
                .hashes()
                .skip(page.start)
                .take(page.len()),
        );

        let mut full_transactions = reserve_page(transactions.len())?;
        let mut receipts = reserve_page(transactions.len())?;
        for tx_hash in transactions {
            let StoredTxData { tx, receipt, meta } = self
                .storage
                .repository()
                .get_stored_transaction(tx_hash)?
                .ok_or(EthError::BlockNotFound(block_id))?;

            let receipt = build_api_receipt(tx_hash, receipt, &tx, &meta);
            full_transactions.push(build_api_tx(tx, Some(&meta)));
            receipts.push(otterscan_receipt(receipt, block.header.timestamp, false));
        }

        Ok(OtsBlockTransactions {
            fullblock: OtsBlock {
                block: block.with_transactions(BlockTransactions::Full(full_transactions)),
                transaction_count,
            },
            receipts,
        })
    }

    fn search_transactions_impl(
        &self,
        address: Address,
        block_number_iter: impl IntoIterator<Item = BlockNumber>,
        page_size: usize,
    ) -> EthResult<(Vec<ZkApiTransaction>, Vec<OtsTransactionReceipt>, bool)> {
        let mut txs = reserve_page(page_size)?;
        let mut receipts = reserve_page(page_size)?;
        let mut has_more = false;
        for block_number in block_number_iter {
            if txs.len() >= page_size {
                has_more = true;
                break;
            }
            let Some(block) = self
                .storage
                .repository()
                .get_block_by_number(block_number)?
            else {
                break;
            };
            let (block, _) = block.into_parts();
            for tx_hash in block.body.transactions {
                let Some(StoredTxData { tx, receipt, meta }) =
                    self.storage.repository().get_stored_transaction(tx_hash)?
                else {
                    continue;
                };
                if !(tx.signer() == address || tx.to() == Some(address)) {
                    continue;
                }

                // The block-only cursor requires completing this block, even past page_size.
                // Growth depends on stored block contents, never on an unchecked request value.
                txs.try_reserve(1)?;
                receipts.try_reserve(1)?;
                let receipt = build_api_receipt(tx_hash, receipt, &tx, &meta);
                txs.push(build_api_tx(tx, Some(&meta)));
                receipts.push(otterscan_receipt(receipt, block.header.timestamp, true));
            }
        }
        Ok((txs, receipts, has_more))
    }

    fn search_transactions_before_impl(
        &self,
        address: Address,
        block_number: LenientBlockNumberOrTag,
        page_size: usize,
    ) -> EthResult<TransactionsWithReceipts> {
        validate_page_size(page_size)?;
        let block_id = block_number.into();
        let mut upper_block_number = self
            .storage
            .resolve_block_number(block_id)?
            .ok_or(EthError::BlockNotFound(block_id))?;
        let latest_block_number = self.storage.repository().get_latest_block();
        if upper_block_number == 0 {
            upper_block_number = latest_block_number + 1;
        }
        let lower_block_number = upper_block_number.saturating_sub(MAX_BLOCKS_TO_SCAN);
        let (txs, receipts, has_more) = self.search_transactions_impl(
            address,
            (lower_block_number..upper_block_number).rev(),
            page_size,
        )?;
        Ok(TransactionsWithReceipts {
            txs,
            receipts,
            first_page: upper_block_number == latest_block_number,
            last_page: !has_more,
        })
    }

    fn search_transactions_after_impl(
        &self,
        address: Address,
        block_number: LenientBlockNumberOrTag,
        page_size: usize,
    ) -> EthResult<TransactionsWithReceipts> {
        validate_page_size(page_size)?;
        let block_id = block_number.into();
        // Logic below uses inclusive lower bound so we add +1 here to adjust the boundary
        let lower_block_number = self
            .storage
            .resolve_block_number(block_id)?
            .ok_or(EthError::BlockNotFound(block_id))?
            + 1;
        let latest_block_number = self.storage.repository().get_latest_block();
        let upper_block_number = lower_block_number
            .saturating_add(MAX_BLOCKS_TO_SCAN)
            .min(latest_block_number);

        let (mut txs, mut receipts, has_more) = self.search_transactions_impl(
            address,
            lower_block_number..upper_block_number,
            page_size,
        )?;
        txs.reverse();
        receipts.reverse();
        Ok(TransactionsWithReceipts {
            txs,
            receipts,
            first_page: !has_more,
            last_page: lower_block_number == 1,
        })
    }

    fn get_transaction_by_sender_and_nonce_impl(
        &self,
        sender: Address,
        nonce: u64,
    ) -> EthResult<Option<TxHash>> {
        let Some(tx_hash) = self
            .storage
            .repository()
            .get_transaction_hash_by_sender_nonce(sender, nonce)?
        else {
            return Ok(None);
        };
        Ok(Some(tx_hash))
    }

    fn get_contract_creator_impl(&self, _address: Address) -> EthResult<Option<ContractCreator>> {
        // Unclear how to implement this as we have limited historical state available to us.
        // This method being unimplemented has limited impact - contracts' creator and deployment
        // information is not immediately accessible on Otterscan frontend.
        Ok(None)
    }
}

impl<Repository: ReadRpcStorage> OtsApiServer for OtsNamespace<Repository> {
    fn get_header_by_number(
        &self,
        block_number: LenientBlockNumberOrTag,
    ) -> RpcResult<Option<Header>> {
        self.get_header_by_number_impl(block_number).to_rpc_result()
    }

    fn has_code(
        &self,
        address: Address,
        block_id: Option<LenientBlockNumberOrTag>,
    ) -> RpcResult<bool> {
        self.has_code_impl(address, block_id).to_rpc_result()
    }

    fn get_api_level(&self) -> RpcResult<u64> {
        Ok(API_LEVEL)
    }

    fn get_internal_operations(&self, _tx_hash: TxHash) -> RpcResult<Vec<InternalOperation>> {
        // todo(tracing)
        Ok(vec![])
    }

    fn get_transaction_error(&self, _tx_hash: TxHash) -> RpcResult<Option<Bytes>> {
        // todo: consider saving tx's output or replaying the block here
        Ok(None)
    }

    fn trace_transaction(&self, _tx_hash: TxHash) -> RpcResult<Option<Vec<TraceEntry>>> {
        // todo(tracing)
        Ok(Some(vec![]))
    }

    fn get_block_details(&self, block_number: LenientBlockNumberOrTag) -> RpcResult<BlockDetails> {
        self.get_block_details_by_id_impl(block_number.into())
            .to_rpc_result()
    }

    fn get_block_details_by_hash(&self, block_hash: BlockHash) -> RpcResult<BlockDetails> {
        self.get_block_details_by_id_impl(block_hash.into())
            .to_rpc_result()
    }

    fn get_block_transactions(
        &self,
        block_number: LenientBlockNumberOrTag,
        page_number: usize,
        page_size: usize,
    ) -> RpcResult<OtsBlockTransactions> {
        self.get_block_transactions_impl(block_number, page_number, page_size)
            .to_rpc_result()
    }

    fn search_transactions_before(
        &self,
        address: Address,
        block_number: LenientBlockNumberOrTag,
        page_size: usize,
    ) -> RpcResult<TransactionsWithReceipts> {
        self.search_transactions_before_impl(address, block_number, page_size)
            .to_rpc_result()
    }

    fn search_transactions_after(
        &self,
        address: Address,
        block_number: LenientBlockNumberOrTag,
        page_size: usize,
    ) -> RpcResult<TransactionsWithReceipts> {
        self.search_transactions_after_impl(address, block_number, page_size)
            .to_rpc_result()
    }

    fn get_transaction_by_sender_and_nonce(
        &self,
        sender: Address,
        nonce: u64,
    ) -> RpcResult<Option<TxHash>> {
        self.get_transaction_by_sender_and_nonce_impl(sender, nonce)
            .to_rpc_result()
    }

    fn get_contract_creator(&self, address: Address) -> RpcResult<Option<ContractCreator>> {
        self.get_contract_creator_impl(address).to_rpc_result()
    }
}

fn api_receipt_type(receipt: &ZkReceiptEnvelope<Log, L2ToL1Log>) -> u8 {
    match receipt {
        ZkReceiptEnvelope::Upgrade(_) => UpgradeTxType::TX_TYPE,
        ZkReceiptEnvelope::L1(_) => L1PriorityTxType::TX_TYPE,
        r => r.tx_type().ty(),
    }
}

// SYSCOIN: Gas price is an execution field. A zero observed charge is
// distinct from a historical Frame whose exact fee is unavailable.
#[derive(Default)]
struct BlockFees {
    total: U256,
    by_asset: BTreeMap<Option<FrameFeeAsset>, OtsFeeTotal>,
    estimated: usize,
}

impl BlockFees {
    fn add(&mut self, meta: &TxMeta, raw: Option<&[u8]>) {
        let paid = meta.frame_fee_paid();
        // Keep the old sum readable if a historical row has lost its body.
        // Only an identified ordinary envelope can imply a native charge.
        let frame_or_unknown = meta.frame_fee_bytes.is_some()
            || matches!(raw.and_then(|bytes| bytes.first()), None | Some(6));
        let asset = if frame_or_unknown {
            meta.frame_fee_asset()
        } else {
            Some(FrameFeeAsset::NativeSys)
        };
        let charge = paid
            .unwrap_or_else(|| U256::from(meta.gas_used) * U256::from(meta.effective_gas_price));
        let estimated = usize::from(frame_or_unknown && paid.is_none());
        let group = self.by_asset.entry(asset).or_insert(OtsFeeTotal {
            asset,
            total_fees: U256::ZERO,
            transaction_count: 0,
            estimated_count: 0,
        });
        group.total_fees += charge;
        group.transaction_count += 1;
        group.estimated_count += estimated;
        self.total += charge;
        self.estimated += estimated;
    }
}

pub(super) fn otterscan_receipt(
    receipt: ZkTransactionReceipt,
    timestamp: u64,
    include_logs: bool,
) -> OtsTransactionReceipt {
    let frames = receipt
        .inner
        .as_receipt_with_bloom()
        .and_then(|r| r.receipt.frames.as_ref());
    let payer = frames.map(|f| f.payer);
    let frame_fee_paid = frames.and_then(|f| f.frame_fee_paid);
    let frame_fee_asset = frames.and_then(|f| f.frame_fee_asset);
    // Block pages omit verbose logs. Address searches retain them.
    let receipt = receipt.map_inner(|receipt| OtsReceipt {
        r#type: api_receipt_type(&receipt),
        status: receipt.status(),
        cumulative_gas_used: receipt.cumulative_gas_used(),
        logs_bloom: include_logs.then(|| *receipt.logs_bloom()),
        logs: include_logs.then(|| receipt.into_logs()),
    });
    OtsTransactionReceipt {
        receipt: alloy::rpc::types::trace::otterscan::OtsTransactionReceipt {
            receipt,
            timestamp: Some(timestamp),
        },
        payer,
        frame_fee_paid,
        frame_fee_asset,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::B256;

    #[test]
    fn page_size_validation_precedes_reservation() {
        for count in [0, 1, MAX_TRANSACTIONS_PAGE_SIZE] {
            let page = reserve_page::<u8>(count).unwrap();
            assert!(page.is_empty());
            assert!(page.capacity() >= count);
        }
        for count in [MAX_TRANSACTIONS_PAGE_SIZE + 1, usize::MAX] {
            let error = reserve_page::<u8>(count).to_rpc_result().unwrap_err();
            assert_eq!(error.code(), -32602);
            assert!(error.message().contains("maximum 500"));
        }
    }

    #[test]
    fn reservation_failure_is_a_normal_rpc_error() {
        // Capacity overflow is allocation-free; do not exercise allocator exhaustion.
        let error = Vec::<u8>::new().try_reserve(usize::MAX).unwrap_err();
        let error = Err::<(), _>(EthError::from(error))
            .to_rpc_result()
            .unwrap_err();
        assert_eq!(error.code(), -32603);
        assert_eq!(
            error.message(),
            "unable to reserve memory for the requested RPC page"
        );
    }

    #[test]
    fn block_pages_cover_each_transaction_once_including_partial_last_page() {
        assert_eq!(block_page_range(5, 0, 2), 3..5);
        assert_eq!(block_page_range(5, 1, 2), 1..3);
        assert_eq!(block_page_range(5, 2, 2), 0..1);
        assert_eq!(block_page_range(5, 3, 2), 0..0);
        assert_eq!(block_page_range(5, usize::MAX, 2), 0..0);
        assert_eq!(block_page_range(5, 0, 0), 5..5);
        assert_eq!(block_page_range(5, 0, MAX_TRANSACTIONS_PAGE_SIZE), 0..5);
        assert_eq!(block_page_range(0, 0, 1), 0..0);
    }

    fn meta(paid: Option<u64>, asset: Option<FrameFeeAsset>) -> TxMeta {
        TxMeta {
            block_hash: B256::ZERO,
            block_number: 1,
            block_timestamp: 2,
            tx_index_in_block: 0,
            effective_gas_price: 3,
            number_of_logs_before_this_tx: 0,
            gas_used: 3,
            contract_address: None,
            frame_fee_bytes: paid
                .map(|n| Bytes::copy_from_slice(&U256::from(n).to_be_bytes::<32>())),
            frame_fee_asset_bytes: asset.map(FrameFeeAsset::metadata_bytes),
        }
    }

    #[test]
    fn unavailable_body_preserves_the_sum_without_inventing_an_asset() {
        for raw in [None, Some([].as_slice())] {
            let mut fees = BlockFees::default();
            fees.add(&meta(None, None), raw);
            assert_eq!(fees.total, U256::from(9));
            assert_eq!(fees.by_asset[&None].estimated_count, 1);
            assert_eq!(fees.estimated, 1);
        }
    }

    #[test]
    fn ordinary_receipts_retain_the_original_otterscan_wire_shape() {
        let receipt = ZkTransactionReceipt {
            inner: ZkReceiptEnvelope::Eip1559(alloy::consensus::ReceiptWithBloom {
                receipt: zksync_os_types::ZkReceipt {
                    status: true.into(),
                    cumulative_gas_used: 3,
                    logs: vec![],
                    l2_to_l1_logs: vec![],
                    frames: None,
                },
                logs_bloom: Default::default(),
            }),
            transaction_hash: B256::ZERO,
            transaction_index: Some(0),
            block_hash: Some(B256::ZERO),
            block_number: Some(1),
            gas_used: 3,
            effective_gas_price: 3,
            blob_gas_used: None,
            blob_gas_price: None,
            from: Address::ZERO,
            to: Some(Address::repeat_byte(1)),
            contract_address: None,
        };
        for include_logs in [true, false] {
            let view = otterscan_receipt(receipt.clone(), 123, include_logs);
            let previous = serde_json::to_value(&view.receipt).unwrap();
            assert_eq!(serde_json::to_value(&view).unwrap(), previous);
            let legacy: OtsTransactionReceipt = serde_json::from_value(previous).unwrap();
            assert_eq!(legacy.receipt, view.receipt);
            assert_eq!(
                (legacy.payer, legacy.frame_fee_paid, legacy.frame_fee_asset),
                (None, None, None)
            );
        }
    }

    #[test]
    fn block_fees_separate_native_tanks_and_unobserved_history() {
        let native = Some(FrameFeeAsset::NativeSys);
        let prepaid = Some(FrameFeeAsset::PrepaidZkSys {
            tank: Address::repeat_byte(1),
        });
        let second = Some(FrameFeeAsset::PrepaidZkSys {
            tank: Address::repeat_byte(2),
        });
        let mut fees = BlockFees::default();
        fees.add(&meta(Some(11), native), None);
        fees.add(&meta(Some(10), prepaid), None);
        fees.add(&meta(Some(0), None), None);
        fees.add(&meta(None, None), Some(&[2]));
        assert_eq!(fees.total, U256::from(30));
        assert_eq!(fees.by_asset[&native].total_fees, U256::from(20));
        assert_eq!(fees.by_asset[&native].transaction_count, 2);
        assert_eq!(fees.by_asset[&prepaid].total_fees, U256::from(10));
        assert_eq!(fees.by_asset[&None].total_fees, U256::ZERO);
        assert_eq!(fees.estimated, 0);

        fees.add(&meta(None, None), Some(&[6]));
        fees.add(&meta(Some(17), None), None);
        fees.add(&meta(Some(5), second), None);
        assert_eq!(fees.total, U256::from(61));
        assert_eq!(fees.estimated, 1);
        assert_eq!(fees.by_asset.len(), 4);
        assert_eq!(fees.by_asset[&second].total_fees, U256::from(5));
        let unknown = &fees.by_asset[&None];
        assert_eq!(unknown.total_fees, U256::from(26));
        assert_eq!(unknown.transaction_count, 3);
        assert_eq!(unknown.estimated_count, 1);
        assert_eq!(
            serde_json::to_value(unknown).unwrap(),
            serde_json::json!({"asset":null, "totalFees":"0x1a", "transactionCount":3, "estimatedCount":1})
        );
    }
}
