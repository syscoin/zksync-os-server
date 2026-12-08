//! Immutable replay record for `zks/6`. Each transaction is one byte string
//! containing the exact EIP-2718 envelope. The negotiated profile selects its decoder.

use super::v3::BlockContext;
use crate::wire::ForcedPreimage;
use alloy::primitives::{B256, Bytes};
use alloy_rlp::{RlpDecodable, RlpEncodable};
use zksync_os_types::{L1TxSerialId, ProtocolSemanticVersion};

#[derive(Clone, Debug, PartialEq, Eq, Hash, RlpEncodable, RlpDecodable)]
pub struct ReplayRecord {
    pub block_context: BlockContext,
    pub starting_l1_priority_id: L1TxSerialId,
    pub transactions: Vec<Bytes>,
    pub previous_block_timestamp: u64,
    pub protocol_version: ProtocolSemanticVersion,
    pub block_output_hash: B256,
    pub force_preimages: Vec<ForcedPreimage>,
    pub starting_interop_root_id: u64,
    pub starting_migration_number: u64,
    pub starting_interop_fee_number: u64,
}
