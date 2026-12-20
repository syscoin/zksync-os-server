use alloy::consensus::Transaction;
use alloy::primitives::{Address, B256, Bytes, U256};
use alloy::rlp::{RlpDecodable, RlpEncodable};
use serde::{Deserialize, Serialize};
use serde_with::serde_as;
use zksync_os_batch_types::BlockMerkleTreeData;
use zksync_os_interface::traits::AnyBlockContext;
use zksync_os_pipeline::HasBlockRangeEnd;
use zksync_os_types::{
    BlockOutput, BlockStartCursors, FrameFeeAsset, ObservedFrameFee, ProtocolSemanticVersion,
    ReplayTransaction, ZkEnvelope, ZkReceiptEnvelope, ZkTransaction,
};

#[derive(Debug, Clone, RlpEncodable, RlpDecodable)]
#[rlp(trailing)]
pub struct TxMeta {
    pub block_hash: B256,
    pub block_number: u64,
    pub block_timestamp: u64,
    pub tx_index_in_block: u64,
    pub effective_gas_price: u128,
    pub number_of_logs_before_this_tx: u64,
    pub gas_used: u64,
    pub contract_address: Option<Address>,
    /// Final frame charge, which can leave a remainder when divided by gas used.
    pub frame_fee_bytes: Option<Bytes>,
    /// Observed asset for new canonical Frames. Old records remain unknown.
    pub frame_fee_asset_bytes: Option<Bytes>,
}

impl TxMeta {
    /// SYSCOIN: older Frame rows stored floor(paid / gasUsed). With no blobs,
    /// paid = min(maxFee, (base + tip) * gasUsed). Since gasUsed <= maxGas,
    /// clamping that average to floor(maxFee / maxGas) recovers GASPRICE.
    /// New rows already have this price. Neither case needs a header lookup.
    pub fn rpc_gas_price(&self, tx: &ZkTransaction) -> u128 {
        if let ZkEnvelope::L2(zksync_os_types::L2Envelope::Frame(frame)) = tx.inner.inner()
            && frame.is_general()
        {
            return self.effective_gas_price.min(frame.max_fee_per_gas());
        }
        self.effective_gas_price
    }

    pub fn frame_fee_paid(&self) -> Option<U256> {
        self.frame_fee_bytes
            .as_ref()
            .and_then(|v| U256::try_from_be_slice(v))
    }

    pub fn frame_fee_asset(&self) -> Option<FrameFeeAsset> {
        self.frame_fee_paid()?;
        self.frame_fee_asset_bytes
            .as_ref()
            .and_then(|bytes| FrameFeeAsset::from_metadata_bytes(bytes))
    }

    /// Intended for validated, paired metadata from BlockOutput.
    pub fn set_observed_frame_fee(&mut self, fee: ObservedFrameFee) -> alloy::rlp::Result<()> {
        let paid = fee
            .paid()
            .ok_or(alloy::rlp::Error::Custom("invalid observed frame fee"))?;
        self.set_frame_fee_paid(paid);
        self.frame_fee_asset_bytes = Some(fee.asset.metadata_bytes());
        Ok(())
    }

    fn set_frame_fee_paid(&mut self, paid: U256) {
        // Fixed width distinguishes an explicit zero from absent trailing metadata.
        self.frame_fee_bytes = Some(Bytes::copy_from_slice(&paid.to_be_bytes::<32>()));
    }

    pub fn set_frame_fee(&mut self, tx: &ZkTransaction, base_fee: Option<u64>) {
        let ZkEnvelope::L2(zksync_os_types::L2Envelope::Frame(frame)) = tx.inner.inner() else {
            return;
        };
        if let Some(paid) = base_fee.and_then(|base| frame.charged_fee(base, self.gas_used)) {
            // Historical fallback: amount only. There is no persisted observation.
            self.frame_fee_asset_bytes = None;
            self.set_frame_fee_paid(paid);
        }
    }
}

