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
use zk_os_api_0_5_6::frame_wire::{FrameMode, FrameTransaction};

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(try_from = "Wire")]
pub struct FrameEnvelope {
    raw: Bytes,
    sender: Address,
    pub(crate) id: B256,
    pub(crate) signing_hash: B256,
    budget: U256,
    chain_id: u64,
    nonce: u64,
    gas: u64,
    price: u128,
    tip: u128,
    projection: Projection,
    value: U256,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Projection {
    PrivateCall { to: Address, input: Bytes },
    General,
}

#[derive(Serialize, Deserialize)]
struct Wire {
    raw: Bytes,
    #[serde(rename = "frameProfile")]
    frame_profile: Option<String>,
}
#[derive(Serialize)]
struct RpcFrame<'a> {
    #[serde(with = "alloy::serde::quantity")]
    mode: u8,
    #[serde(with = "alloy::serde::quantity")]
    flags: u8,
    target: Option<Address>,
    limits: crate::FrameGas,
    value: U256,
    #[serde(with = "alloy::hex::serde")]
    data: &'a [u8],
}

impl Serialize for FrameEnvelope {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut tx = serializer
            .serialize_struct("FrameEnvelope", if self.is_general() { 13 } else { 11 })?;
        tx.serialize_field("raw", &self.raw)?;
        tx.serialize_field("hash", &self.id)?;
        tx.serialize_field("to", &self.rpc_to())?;
        tx.serialize_field("chainId", &U256::from(self.chain_id))?;
        tx.serialize_field("nonce", &U256::from(self.nonce))?;
        tx.serialize_field("gas", &U256::from(self.gas))?;
        tx.serialize_field("maxFeePerGas", &U256::from(self.price))?;
        if !self.is_general() {
            tx.serialize_field("maxPriorityFeePerGas", &U256::from(self.tip))?;
        }
        tx.serialize_field("maxTotalFee", &self.budget)?;
        tx.serialize_field("value", &self.value)?;
        tx.serialize_field("input", &self.input())?;
        if self.is_general() {
            // The scalar transaction projection cannot express multiple targets or per-frame gas.
            let wire = FrameTransaction::decode(&self.raw)
                .map_err(|_| serde::ser::Error::custom("invalid frame wire"))?;
            let frames: Vec<_> = wire
                .frames()
                .map(|f| {
                    let mode = match f.mode {
                        FrameMode::Default => 0u8,
                        FrameMode::Verify => 1,
                        FrameMode::Sender => 2,
                        FrameMode::Proof => 3,
                    };
                    RpcFrame {
                        mode,
                        flags: f.flags,
                        target: f.target.map(|a| Address::from(*a)),
                        limits: crate::FrameGas {
                            execution: f.execution_limit,
                            state: f.state_limit,
                        },
                        value: f.value,
                        data: f.data,
                    }
                })
                .collect();
            tx.serialize_field("frameProfile", "eip8141")?;
            tx.serialize_field("frames", &frames)?;
            tx.serialize_field(
                "maxPriorityFeePerGas",
                &wire.header().max_priority_fee_per_gas,
            )?;
        }
        tx.end()
    }
}
impl TryFrom<Wire> for FrameEnvelope {
    type Error = &'static str;
    fn try_from(w: Wire) -> Result<Self, Self::Error> {
        match w.frame_profile.as_deref() {
            None => Self::parse(&w.raw),
            Some("eip8141") => Self::parse_general(w.raw),
            Some(_) => Err("unsupported frame profile"),
        }
    }
}
impl FrameEnvelope {
    pub fn is_general(&self) -> bool {
        matches!(self.projection, Projection::General)
    }
    pub fn rpc_to(&self) -> Option<Address> {
        match self.projection {
            Projection::General => None,
            Projection::PrivateCall { to, .. } => Some(to),
        }
    }
    /// Structural validation suffices for decoding an already included transaction. The
    /// RPC must still run the selected guest against the sealed pre-state before admission.
    pub fn parse_general(raw: Bytes) -> Result<Self, &'static str> {
        let wire = FrameTransaction::decode(&raw).map_err(|_| "invalid frame wire")?;
        let header = wire.header();
        // Structural readers must be able to decode already included 5757
        // frames. This does not select a replay profile or admit them to RPC.
        let known_domain =
            header.chain_id == U256::from(31337) || header.chain_id == U256::from(5757);
        if !known_domain || wire.blob_hashes().len() != 0 {
            return Err("unsupported frame chain or blob sidecar");
        }
        let limits = wire
            .validate_static()
            .map_err(|_| "invalid frame constraints")?
            .gas();
        let gas = u64::try_from(limits.max_gas).map_err(|_| "gas exceeds local block range")?;
        let price = (header.max_fee / U256::from(gas)).saturating_to::<u128>();
        let tip = header
            .max_priority_fee_per_gas
            .min(U256::from(price))
            .saturating_to::<u128>();
        let sender = Address::from(*header.sender);
        let value = wire
            .frames()
            .filter(|f| f.target.is_some_and(|a| a != header.sender))
            .try_fold(U256::ZERO, |sum, f| sum.checked_add(f.value))
            .ok_or("transfers exceed local pool cost range")?;
        Ok(Self {
            sender,
            id: wire.transaction_hash().into(),
            signing_hash: wire.signature_hash().into(),
            budget: header.max_fee,
            chain_id: header.chain_id.to::<u64>(),
            nonce: header.nonce,
            gas,
            price,
            tip,
            value,
            projection: Projection::General,
            raw,
        })
    }
    /// Only the canonical no-blob profile settles the budget against charged gas.
    pub fn charged_fee(&self, base_fee: u64, gas_used: u64) -> Option<U256> {
        if !self.is_general() {
            return None;
        }
        let tx = FrameTransaction::decode(&self.raw).ok()?;
        tx.validate_static()
            .ok()?
            .charged_fee(gas_used, U256::from(base_fee), U256::ZERO)
            .ok()
    }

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
            chain_id: 31337,
            nonce: c.nonce,
            gas: c.max_gas,
            price,
            tip,
            value: c.value,
            projection: Projection::PrivateCall {
                to: c.recipient.into(),
                input: Bytes::copy_from_slice(data),
            },
        })
    }
}
impl Typed2718 for FrameEnvelope {
    fn ty(&self) -> u8 {
        6
    }
}
impl Encodable2718 for FrameEnvelope {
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
impl Decodable2718 for FrameEnvelope {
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
impl Transaction for FrameEnvelope {
    fn chain_id(&self) -> Option<u64> {
        Some(self.chain_id)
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
        // Alloy needs one TxKind. The outer frame transaction is never contract creation.
        // RPC presents its targets per frame and leaves the top-level recipient absent.
        TxKind::Call(self.rpc_to().unwrap_or(self.sender))
    }
    fn is_create(&self) -> bool {
        false
    }
    fn value(&self) -> U256 {
        self.value
    }
    fn input(&self) -> &Bytes {
        match &self.projection {
            Projection::PrivateCall { input, .. } => input,
            Projection::General => {
                static EMPTY: Bytes = Bytes::new();
                &EMPTY
            }
        }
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

    // Structural vector without proofs. The first action stands alone, the
    // next three form an atomic group, and the last repeats the checked call
    // without RequireTrue. None of these cases supplies an admission witness.
    fn require_true_wire() -> Vec<u8> {
        alloy::hex::decode(include_str!("../../tests/fixtures/require-true.hex").trim()).unwrap()
    }

    #[test]
    fn require_true_flag_is_signed_and_changes_identity() {
        let mut raw = require_true_wire();
        let frame = FrameTransaction::decode(&raw).unwrap();
        assert_eq!(frame.frames().nth(2).unwrap().flags, 0x0c);
        let signature = B256::from(frame.signature_hash());
        let id = B256::from(frame.transaction_hash());
        // Independently generated from ethers.encodeRlp and keccak256.
        assert_eq!(
            signature,
            alloy::primitives::b256!(
                "2985a00f50302317c85adf3c3033d159af1a0100f0071428fc6394ffd7a4647f"
            )
        );
        assert_eq!(
            id,
            alloy::primitives::b256!(
                "e674670e58519f41ef0b3a2422bf504b861ef8dda550c8260da4a648d1b75dba"
            )
        );
        assert_eq!(raw[55], 0x0c);
        raw[55] = 0x04;
        let unflagged = FrameEnvelope::parse_general(raw.into()).unwrap();
        assert_ne!(signature, unflagged.signing_hash);
        assert_ne!(id, unflagged.id);
    }

    #[test]
    fn require_true_rejects_unsupported_envelopes() {
        let mut raw = require_true_wire();
        // Keep the ordinary control valid while varying a single field.
        raw[55] = 0x04;
        assert!(FrameEnvelope::parse_general(raw.clone().into()).is_ok());
        // RequireTrue on a self-call without an explicit target.
        raw[33] = 0x08;
        assert!(FrameEnvelope::parse_general(raw.clone().into()).is_err());
        raw[33] = 0x80;
        for flags in [0x09, 0x0a, 0x0b, 0x0d, 0x18] {
            raw[55] = flags;
            assert!(FrameEnvelope::parse_general(raw.clone().into()).is_err());
        }
        raw[44] = 0x80;
        raw[55] = 0x08;
        raw[82] = 0x80;
        for mode in [0x80, 0x01, 0x03] {
            raw[54] = mode;
            assert!(FrameEnvelope::parse_general(raw.clone().into()).is_err());
        }
        raw[54] = 0x02;
        raw[57..77].fill(0x11);
        assert!(FrameEnvelope::parse_general(raw.into()).is_err());
    }

    #[test]
    #[ignore = "requires the pre-release v33 RequireTrue OS checkout"]
    fn require_true_survives_rpc_wire_storage_and_fee_projection() {
        for flags in [0x08, 0x0c] {
            let mut raw = require_true_wire();
            if flags == 0x08 {
                raw[44] = 0x80;
            }
            raw[55] = flags;
            let frame = FrameEnvelope::parse_general(raw.clone().into()).unwrap();
            let json = serde_json::to_value(&frame).unwrap();
            assert_eq!(json["frames"][2]["flags"], format!("0x{flags:x}"));
            assert_eq!(json["frames"][2]["value"], "0x9");
            assert_eq!(frame.value(), U256::from(18));
            assert_eq!(
                serde_json::from_value::<FrameEnvelope>(json).unwrap(),
                frame
            );
            let mut control = raw.clone();
            control[55] = if flags == 8 { 0x80 } else { 4 };
            let other = FrameEnvelope::parse_general(control.into()).unwrap();
            assert_eq!(frame.gas_limit(), other.gas_limit());
            assert_eq!(frame.charged_fee(1, 50000), other.charged_fee(1, 50000));
            let id = frame.id;
            let tx = ZkEnvelope::L2(L2Envelope::Frame(frame))
                .try_into_recovered()
                .unwrap();
            let restored = crate::ZkTransaction::from_storage_bytes(&tx.storage_bytes()).unwrap();
            assert_eq!(restored.hash(), &id);
            assert_eq!(restored.inner.encoded_2718(), raw);
        }
    }

    #[test]
    fn exact_final_fee_preserves_tight_cap_and_nonintegral_average() {
        use alloy::rlp::PayloadView;
        let original = alloy::hex::decode(
            include_str!("../../tests/fixtures/eip8141-proxy-install.hex").trim(),
        )
        .unwrap();
        let limit = FrameEnvelope::parse_general(original.clone().into())
            .unwrap()
            .gas_limit();
        let cap = limit + 37;
        let charged = limit / 2 - 100;
        let mut fee = vec![];
        alloy::rlp::encode_list::<_, u64>(&[cap, 4], &mut fee);
        let PayloadView::List(mut fields) = Header::decode_raw(&mut &original[1..]).unwrap() else {
            panic!("expected frame list")
        };
        fields[5] = &fee;
        let mut raw = vec![6];
        Header {
            list: true,
            payload_length: fields.iter().map(|f| f.len()).sum(),
        }
        .encode(&mut raw);
        for field in fields {
            raw.extend_from_slice(field);
        }
        let frame = FrameEnvelope::parse_general(raw.into()).unwrap();
        assert_eq!(frame.effective_gas_price(Some(1)), 1);
        assert_eq!(frame.charged_fee(1, charged), Some(U256::from(cap)));
        assert_eq!(cap / charged, 2);
        assert_ne!(cap % charged, 0);
    }

    #[test]
    fn structural_decode_recognizes_5757_without_admitting_other_domains() {
        use alloy::rlp::PayloadView;
        let original = alloy::hex::decode(
            include_str!("../../tests/fixtures/eip8141-proxy-install.hex").trim(),
        )
        .unwrap();
        let PayloadView::List(fields) = Header::decode_raw(&mut &original[1..]).unwrap() else {
            panic!("expected frame list")
        };
        for (domain, supported) in [(5757u64, true), (5758, false)] {
            let encoded_chain = alloy::rlp::encode(domain);
            let mut raw = vec![6];
            Header {
                list: true,
                payload_length: encoded_chain.len()
                    + fields[1..].iter().map(|f| f.len()).sum::<usize>(),
            }
            .encode(&mut raw);
            raw.extend_from_slice(&encoded_chain);
            for field in &fields[1..] {
                raw.extend_from_slice(field);
            }
            // Signature unchanged: only the structural reader is exercised.
            let decoded = FrameEnvelope::parse_general(raw.into());
            if supported {
                let frame = decoded.unwrap();
                assert_eq!(frame.chain_id(), Some(domain));
                assert_eq!(serde_json::to_value(&frame).unwrap()["chainId"], "0x167d");
            } else {
                assert!(decoded.is_err());
            }
        }
    }

    #[test]
    fn canonical_frame_uses_the_eels_wallet_id_across_wire_and_storage() {
        let bytes = Bytes::from(
            alloy::hex::decode(
                include_str!("../../tests/fixtures/eip8141-proxy-install.hex").trim(),
            )
            .unwrap(),
        );
        let frame = FrameEnvelope::parse_general(bytes.clone()).unwrap();
        assert_eq!(
            frame.id,
            alloy::primitives::b256!(
                "de9254e97d519f88d0a6ea649420df8456b54371307e83cb7996a00bdfb24b73"
            )
        );
        assert_eq!(
            frame.signing_hash,
            alloy::primitives::b256!(
                "8e7f281f78fea78ccb4092a1408848266ece2c92552e7cd46e6472d85b08b2fd"
            )
        );
        assert_ne!(frame.id, alloy::primitives::keccak256(&bytes));
        assert!(FrameEnvelope::parse(&bytes).is_err());
        let json = serde_json::to_value(&frame).unwrap();
        assert!(json["to"].is_null());
        assert_eq!(json["frames"].as_array().unwrap().len(), 5);
        let sender = frame.claimed_sender();
        let id = frame.id;
        let tx = ZkEnvelope::L2(L2Envelope::Frame(frame))
            .try_into_recovered()
            .unwrap();
        assert_eq!(tx.hash(), &id);
        let stored = tx.storage_bytes();
        assert_ne!(stored.as_slice(), bytes.as_ref());
        assert_eq!(
            crate::ZkTransaction::raw_stored_bytes(&stored),
            bytes.as_ref()
        );
        let restored = crate::ZkTransaction::from_storage_bytes(&stored).unwrap();
        assert_eq!(restored.hash(), &id);
        assert_eq!(restored.signer(), sender);
        assert_eq!(restored.inner.encoded_2718(), bytes.as_ref());
        assert!(
            matches!(restored.encode(), EncodedTx::Rlp(raw, addr) if raw == bytes.as_ref() && addr == sender)
        );
    }

    #[test]
    fn real_private_birth_retains_witness_sender_and_id() {
        let raw = alloy::hex::decode(
            include_str!("../../tests/fixtures/private-payment-birth.hex").trim(),
        )
        .unwrap();
        let tx = FrameEnvelope::parse(&raw).unwrap();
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
        assert!(FrameEnvelope::parse(&bad).is_err());
    }
}
