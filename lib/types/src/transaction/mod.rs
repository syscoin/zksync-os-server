mod frame;
pub use frame::FrameEnvelope;
mod encode;
pub use encode::*;
mod l1;
pub use l1::*;
mod l2;
pub use l2::*;
mod system;
pub use system::*;

use std::fmt;

use crate::transaction::utils::BOOTLOADER_FORMAL_ADDRESS;
use alloy::consensus::crypto::RecoveryError;
use alloy::consensus::transaction::{Recovered, SignerRecoverable};
use alloy::consensus::{Transaction, TransactionEnvelope};
use alloy::eips::Encodable2718;
use alloy::primitives::{Address, B256, Bytes, TxNonce, U256};
use serde::{Deserialize, Serialize};
use std::hash::Hash;

/// ZKsync OS transaction envelope describing [EIP-2718] envelopes, custom L1->L2 transaction
/// envelope and custom transaction envelope for system transactions.
///
/// [EIP-2718]: https://eips.ethereum.org/EIPS/eip-2718
#[derive(Clone, Debug, TransactionEnvelope)]
#[envelope(alloy_consensus = alloy::consensus, tx_type_name = ZkTxType)]
pub enum ZkEnvelope {
    #[envelope(ty = 125)]
    System(SystemTxEnvelope),
    #[envelope(ty = 126)]
    Upgrade(L1UpgradeEnvelope),
    #[envelope(ty = 127)]
    L1(L1PriorityEnvelope),
    #[envelope(flatten)]
    L2(L2Envelope),
}

impl ZkEnvelope {
    /// Returns the [`ZkTxType`] of the inner transaction.
    pub const fn tx_type(&self) -> ZkTxType {
        match self {
            Self::System(_) => ZkTxType::System,
            Self::Upgrade(_) => ZkTxType::Upgrade,
            Self::L1(_) => ZkTxType::L1,
            Self::L2(l2_tx) => ZkTxType::L2(l2_tx.tx_type()),
        }
    }

    /// Recovers the signer of inner transaction and returns a `ZkTransaction`.
    pub fn try_into_recovered(self) -> Result<ZkTransaction, RecoveryError> {
        match self {
            Self::System(system_tx) => Ok(ZkTransaction::from(system_tx)),
            Self::Upgrade(upgrade_tx) => Ok(ZkTransaction::from(upgrade_tx)),
            Self::L1(l1_tx) => Ok(ZkTransaction::from(l1_tx)),
            Self::L2(L2Envelope::Frame(payment)) => {
                let sender = payment.claimed_sender();
                Ok(ZkTransaction::from(L2Transaction::new_unchecked(
                    L2Envelope::Frame(payment),
                    sender,
                )))
            }
            Self::L2(l2_tx) => Ok(ZkTransaction::from(SignerRecoverable::try_into_recovered(
                l2_tx,
            )?)),
        }
    }
}

/// ZKsync OS transaction with a known signer (usually EC recovered or simulated). Unlike alloy/reth
/// we mostly operate on this type as ZKsync OS expects signer to be provided externally (e.g., from
/// the sequencer). This could change in the future.
#[derive(Clone, Debug, PartialEq)]
pub struct ZkTransaction {
    pub inner: Recovered<ZkEnvelope>,
}

/// Lossless transaction representation used by local replay archives and block dumps.
pub struct ReplayTransaction;

/// Local records must select the decoder before reading a type-6 body. Network and
/// guest encodings always use the unmodified EIP-2718 bytes.
const GENERAL_FRAME_RECORD: [u8; 2] = [0, 1];

impl ZkTransaction {
    pub fn storage_bytes(&self) -> Vec<u8> {
        let envelope = self.inner.inner();
        let mut bytes = Vec::with_capacity(envelope.encode_2718_len() + 2);
        if matches!(envelope, ZkEnvelope::L2(L2Envelope::Frame(tx)) if tx.is_general()) {
            bytes.extend_from_slice(&GENERAL_FRAME_RECORD);
        }
        envelope.encode_2718(&mut bytes);
        bytes
    }

    pub fn raw_stored_bytes(bytes: &[u8]) -> &[u8] {
        bytes.strip_prefix(&GENERAL_FRAME_RECORD).unwrap_or(bytes)
    }