#[derive(Debug, Clone)]
pub struct StoredTxData {
    pub tx: ZkTransaction,
    pub receipt: ZkReceiptEnvelope,
    pub meta: TxMeta,
}

/// Full data needed to replay a block - assuming storage is already in the correct state.
#[serde_as]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReplayRecord {
    pub block_context: BlockContext,
    #[serde_as(as = "Vec<ReplayTransaction>")]
    pub transactions: Vec<ZkTransaction>,
    /// The field is used to generate the prover input for the block in ProverInputGenerator.
    /// Will be moved to the BlockContext at some point
    pub previous_block_timestamp: u64,
    /// Version of the node that created this replay record.
    /// NOTE: Excluded from equality check, different node versions can produce identical blocks.
    pub node_version: semver::Version,
    /// Version of the protocol that was used to create this replay record.
    pub protocol_version: ProtocolSemanticVersion,
    /// Extension of traditional block hash (see hash_block_output)
    /// Used to confirm that we executed the replay correctly
    /// We need this because our header is missing a few important fields
    // TODO: We may want to add more information about block_output_hash (currently tracks only output, but different input can result in same output)
    pub block_output_hash: B256,
    /// Forced preimages to be included before the block execution.
    pub force_preimages: Vec<(B256, Vec<u8>)>,
    /// Cursors at the start of this block. Tracks where each L1 data source
    /// (priority txs, interop events, migrations, fee updates) left off.
    /// Flattened for serde backwards-compatibility with the old flat field layout.
    #[serde(flatten)]
    pub starting_cursors: BlockStartCursors,
}

impl PartialEq for ReplayRecord {
    fn eq(&self, other: &Self) -> bool {
        // Same as #[derive(PartialEq)], but without `node_version`.
        // During replay, we care about block identity, node_version is binary metadata.
        self.block_context == other.block_context
            && self.transactions == other.transactions
            && self.previous_block_timestamp == other.previous_block_timestamp
            && self.protocol_version == other.protocol_version
            && self.block_output_hash == other.block_output_hash
            && self.force_preimages == other.force_preimages
            && self.starting_cursors == other.starting_cursors
    }
}

impl ReplayRecord {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        block_context: BlockContext,
        transactions: Vec<ZkTransaction>,
        previous_block_timestamp: u64,
        node_version: semver::Version,
        protocol_version: ProtocolSemanticVersion,
        block_output_hash: B256,
        force_preimages: Vec<(B256, Vec<u8>)>,
        starting_cursors: BlockStartCursors,
    ) -> Self {
        let first_l1_tx_priority_id = transactions.iter().find_map(|tx| match tx.envelope() {
            ZkEnvelope::L1(l1_tx) => Some(l1_tx.priority_id()),
            _ => None,
        });
        if let Some(first_l1_tx_priority_id) = first_l1_tx_priority_id {
            assert_eq!(
                first_l1_tx_priority_id, starting_cursors.l1_priority_id,
                "First L1 tx priority id must match next_l1_priority_id"
            );
        }

        Self {
            block_context,
            transactions,
            previous_block_timestamp,
            node_version,
            protocol_version,
            block_output_hash,
            force_preimages,
            starting_cursors,
        }
    }
}

/// Chain's L1 finality status. Does not track last proved block as there is no need for it (yet).
#[derive(Clone, Debug)]
pub struct FinalityStatus {
    pub last_committed_block: u64,
    pub last_committed_batch: u64,
    pub last_executed_block: u64,
    pub last_executed_batch: u64,
    pub last_finalized_executed_block: u64,
    pub last_finalized_executed_batch: u64,
}

/// Message flowing from `TreeManager` → `ProverInputGenerator` / `BatchVerificationResponder`.
pub struct TreeBlock {
    pub output: BlockOutput,
    pub record: ReplayRecord,
    pub tree: BlockMerkleTreeData,
}

impl HasBlockRangeEnd for TreeBlock {
    fn block_number(&self) -> u64 {
        self.record.block_context.block_number
    }
    fn block_timestamp(&self) -> Option<u64> {
        Some(self.record.block_context.timestamp)
    }
}

