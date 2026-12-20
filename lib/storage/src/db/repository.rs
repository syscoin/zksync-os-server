use crate::metrics::REPOSITORIES_METRICS;
use alloy::consensus::Sealed;
use alloy::{
    consensus::{Block, Transaction},
    eips::{Decodable2718, Encodable2718},
    primitives::{Address, BlockHash, BlockNumber, TxHash, TxNonce},
    rlp::{Decodable, Encodable},
};
use log_index::{BitmapCache, deindex_logs, index_logs, rollback_coverage, update_coverage};
use std::path::Path;
use std::sync::Arc;
use tokio::sync::watch;
use zksync_os_genesis::Genesis;
use zksync_os_rocksdb::RocksDB;
use zksync_os_rocksdb::db::{NamedColumnFamily, WriteBatch};
use zksync_os_storage_api::{
    ReadRepository, RepositoryBlock, RepositoryResult, StoredTxData, TxMeta,
};
use zksync_os_types::{ZkReceiptEnvelope, ZkTransaction};

mod log_index;

// Existing rows start with a legacy RLP list or a supported nonzero type byte.
// Store the format explicitly because both private and general frame receipts use type 6.
const FRAME_RECEIPT_ROW_V1: [u8; 2] = [0, 1];

fn encode_stored_receipt(receipt: &ZkReceiptEnvelope) -> Vec<u8> {
    let mut bytes = Vec::new();
    if receipt.as_receipt().is_some_and(|r| r.frames.is_some()) {
        bytes.extend_from_slice(&FRAME_RECEIPT_ROW_V1);
        alloy::rlp::encode_list::<_, zksync_os_types::L2ToL1Log>(
            receipt.l2_to_l1_logs(),
            &mut bytes,
        );
    }
    receipt.encode_2718(&mut bytes);
    bytes
}

fn decode_stored_receipt(bytes: &[u8]) -> RepositoryResult<ZkReceiptEnvelope> {
    if let Some(mut body) = bytes.strip_prefix(&FRAME_RECEIPT_ROW_V1) {
        let bridge_logs = Vec::decode(&mut body)?;
        return Ok(ZkReceiptEnvelope::from_frame_bytes(body, bridge_logs)?);
    }
    let mut body = bytes;
    let receipt = ZkReceiptEnvelope::decode_2718(&mut body)?;
    if !body.is_empty() {
        return Err(alloy::rlp::Error::UnexpectedLength.into());
    }
    Ok(receipt)
}

#[derive(Clone, Copy, Debug)]
pub enum RepositoryCF {
    // block hash => (block header, array of tx hashes)
    BlockData,
    // block number => block hash
    BlockNumberToHash,
    // tx hash => tx
    Tx,
    // tx hash => receipt envelope
    TxReceipt,
    // tx hash => tx meta
    TxMeta,
    // (initiator address, nonce) => tx hash
    InitiatorAndNonceToHash,
    // meta fields: latest block number, log index first/last block
    Meta,
    // (address[20] ++ chunk_start[8]) => roaring bitmap of block numbers containing logs from that address
    LogBlocksByAddress,
    // (topic[32] ++ chunk_start[8]) => roaring bitmap of block numbers containing logs with that topic
    LogBlocksByTopic,
}

impl RepositoryCF {
    fn block_number_key() -> &'static [u8] {
        b"block_number"
    }

    fn log_index_first_block_key() -> &'static [u8] {
        b"log_index_first_block"
    }

    fn log_index_last_block_key() -> &'static [u8] {
        b"log_index_last_block"
    }
}