    pub fn from_storage_bytes(bytes: &[u8]) -> alloy::eips::eip2718::Eip2718Result<Self> {
        let envelope = if let Some(raw) = bytes.strip_prefix(&GENERAL_FRAME_RECORD) {
            let frame = FrameEnvelope::parse_general(Bytes::copy_from_slice(raw))
                .map_err(alloy::rlp::Error::Custom)?;
            ZkEnvelope::L2(L2Envelope::Frame(frame))
        } else {
            let mut remaining = bytes;
            let envelope = ZkEnvelope::decode_2718(&mut remaining)?;
            if !remaining.is_empty() {
                return Err(alloy::rlp::Error::UnexpectedLength.into());
            }
            envelope
        };
        envelope
            .try_into_recovered()
            .map_err(|_| alloy::rlp::Error::Custom("invalid stored sender").into())
    }

    pub fn rpc_recipient(&self) -> Option<Address> {
        match self.inner.inner() {
            ZkEnvelope::L2(L2Envelope::Frame(tx)) => tx.rpc_to(),
            _ => self.to(),
        }
    }
}

impl serde_with::SerializeAs<ZkTransaction> for ReplayTransaction {
    fn serialize_as<S: serde::Serializer>(
        source: &ZkTransaction,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        Bytes::from(source.storage_bytes()).serialize(serializer)
    }
}

impl<'de> serde_with::DeserializeAs<'de, ZkTransaction> for ReplayTransaction {
    fn deserialize_as<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<ZkTransaction, D::Error> {
        let bytes = Bytes::deserialize(deserializer)?;
        ZkTransaction::from_storage_bytes(&bytes).map_err(serde::de::Error::custom)
    }
}

impl bincode::Encode for ZkTransaction {
    fn encode<E: bincode::enc::Encoder>(
        &self,
        encoder: &mut E,
    ) -> Result<(), bincode::error::EncodeError> {
        self.storage_bytes().encode(encoder)
    }
}

impl<Context> bincode::Decode<Context> for ZkTransaction {
    fn decode<D: bincode::de::Decoder>(
        decoder: &mut D,
    ) -> Result<Self, bincode::error::DecodeError> {
        let bytes = Vec::<u8>::decode(decoder)?;
        Self::from_storage_bytes(&bytes)
            .map_err(|error| bincode::error::DecodeError::OtherString(error.to_string()))
    }
}

impl<'de, Context> bincode::BorrowDecode<'de, Context> for ZkTransaction {
    fn borrow_decode<D: bincode::de::BorrowDecoder<'de, Context = Context>>(
        decoder: &mut D,
    ) -> Result<Self, bincode::error::DecodeError> {
        use bincode::de::Decode;
        Self::decode(decoder)
    }
}

impl ZkTransaction {
    pub fn envelope(&self) -> &ZkEnvelope {
        self.inner.inner()
    }

    pub fn into_envelope(self) -> ZkEnvelope {
        self.inner.into_inner()
    }

    pub fn hash(&self) -> &B256 {
        match self.envelope() {
            ZkEnvelope::System(system_tx) => system_tx.hash(),
            ZkEnvelope::Upgrade(upgrade_tx) => upgrade_tx.hash(),
            ZkEnvelope::L1(l1_tx) => l1_tx.hash(),
            ZkEnvelope::L2(l2_tx) => l2_tx.hash(),
        }
    }

    pub fn signer(&self) -> Address {
        self.inner.signer()
    }

    pub fn nonce(&self) -> TxNonce {
        self.inner.nonce()
    }

    pub fn to(&self) -> Option<Address> {
        self.inner.to()
    }

    pub fn value(&self) -> U256 {
        self.inner.value()
    }

    pub fn input(&self) -> &Bytes {
        self.inner.input()
    }

    pub fn gas_limit(&self) -> u64 {
        self.inner.gas_limit()
    }

    pub const fn tx_type(&self) -> ZkTxType {
        self.inner.inner().tx_type()
    }

    pub fn into_parts(self) -> (ZkEnvelope, Address) {
        self.inner.into_parts()
    }

    pub fn as_system_tx_type(&self) -> Option<&SystemTxType> {
        match self.envelope() {
            ZkEnvelope::System(envelope) => Some(envelope.system_subtype()),
            _ => None,
        }
    }
}

impl From<SystemTxEnvelope> for ZkTransaction {
    fn from(value: SystemTxEnvelope) -> Self {
        Self {
            inner: Recovered::new_unchecked(ZkEnvelope::System(value), BOOTLOADER_FORMAL_ADDRESS),
        }
    }
}

impl From<L1UpgradeEnvelope> for ZkTransaction {
    fn from(value: L1UpgradeEnvelope) -> Self {
        let signer = value.inner.initiator;
        Self {
            inner: Recovered::new_unchecked(ZkEnvelope::Upgrade(value), signer),
        }
    }
}