impl HasBlockRangeEnd for ReplayRecord {
    fn block_number(&self) -> u64 {
        self.block_context.block_number
    }
    fn block_timestamp(&self) -> Option<u64> {
        Some(self.block_context.timestamp)
    }
}

/// Be careful when changing this struct as making non-backwards-compatible changes will make old
/// storage non-loadable.
#[derive(Clone, Copy, Debug, PartialEq, Default, Serialize, Deserialize)]
pub struct BlockContext {
    // Chain id is temporarily also added here (so that it can be easily passed from the oracle)
    // long term, we have to decide whether we want to keep it here, or add a separate oracle
    // type that would return some 'chain' specific metadata (as this class is supposed to hold block metadata only).
    pub chain_id: u64,
    pub block_number: u64,
    pub block_hashes: BlockHashes,
    pub timestamp: u64,
    pub eip1559_basefee: U256,
    pub pubdata_price: U256,
    pub native_price: U256,
    pub coinbase: Address,
    pub gas_limit: u64,
    pub pubdata_limit: u64,
    /// Source of randomness, currently holds the value of prevRandao.
    pub mix_hash: U256,
    /// Version of the ZKsync OS and its config to be used for this block.
    pub execution_version: u32,
    pub blob_fee: U256,
}

/// Array of previous block hashes.
/// Hash for block number N will be at index [256 - (current_block_number - N)]
/// (most recent will be at the end) if N is one of the most recent
/// 256 blocks.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BlockHashes(pub [U256; 256]);

impl BlockHashes {
    pub fn push(self, block_hash: B256) -> Self {
        Self(
            self.0
                .into_iter()
                .skip(1)
                .chain([U256::from_be_bytes(block_hash.0)])
                .collect::<Vec<_>>()
                .try_into()
                .unwrap(),
        )
    }
}

impl Default for BlockHashes {
    fn default() -> Self {
        Self([U256::ZERO; 256])
    }
}

impl serde::Serialize for BlockHashes {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        self.0.to_vec().serialize(serializer)
    }
}

impl<'de> serde::Deserialize<'de> for BlockHashes {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let vec: Vec<U256> = Vec::deserialize(deserializer)?;
        let array: [U256; 256] = vec
            .try_into()
            .map_err(|_| serde::de::Error::custom("Expected array of length 256"))?;
        Ok(Self(array))
    }
}

impl AnyBlockContext for BlockContext {
    fn chain_id(&self) -> u64 {
        self.chain_id
    }

    fn block_number(&self) -> u64 {
        self.block_number
    }

    fn block_hashes(&self) -> &[U256; 256] {
        &self.block_hashes.0
    }

    fn timestamp(&self) -> u64 {
        self.timestamp
    }

    fn eip1559_basefee(&self) -> U256 {
        self.eip1559_basefee
    }

    fn pubdata_price(&self) -> U256 {
        self.pubdata_price
    }

    fn native_price(&self) -> U256 {
        self.native_price
    }

    fn coinbase(&self) -> Address {
        self.coinbase
    }

    fn gas_limit(&self) -> u64 {
        self.gas_limit
    }

    fn pubdata_limit(&self) -> u64 {
        self.pubdata_limit
    }

    fn mix_hash(&self) -> U256 {
        self.mix_hash
    }

    fn blob_fee(&self) -> U256 {
        self.blob_fee
    }

    fn is_gateway(&self) -> bool {
        // This node never runs a Gateway chain; the VM interface still requires the flag.
        false
    }
}

#[cfg(test)]
mod fee_metadata_tests {
    use super::*;
    use alloy::rlp::{Decodable, Encodable};