impl NamedColumnFamily for RepositoryCF {
    const DB_NAME: &'static str = "repository";
    const ALL: &'static [Self] = &[
        RepositoryCF::BlockData,
        RepositoryCF::BlockNumberToHash,
        RepositoryCF::Tx,
        RepositoryCF::TxReceipt,
        RepositoryCF::TxMeta,
        RepositoryCF::InitiatorAndNonceToHash,
        RepositoryCF::Meta,
        RepositoryCF::LogBlocksByAddress,
        RepositoryCF::LogBlocksByTopic,
    ];

    fn name(&self) -> &'static str {
        match self {
            RepositoryCF::BlockData => "block_data",
            RepositoryCF::BlockNumberToHash => "block_number_to_hash",
            RepositoryCF::Tx => "tx",
            RepositoryCF::TxReceipt => "tx_receipt",
            RepositoryCF::TxMeta => "tx_meta",
            RepositoryCF::InitiatorAndNonceToHash => "initiator_and_nonce_to_hash",
            RepositoryCF::Meta => "meta",
            RepositoryCF::LogBlocksByAddress => "log_blocks_by_address",
            RepositoryCF::LogBlocksByTopic => "log_blocks_by_topic",
        }
    }

    fn prefix_extractor_len(&self) -> Option<usize> {
        match self {
            // Keys are address[20] ++ chunk_start[8]; the prefix is the address.
            RepositoryCF::LogBlocksByAddress => Some(20),
            // Keys are topic[32] ++ chunk_start[8]; the prefix is the topic hash.
            RepositoryCF::LogBlocksByTopic => Some(32),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct RepositoryDb {
    pub(self) db: RocksDB<RepositoryCF>,
    /// Points to the latest block whose data has been persisted in `db`. There might be partial
    /// data written for the next block, in other words `db` is caught up to *AT LEAST* this number.
    latest_block_number: watch::Sender<u64>,
}

impl RepositoryDb {
    #[cfg(test)]
    pub(crate) fn new_for_cache_test(path: &Path, genesis: &Sealed<Block<TxHash>>) -> Self {
        let db = RocksDB::<RepositoryCF>::new(path).unwrap();
        Self::write_block_inner(&db, genesis, &[]);
        Self {
            db,
            latest_block_number: watch::channel(0).0,
        }
    }

    pub async fn new(db_path: &Path, genesis: &Genesis) -> Self {
        let db = RocksDB::<RepositoryCF>::new(db_path).expect("Failed to open db");
        let db_block_number = db
            .get_cf(RepositoryCF::Meta, RepositoryCF::block_number_key())
            .unwrap()
            .map(|v| u64::from_be_bytes(v.as_slice().try_into().unwrap()));
        let latest_block_number = if let Some(n) = db_block_number {
            n
        } else {
            let (header, hash) = genesis.state().await.header.clone().into_parts();
            let block = Sealed::new_unchecked(
                Block {
                    header,
                    body: alloy::consensus::BlockBody {
                        transactions: vec![],
                        ommers: vec![],
                        withdrawals: None,
                    },
                },
                hash,
            );
            Self::write_block_inner(&db, &block, &[]);
            0
        };

        Self {
            db,
            latest_block_number: watch::channel(latest_block_number).0,
        }
    }

    /// Waits until the latest block number is at least `block_number`.
    /// Returns the latest block number once it is reached.
    pub async fn wait_for_block_number(&self, block_number: u64) -> u64 {
        *self
            .latest_block_number
            .subscribe()
            .wait_for(|value| *value >= block_number)
            .await
            .unwrap()
    }

    fn write_block_inner(
        db: &RocksDB<RepositoryCF>,
        block: &Sealed<Block<TxHash>>,
        txs: &[Arc<StoredTxData>],
    ) {
        let block_number = block.number;
        let block_hash = block.hash();
        let block_number_bytes = block_number.to_be_bytes();
        let block_hash_bytes = block_hash.to_vec();

        let mut batch = db.new_write_batch();
        batch.put_cf(
            RepositoryCF::BlockNumberToHash,
            &block_number_bytes,
            &block_hash_bytes,
        );

        let mut block_bytes = Vec::new();
        block.encode(&mut block_bytes);
        batch.put_cf(RepositoryCF::BlockData, block_hash.as_slice(), &block_bytes);

        let mut bitmap_cache = BitmapCache::default();
        for tx in txs {
            Self::add_tx_to_write_batch(db, &mut batch, &mut bitmap_cache, tx, block_number)
                .expect("write batch failed");
        }
        bitmap_cache.flush(&mut batch);

        let block_number_key = RepositoryCF::block_number_key();
        batch.put_cf(RepositoryCF::Meta, block_number_key, &block_number_bytes);
        update_coverage(db, &mut batch, &block_number_bytes);

        REPOSITORIES_METRICS
            .block_data_size
            .observe(batch.size_in_bytes());
        REPOSITORIES_METRICS
            .block_data_size_per_tx
            .observe(batch.size_in_bytes() / txs.len().max(1));
        db.write(batch).unwrap();
    }

    pub fn write_block(&self, block: &Sealed<Block<TxHash>>, txs: &[Arc<StoredTxData>]) {
        Self::write_block_inner(&self.db, block, txs);
        self.latest_block_number.send_replace(block.number);
    }

    fn add_tx_to_write_batch(
        db: &RocksDB<RepositoryCF>,
        batch: &mut WriteBatch<RepositoryCF>,
        bitmap_cache: &mut BitmapCache,
        tx: &StoredTxData,
        block_number: u64,
    ) -> RepositoryResult<()> {
        let tx_hash = tx.tx.hash();
        let tx_bytes = tx.tx.storage_bytes();
        batch.put_cf(RepositoryCF::Tx, tx_hash.as_slice(), &tx_bytes);

        let receipt_bytes = encode_stored_receipt(&tx.receipt);
        batch.put_cf(RepositoryCF::TxReceipt, tx_hash.as_slice(), &receipt_bytes);

        let mut tx_meta_bytes = Vec::new();
        tx.meta.encode(&mut tx_meta_bytes);
        batch.put_cf(RepositoryCF::TxMeta, tx_hash.as_slice(), &tx_meta_bytes);

        let initiator = tx.tx.signer();
        let nonce = tx.tx.inner.nonce();
        let mut initiator_and_nonce_key = Vec::with_capacity(20 + 8);
        initiator_and_nonce_key.extend_from_slice(initiator.as_slice());
        initiator_and_nonce_key.extend_from_slice(&nonce.to_be_bytes());
        batch.put_cf(
            RepositoryCF::InitiatorAndNonceToHash,
            &initiator_and_nonce_key,
            tx_hash.as_slice(),
        );

        index_logs(db, bitmap_cache, block_number, tx.receipt.logs())?;

        Ok(())
    }

    pub fn rollback(&self, last_block_to_keep: u64) -> RepositoryResult<()> {
        let latest_block_number = self
            .db
            .get_cf(RepositoryCF::Meta, RepositoryCF::block_number_key())?
            .map(|v| u64::from_be_bytes(v.as_slice().try_into().unwrap()))
            .expect("latest block number must be present in DB");
        if latest_block_number > last_block_to_keep {
            tracing::info!(
                "Rolling back repository DB blocks [{}; {}]",
                last_block_to_keep + 1,
                latest_block_number
            );
            let mut batch = self.db.new_write_batch();
            let last_block_to_keep_bytes = last_block_to_keep.to_be_bytes();
            let block_number_key = RepositoryCF::block_number_key();
            batch.put_cf(
                RepositoryCF::Meta,
                block_number_key,
                &last_block_to_keep_bytes,
            );

            // Bitmap mutations for the log index are accumulated in a local cache so that
            // successive removals within the same batch for the same bitmap key compose
            // correctly (plain `with_chunk` always reads from the DB, so the last write
            // would silently win and earlier removals would be lost).
            let mut bitmap_cache = BitmapCache::default();

            for block_number in (last_block_to_keep + 1)..=latest_block_number {
                let old_repo_block = self
                    .get_block_by_number(block_number)?
                    .expect("block to rollback must be present in DB");
                let block_number_bytes = block_number.to_be_bytes();
                batch.delete_cf(RepositoryCF::BlockNumberToHash, &block_number_bytes);
                batch.delete_cf(RepositoryCF::BlockData, &old_repo_block.hash().0);

                for tx_hash in &old_repo_block.body.transactions {
                    batch.delete_cf(RepositoryCF::Tx, &tx_hash.0);
                    batch.delete_cf(RepositoryCF::TxMeta, &tx_hash.0);

                    let stored_tx = self
                        .get_stored_transaction(*tx_hash)?
                        .expect("tx to rollback must be present in DB");
                    let initiator = stored_tx.tx.signer();
                    let nonce = stored_tx.tx.inner.nonce();
                    let mut initiator_and_nonce_key = Vec::with_capacity(20 + 8);
                    initiator_and_nonce_key.extend_from_slice(initiator.as_slice());
                    initiator_and_nonce_key.extend_from_slice(&nonce.to_be_bytes());
                    batch.delete_cf(
                        RepositoryCF::InitiatorAndNonceToHash,
                        &initiator_and_nonce_key,
                    );

                    deindex_logs(
                        &self.db,
                        &mut bitmap_cache,
                        block_number,
                        stored_tx.receipt.logs(),
                    )?;
                    batch.delete_cf(RepositoryCF::TxReceipt, &tx_hash.0);
                }
            }

            bitmap_cache.flush(&mut batch);
            rollback_coverage(&mut batch, &last_block_to_keep_bytes);

            self.db.write(batch)?;
            self.latest_block_number.send_replace(last_block_to_keep);
        }

        Ok(())
    }
}

impl ReadRepository for RepositoryDb {
    fn get_block_by_number(
        &self,
        number: BlockNumber,
    ) -> RepositoryResult<Option<RepositoryBlock>> {
        let block_number_bytes = number.to_be_bytes();
        let Some(block_hash_bytes) = self
            .db
            .get_cf(RepositoryCF::BlockNumberToHash, &block_number_bytes)?
        else {
            return Ok(None);
        };
        let hash = BlockHash::from(
            <[u8; 32]>::try_from(block_hash_bytes).expect("block hash must be 32 bytes long"),
        );
        self.get_block_by_hash(hash)
    }

    fn get_block_by_hash(&self, hash: BlockHash) -> RepositoryResult<Option<RepositoryBlock>> {
        let Some(bytes) = self.db.get_cf(RepositoryCF::BlockData, hash.as_slice())? else {
            return Ok(None);
        };
        let block = Block::decode(&mut bytes.as_slice())?;
        Ok(Some(RepositoryBlock::new_unchecked(block, hash)))
    }

    fn get_raw_transaction(&self, hash: TxHash) -> RepositoryResult<Option<Vec<u8>>> {
        Ok(self.db.get_cf(RepositoryCF::Tx, &hash.0)?.map(|mut bytes| {
            let prefix = bytes.len() - ZkTransaction::raw_stored_bytes(&bytes).len();
            bytes.drain(..prefix);
            bytes
        }))
    }

    fn get_transaction(&self, hash: TxHash) -> RepositoryResult<Option<ZkTransaction>> {
        let Some(tx_bytes) = self.db.get_cf(RepositoryCF::Tx, &hash.0)? else {
            return Ok(None);
        };
        let tx = ZkTransaction::from_storage_bytes(&tx_bytes)?;
        if *tx.hash() != hash {
            return Err(alloy::rlp::Error::Custom("stored transaction hash mismatch").into());
        }
        Ok(Some(tx))
    }

    fn get_transaction_receipt(&self, hash: TxHash) -> RepositoryResult<Option<ZkReceiptEnvelope>> {
        let Some(receipt_bytes) = self.db.get_cf(RepositoryCF::TxReceipt, &hash.0)? else {
            return Ok(None);
        };
        let receipt = decode_stored_receipt(&receipt_bytes)?;
        Ok(Some(receipt))
    }

    fn get_transaction_meta(&self, hash: TxHash) -> RepositoryResult<Option<TxMeta>> {
        let Some(meta_bytes) = self.db.get_cf(RepositoryCF::TxMeta, &hash.0)? else {
            return Ok(None);
        };
        let meta = TxMeta::decode(&mut meta_bytes.as_slice())?;
        Ok(Some(meta))
    }

    fn get_transaction_hash_by_sender_nonce(
        &self,
        sender: Address,
        nonce: TxNonce,
    ) -> RepositoryResult<Option<TxHash>> {
        let mut sender_and_nonce_key = Vec::with_capacity(20 + 8);
        sender_and_nonce_key.extend_from_slice(sender.as_slice());
        sender_and_nonce_key.extend_from_slice(&nonce.to_be_bytes());
        let Some(tx_hash_bytes) = self.db.get_cf(
            RepositoryCF::InitiatorAndNonceToHash,
            sender_and_nonce_key.as_slice(),
        )?
        else {
            return Ok(None);
        };
        let tx_hash = TxHash::from(
            <[u8; 32]>::try_from(tx_hash_bytes).expect("tx hash must be 32 bytes long"),
        );
        Ok(Some(tx_hash))
    }

    fn get_stored_transaction(&self, hash: TxHash) -> RepositoryResult<Option<StoredTxData>> {
        let Some(tx) = self.get_transaction(hash)? else {
            return Ok(None);
        };
        let Some(receipt) = self.get_transaction_receipt(hash)? else {
            return Ok(None);
        };
        let Some(mut meta) = self.get_transaction_meta(hash)? else {
            return Ok(None);
        };
        if meta.frame_fee_paid().is_none()
            && receipt.as_receipt().is_some_and(|r| r.frames.is_some())
            && let Some(block) = self.get_block_by_hash(meta.block_hash)?
        {
            meta.set_frame_fee(&tx, block.base_fee_per_gas);
        }
        Ok(Some(StoredTxData { tx, receipt, meta }))
    }

    fn get_latest_block(&self) -> u64 {
        *self.latest_block_number.borrow()
    }
}

#[cfg(test)]
mod frame_receipt_tests {
    use super::*;
    use alloy::primitives::{B256, hex};
    use zksync_os_types::{L2ToL1Log, ZkReceipt};
    #[test]
    fn rocksdb_roundtrips_typed_frames_and_previous_private_payments() {
        let raw = hex!(
            "06f83b831a26ab9482b6b71ec3c93c4b2d2ae4ff6e99c5fbf920b724e1c801c58307a12080c0c701c4822afb80c0c701c48253b880c0c780c4820bbe80c0"
        );
        let bridge_log = L2ToL1Log {
            key: B256::repeat_byte(3),
            ..Default::default()
        };
        let frame = ZkReceiptEnvelope::from_frame_bytes(&raw, vec![bridge_log.clone()]).unwrap();
        let prior = ZkReceiptEnvelope::PrivatePayment(ZkReceipt::default().with_bloom());
        let dir = tempfile::tempdir().unwrap();
        let key_a = B256::repeat_byte(0xa);
        let key_b = B256::repeat_byte(0xb);
        let tank = alloy::primitives::Address::new([0x58; 20]);
        let mut meta = TxMeta {
            block_hash: B256::ZERO,
            block_number: 1,
            block_timestamp: 10,
            tx_index_in_block: 0,
            effective_gas_price: 10,
            number_of_logs_before_this_tx: 0,
            gas_used: 10,
            contract_address: None,
            frame_fee_bytes: None,
            frame_fee_asset_bytes: None,
        };
        use alloy::primitives::U256;
        use zksync_os_types::{FrameFeeAsset, ObservedFrameFee};
        let asset = FrameFeeAsset::PrepaidZkSys { tank };
        meta.set_observed_frame_fee(ObservedFrameFee {
            tx_hash: key_a,
            payer: frame.as_receipt().unwrap().frames.as_ref().unwrap().payer,
            asset,
            reserved: U256::from(113),
            base: U256::from(100),
            tip: U256::from(13),
            refund: U256::ZERO,
        })
        .unwrap();
        {
            let db = RocksDB::<RepositoryCF>::new(dir.path()).unwrap();
            let mut batch = db.new_write_batch();
            batch.put_cf(
                RepositoryCF::TxReceipt,
                key_a.as_slice(),
                &encode_stored_receipt(&frame),
            );
            batch.put_cf(
                RepositoryCF::TxReceipt,
                key_b.as_slice(),
                &prior.encoded_2718(),
            );
            batch.put_cf(
                RepositoryCF::TxMeta,
                key_a.as_slice(),
                &alloy::rlp::encode(&meta),
            );
            db.write(batch).unwrap();
        }
        let db = RocksDB::<RepositoryCF>::new(dir.path()).unwrap();
        let (sender, _) = watch::channel(1);
        let repo = RepositoryDb {
            db,
            latest_block_number: sender,
        };
        let restored = repo.get_transaction_receipt(key_a).unwrap().unwrap();
        assert_eq!(restored.encoded_2718(), raw);
        assert_eq!(restored.l2_to_l1_logs(), &[bridge_log]);
        let meta = repo.get_transaction_meta(key_a).unwrap().unwrap();
        assert_eq!(meta.frame_fee_paid(), Some(U256::from(113)));
        assert_eq!(meta.effective_gas_price, 10);
        assert_eq!(meta.frame_fee_asset(), Some(asset));
        assert_eq!(repo.get_transaction_receipt(key_b).unwrap().unwrap(), prior);
    }
}