impl From<L1PriorityEnvelope> for ZkTransaction {
    fn from(value: L1PriorityEnvelope) -> Self {
        let signer = value.inner.initiator;
        Self {
            inner: Recovered::new_unchecked(ZkEnvelope::L1(value), signer),
        }
    }
}

impl From<L2Transaction> for ZkTransaction {
    fn from(value: L2Transaction) -> Self {
        let (tx, signer) = value.into_parts();
        Self {
            inner: Recovered::new_unchecked(ZkEnvelope::L2(tx), signer),
        }
    }
}

impl fmt::Display for ZkTxType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::System => write!(f, "System"),
            Self::L2(tx) => tx.fmt(f),
            Self::L1 => write!(f, "L1"),
            Self::Upgrade => write!(f, "Upgrade"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::consensus::private::alloy_primitives;
    use alloy::primitives::TxKind;

    // Test vector from https://etherscan.io/tx/0x280cde7cdefe4b188750e76c888f13bd05ce9a4d7767730feefe8a0e50ca6fc4
    fn live_legacy_raw_tx() -> alloy_primitives::Bytes {
        alloy_primitives::bytes!(
            "f9015482078b8505d21dba0083022ef1947a250d5630b4cf539739df2c5dacb4c659f2488d880c46549a521b13d8b8e47ff36ab50000000000000000000000000000000000000000000066ab5a608bd00a23f2fe000000000000000000000000000000000000000000000000000000000000008000000000000000000000000048c04ed5691981c42154c6167398f95e8f38a7ff00000000000000000000000000000000000000000000000000000000632ceac70000000000000000000000000000000000000000000000000000000000000002000000000000000000000000c02aaa39b223fe8d0a0e5c4f27ead9083c756cc20000000000000000000000006c6ee5e31d828de241282b9606c8e98ea48526e225a0c9077369501641a92ef7399ff81c21639ed4fd8fc69cb793cfa1dbfab342e10aa0615facb2f1bcf3274a354cfe384a38d0cc008a11c2dd23a69111bc6930ba27a8"
        )
    }

    /// The replay archive (and block dumps) round-trip transactions through the [`ReplayTransaction`]
    /// `serde_as` adapter; the canonical EIP-2718 encoding is the only representation that is
    /// lossless for every transaction variant, so that is what the adapter must use.
    #[test]
    fn eip2718_serde_as_round_trips_via_canonical_2718_bytes() {
        #[serde_with::serde_as]
        #[derive(Serialize, Deserialize)]
        struct Wrapper {
            #[serde_as(as = "Vec<ReplayTransaction>")]
            txs: Vec<ZkTransaction>,
        }

        let system_tx: ZkTransaction = SystemTxEnvelope::set_sl_chain_id(11155111, 7).into();
        let l2_tx = ZkEnvelope::fallback_decode(&mut live_legacy_raw_tx().as_ref())
            .unwrap()
            .try_into_recovered()
            .unwrap();

        let wrapper = Wrapper {
            txs: vec![system_tx, l2_tx],
        };
        let json = serde_json::to_value(&wrapper).unwrap();
        for tx_json in json["txs"].as_array().unwrap() {
            assert!(
                tx_json.is_string(),
                "transaction must serialize as canonical 2718 bytes, got: {tx_json}"
            );
        }
        let decoded: Wrapper = serde_json::from_value(json).unwrap();
        assert_eq!(decoded.txs, wrapper.txs);
        assert_eq!(
            decoded.txs[1].storage_bytes(),
            live_legacy_raw_tx().as_ref()
        );
    }

    #[test]
    fn test_decode_live_legacy_tx() {
        use alloy_primitives::address;

        let raw_tx = live_legacy_raw_tx();
        let res = ZkEnvelope::fallback_decode(&mut raw_tx.as_ref()).unwrap();
        assert_eq!(res.tx_type(), ZkTxType::L2(TxType::Legacy));

        let tx = match res {
            ZkEnvelope::L2(L2Envelope::Legacy(tx)) => tx,
            _ => unreachable!(),
        };

        assert_eq!(tx.tx().chain_id(), Some(1));

        assert_eq!(
            tx.tx().to,
            TxKind::Call(address!("7a250d5630B4cF539739dF2C5dAcb4c659F2488D"))
        );
        assert_eq!(
            tx.hash().to_string(),
            "0x280cde7cdefe4b188750e76c888f13bd05ce9a4d7767730feefe8a0e50ca6fc4"
        );
        let from = tx.recover_signer().unwrap();
        assert_eq!(from, address!("a12e1462d0ceD572f396F58B6E2D03894cD7C8a4"));
    }
}