    #[test]
    fn exact_fee_is_an_optional_trailing_field_in_historical_metadata() {
        let mut meta = TxMeta {
            block_hash: B256::ZERO,
            block_number: 1,
            block_timestamp: 2,
            tx_index_in_block: 0,
            effective_gas_price: 2,
            number_of_logs_before_this_tx: 0,
            gas_used: 3,
            contract_address: None,
            frame_fee_bytes: None,
            frame_fee_asset_bytes: None,
        };
        #[derive(RlpEncodable)]
        struct Prior(B256, u64, u64, u64, u128, u64, u64);
        let old = alloy::rlp::encode(Prior(B256::ZERO, 1, 2, 0, 2, 0, 3));
        let mut bytes = vec![];
        meta.encode(&mut bytes);
        assert_eq!(bytes, old);
        assert_eq!(
            TxMeta::decode(&mut old.as_slice())
                .unwrap()
                .frame_fee_paid(),
            None
        );
        meta.frame_fee_bytes = Some(Bytes::from_static(&[7]));
        let compact = alloy::rlp::encode(&meta);
        assert_eq!(
            TxMeta::decode(&mut compact.as_slice())
                .unwrap()
                .frame_fee_paid(),
            Some(U256::from(7))
        );
        for fee in [U256::ZERO, U256::from(7)] {
            meta.frame_fee_bytes = Some(Bytes::copy_from_slice(&fee.to_be_bytes::<32>()));
            let encoded = alloy::rlp::encode(&meta);
            let decoded = TxMeta::decode(&mut encoded.as_slice()).unwrap();
            assert_eq!(decoded.contract_address, None);
            assert_eq!(decoded.frame_fee_paid(), Some(fee));
            assert_eq!(decoded.frame_fee_asset(), None);
        }
    }

    #[test]
    fn observed_fee_and_asset_roundtrip_without_guessing_legacy_asset() {
        let mut meta = TxMeta {
            block_hash: B256::ZERO,
            block_number: 4,
            block_timestamp: 9,
            tx_index_in_block: 1,
            effective_gas_price: 1,
            number_of_logs_before_this_tx: 0,
            gas_used: 3,
            contract_address: None,
            frame_fee_bytes: None,
            frame_fee_asset_bytes: None,
        };
        let tank = Address::new([0x58; 20]);
        let fee = ObservedFrameFee {
            tx_hash: B256::with_last_byte(2),
            payer: Address::new([0x77; 20]),
            asset: FrameFeeAsset::PrepaidZkSys { tank },
            reserved: U256::from(11),
            base: U256::from(3),
            tip: U256::from(8),
            refund: U256::ZERO,
        };
        meta.set_observed_frame_fee(fee).unwrap();
        let encoded = alloy::rlp::encode(&meta);
        let decoded = TxMeta::decode(&mut encoded.as_slice()).unwrap();
        assert_eq!(decoded.frame_fee_paid(), Some(U256::from(11)));
        assert_eq!(decoded.effective_gas_price, 1);
        assert_eq!(
            decoded.frame_fee_asset(),
            Some(FrameFeeAsset::PrepaidZkSys { tank })
        );

        meta.set_observed_frame_fee(ObservedFrameFee {
            asset: FrameFeeAsset::NativeSys,
            reserved: U256::ZERO,
            base: U256::ZERO,
            tip: U256::ZERO,
            refund: U256::ZERO,
            ..fee
        })
        .unwrap();
        let encoded = alloy::rlp::encode(&meta);
        let decoded = TxMeta::decode(&mut encoded.as_slice()).unwrap();
        assert_eq!(decoded.frame_fee_asset(), Some(FrameFeeAsset::NativeSys));
        assert_eq!(decoded.frame_fee_paid(), Some(U256::ZERO));
        meta.frame_fee_bytes = None;
        assert_eq!(meta.frame_fee_asset(), None);
        meta.frame_fee_bytes = Some(Bytes::from_static(&[11]));
        meta.frame_fee_asset_bytes = Some(Bytes::from_static(&[0xff]));
        assert_eq!(meta.frame_fee_paid(), Some(U256::from(11)));
        assert_eq!(meta.frame_fee_asset(), None);
    }
}
