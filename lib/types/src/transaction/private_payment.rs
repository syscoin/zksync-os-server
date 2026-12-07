use alloy::{
    consensus::Transaction,
    eips::{
        Decodable2718, Encodable2718, Typed2718,
        eip2718::{Eip2718Error, Eip2718Result},
    },
    primitives::{Address, B256, Bytes, TxKind, U256},
    rpc::types::{AccessList, SignedAuthorization},
};
use alloy_rlp::{BufMut, Header};
use serde::{Deserialize, Serialize};
use zk_os_api_0_5_6::dev_frame::VerifiedLocalCall;

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(try_from = "Wire")]
pub struct PrivatePayment {
    raw: Bytes,
    sender: Address,
    pub(crate) id: B256,
    pub(crate) signing_hash: B256,
    budget: U256,
    nonce: u64,
    gas: u64,
    price: u128,
    tip: u128,
    to: Address,
    value: U256,
    input: Bytes,
}

#[derive(Serialize, Deserialize)]
struct Wire {
    raw: Bytes,
}
impl Serialize for PrivatePayment {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut tx = serializer.serialize_struct("PrivatePayment", 11)?;
        tx.serialize_field("raw", &self.raw)?;
        tx.serialize_field("hash", &self.id)?;
        tx.serialize_field("to", &self.to)?;
        tx.serialize_field("chainId", &U256::from(31337))?;
        tx.serialize_field("nonce", &U256::from(self.nonce))?;
        tx.serialize_field("gas", &U256::from(self.gas))?;
        tx.serialize_field("maxFeePerGas", &U256::from(self.price))?;
        tx.serialize_field("maxPriorityFeePerGas", &U256::from(self.tip))?;
        tx.serialize_field("maxTotalFee", &self.budget)?;
        tx.serialize_field("value", &self.value)?;
        tx.serialize_field("input", &self.input)?;
        tx.end()
    }
}
impl TryFrom<Wire> for PrivatePayment {
    type Error = &'static str;
    fn try_from(w: Wire) -> Result<Self, Self::Error> {
        Self::parse(&w.raw)
    }
}
impl PrivatePayment {
    pub fn raw(&self) -> &Bytes {
        &self.raw
    }
    pub fn claimed_sender(&self) -> Address {
        self.sender
    }
    pub fn fee_budget(&self) -> U256 {
        self.budget
    }
    pub fn parse(raw: &[u8]) -> Result<Self, &'static str> {
        let verified =
            VerifiedLocalCall::parse(raw, 31337).map_err(|_| "invalid private payment claim")?;
        Self::from_verified(&verified)
    }
    pub fn from_verified(verified: &VerifiedLocalCall<'_>) -> Result<Self, &'static str> {
        let (raw, c, data) = (verified.raw(), verified.claim(), verified.data());
        let price = u128::try_from(c.max_fee / U256::from(c.max_gas))
            .map_err(|_| "fee out of pool range")?;
        let tip = u128::try_from(c.priority_fee.min(U256::from(price)))
            .map_err(|_| "tip out of pool range")?;
        Ok(Self {
            raw: Bytes::copy_from_slice(raw),
            sender: c.sender.into(),
            id: c.transaction_id.into(),
            signing_hash: c.signature_hash.into(),
            budget: c.max_fee,
            nonce: c.nonce,
            gas: c.max_gas,
            price,
            tip,
            to: c.recipient.into(),
            value: c.value,
            input: Bytes::copy_from_slice(data),
        })
    }
}
impl Typed2718 for PrivatePayment {
    fn ty(&self) -> u8 {
        6
    }
}
impl Encodable2718 for PrivatePayment {
    fn encode_2718_len(&self) -> usize {
        self.raw.len()
    }
    fn encode_2718(&self, out: &mut dyn BufMut) {
        out.put_slice(&self.raw);
    }
    fn trie_hash(&self) -> B256 {
        self.id
    }
}
impl Decodable2718 for PrivatePayment {
    fn typed_decode(ty: u8, buf: &mut &[u8]) -> Eip2718Result<Self> {
        if ty != 6 {
            return Err(Eip2718Error::UnexpectedType(ty));
        }
        let mut cursor = *buf;
        let header = Header::decode(&mut cursor)?;
        if !header.list || header.payload_length > 8191 {
            return Err(alloy_rlp::Error::Custom("invalid private payment list").into());
        }
        let len = buf.len() - cursor.len() + header.payload_length;
        if len >= 8192 || len > buf.len() {
            return Err(alloy_rlp::Error::Custom("invalid private payment length").into());
        }
        let mut raw = Vec::with_capacity(len + 1);
        raw.push(6);
        raw.extend_from_slice(&buf[..len]);
        let result = Self::parse(&raw).map_err(alloy_rlp::Error::Custom)?;
        *buf = &buf[len..];
        Ok(result)
    }
    fn fallback_decode(_: &mut &[u8]) -> Eip2718Result<Self> {
        Err(Eip2718Error::UnexpectedType(0))
    }
}
impl Transaction for PrivatePayment {
    fn chain_id(&self) -> Option<u64> {
        Some(31337)
    }
    fn nonce(&self) -> u64 {
        self.nonce
    }
    fn gas_limit(&self) -> u64 {
        self.gas
    }
    fn gas_price(&self) -> Option<u128> {
        None
    }
    fn max_fee_per_gas(&self) -> u128 {
        self.price
    }
    fn max_priority_fee_per_gas(&self) -> Option<u128> {
        Some(self.tip)
    }
    fn max_fee_per_blob_gas(&self) -> Option<u128> {
        None
    }
    fn priority_fee_or_price(&self) -> u128 {
        self.tip
    }
    fn effective_gas_price(&self, base: Option<u64>) -> u128 {
        base.map_or(self.price, |b| {
            self.price.min(u128::from(b).saturating_add(self.tip))
        })
    }
    fn is_dynamic_fee(&self) -> bool {
        true
    }
    fn kind(&self) -> TxKind {
        TxKind::Call(self.to)
    }
    fn is_create(&self) -> bool {
        false
    }
    fn value(&self) -> U256 {
        self.value
    }
    fn input(&self) -> &Bytes {
        &self.input
    }
    fn access_list(&self) -> Option<&AccessList> {
        None
    }
    fn blob_versioned_hashes(&self) -> Option<&[B256]> {
        None
    }
    fn authorization_list(&self) -> Option<&[SignedAuthorization]> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{L2Envelope, ZkEnvelope, ZksyncOsEncode};
    use alloy::consensus::transaction::SignerRecoverable;
    use zksync_os_interface::traits::EncodedTx;
    #[test]
    fn real_private_birth_retains_witness_sender_and_id() {
        let raw = alloy::hex::decode(
            include_str!("../../tests/fixtures/private-payment-birth.hex").trim(),
        )
        .unwrap();
        let tx = PrivatePayment::parse(&raw).unwrap();
        let sender = tx.claimed_sender();
        let id = tx.id;
        assert_ne!(id, alloy::primitives::keccak256(&raw));
        let env = L2Envelope::decode_2718(&mut raw.as_slice()).unwrap();
        assert!(env.recover_signer().is_err());
        assert_eq!(*env.tx_hash(), id);
        let replay = ZkEnvelope::L2(env).try_into_recovered().unwrap();
        assert_eq!(*replay.hash(), id);
        match replay.encode() {
            EncodedTx::Rlp(encoded, claimed) => {
                assert_eq!(encoded, raw);
                assert_eq!(claimed, sender);
            }
            _ => panic!("private payment must retain its wire bytes"),
        }
        let mut bad = raw;
        let at = bad.len() / 2;
        bad[at] ^= 1;
        assert!(PrivatePayment::parse(&bad).is_err());
    }
}
