use alloy::eips::Encodable2718;
use alloy::primitives::{Address, Log, U256};
use alloy::rlp::{self, Decodable, Encodable};
use alloy_rlp::{RlpDecodable, RlpEncodable};
use serde::{Deserialize, Serialize};

use super::{ZkReceipt, ZkReceiptEnvelope};
use crate::{FrameFeeAsset, L2ToL1Log};

const FRAME_TYPE: u8 = 6;
const MAX_FRAMES: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, RlpDecodable, RlpEncodable)]
pub struct FrameGas {
    #[serde(with = "alloy::serde::quantity")]
    pub execution: u64,
    #[serde(with = "alloy::serde::quantity")]
    pub state: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, RlpDecodable, RlpEncodable)]
#[serde(rename_all = "camelCase")]
pub struct FrameOutcome<T> {
    #[serde(with = "alloy::serde::quantity")]
    pub status: u8,
    pub gas_used: FrameGas,
    pub logs: Vec<T>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FrameReceiptData<T> {
    pub payer: Address,
    /// Derived RPC metadata, excluded from the EIP-2718 receipt payload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_fee_paid: Option<U256>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_fee_asset: Option<FrameFeeAsset>,
    pub frame_receipts: Vec<FrameOutcome<T>>,
}

impl<T> FrameReceiptData<T> {
    pub(super) fn map_logs<X>(self, mut f: impl FnMut(T) -> X) -> FrameReceiptData<X> {
        FrameReceiptData {
            payer: self.payer,
            frame_fee_paid: self.frame_fee_paid,
            frame_fee_asset: self.frame_fee_asset,
            frame_receipts: self
                .frame_receipts
                .into_iter()
                .map(|frame| FrameOutcome {
                    status: frame.status,
                    gas_used: frame.gas_used,
                    logs: frame.logs.into_iter().map(&mut f).collect(),
                })
                .collect(),
        }
    }
}

#[derive(RlpDecodable, RlpEncodable)]
struct Payload {
    cumulative_gas_used: u64,
    payer: Address,
    frames: Vec<FrameOutcome<Log>>,
}

impl ZkReceiptEnvelope {
    /// Called only for blocks whose selected guest emits EIP-8141 frame receipts.
    /// The older private payment guest also uses 0x06 with a different payload.
    pub fn from_frame_bytes(bytes: &[u8], l2_to_l1_logs: Vec<L2ToL1Log>) -> rlp::Result<Self> {
        let mut payload = bytes
            .strip_prefix(&[FRAME_TYPE])
            .ok_or(rlp::Error::Custom("unexpected frame receipt type"))?;
        let receipt = Payload::decode(&mut payload)?;
        if !payload.is_empty() {
            return Err(rlp::Error::UnexpectedLength);
        }
        if !(1..=MAX_FRAMES).contains(&receipt.frames.len()) {
            return Err(rlp::Error::Custom("invalid frame receipt count"));
        }
        for frame in &receipt.frames {
            if frame.logs.iter().any(|log| log.topics().len() > 4)
                || frame.status > 2
                || (frame.status != 1 && (!frame.logs.is_empty() || frame.gas_used.state != 0))
                || (frame.status == 2 && frame.gas_used.execution != 0)
            {
                return Err(rlp::Error::Custom("invalid frame outcome"));
            }
        }

        // A single RPC status summarizes whether every frame succeeded; only the
        // individual statuses and their surviving logs belong to the consensus receipt.
        let status = receipt.frames.iter().all(|fr| fr.status == 1).into();
        let logs = receipt
            .frames
            .iter()
            .flat_map(|fr| fr.logs.iter().cloned())
            .collect();
        let result = Self::PrivatePayment(
            ZkReceipt {
                status,
                cumulative_gas_used: receipt.cumulative_gas_used,
                logs,
                l2_to_l1_logs,
                frames: Some(FrameReceiptData {
                    payer: receipt.payer,
                    frame_fee_paid: None,
                    frame_fee_asset: None,
                    frame_receipts: receipt.frames,
                }),
            }
            .with_bloom(),
        );
        if result.encoded_2718().as_slice() != bytes {
            return Err(rlp::Error::Custom("noncanonical frame receipt"));
        }
        Ok(result)
    }

    pub(super) fn frame_payload_length(&self) -> Option<usize> {
        let Self::PrivatePayment(r) = self else {
            return None;
        };
        let frames = r.receipt.frames.as_ref()?;
        Some(
            r.receipt.cumulative_gas_used.length()
                + frames.payer.length()
                + frames.frame_receipts.length(),
        )
    }

    pub(super) fn encode_frame(&self, len: usize, out: &mut dyn rlp::BufMut) {
        let r = self.as_receipt().expect("receipt projection");
        let frames = r.frames.as_ref().expect("frame metadata");
        out.put_u8(FRAME_TYPE);
        rlp::Header {
            list: true,
            payload_length: len,
        }
        .encode(out);
        r.cumulative_gas_used.encode(out);
        frames.payer.encode(out);
        frames.frame_receipts.encode(out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::eips::{Decodable2718, Encodable2718};
    use alloy::primitives::{B256, Bytes, address, hex};

    // EELS Bogota 4e1f4b2e: first deploy, verify, rotate and install; then a reverted
    // application frame after the next successful rotation at the same sender.
    const INSTALLED: &[u8] = &hex!(
        "06f84983104cce9482b6b71ec3c93c4b2d2ae4ff6e99c5fbf920b724efc801c58307a12080c0ca01c782a739830409f2c0c701c482100780c0c701c482059880c0ca01c7826f458302fd00c0"
    );
    const REVERTED: &[u8] = &hex!(
        "06f83b831a26ab9482b6b71ec3c93c4b2d2ae4ff6e99c5fbf920b724e1c801c58307a12080c0c701c4822afb80c0c701c48253b880c0c780c4820bbe80c0"
    );

    #[test]
    fn eels_installed_and_reverted_receipts_remain_byte_exact() {
        for (raw, success, cumulative, statuses) in [
            (INSTALLED, true, 1_068_238, vec![1, 1, 1, 1, 1]),
            (REVERTED, false, 1_713_835, vec![1, 1, 1, 0]),
        ] {
            let receipt = ZkReceiptEnvelope::from_frame_bytes(raw, vec![]).unwrap();
            assert_eq!(receipt.encoded_2718(), raw);
            assert_eq!(receipt.status(), success);
            assert_eq!(receipt.cumulative_gas_used(), cumulative);
            let frames = receipt.as_receipt().unwrap().frames.as_ref().unwrap();
            assert_eq!(
                frames.payer,
                address!("82b6b71ec3c93c4b2d2ae4ff6e99c5fbf920b724")
            );
            assert_eq!(
                frames
                    .frame_receipts
                    .iter()
                    .map(|f| f.status)
                    .collect::<Vec<_>>(),
                statuses
            );
            let json = serde_json::to_value(receipt).unwrap();
            assert_eq!(json["frameReceipts"][0]["gasUsed"]["execution"], "0x7a120");
            assert_eq!(json["frameReceipts"][0]["gasUsed"]["state"], "0x0");
            assert!(ZkReceiptEnvelope::decode_2718(&mut &raw[..]).is_err());
        }
        let legacy =
            ZkReceiptEnvelope::<Log, L2ToL1Log>::PrivatePayment(ZkReceipt::default().with_bloom())
                .encoded_2718();
        assert!(ZkReceiptEnvelope::decode_2718(&mut &legacy[..]).is_ok());
        assert!(ZkReceiptEnvelope::from_frame_bytes(&legacy, vec![]).is_err());
    }

    #[test]
    fn observed_fee_asset_is_optional_rpc_metadata_only() {
        let mut receipt = ZkReceiptEnvelope::from_frame_bytes(REVERTED, vec![]).unwrap();
        let old_json = serde_json::to_value(&receipt).unwrap();
        assert!(old_json.get("frameFeeAsset").is_none());
        let frames = receipt
            .as_receipt_with_bloom_mut()
            .unwrap()
            .receipt
            .frames
            .as_mut()
            .unwrap();
        let tank = Address::new([0x58; 20]);
        frames.frame_fee_paid = Some(U256::from(125));
        frames.frame_fee_asset = Some(FrameFeeAsset::PrepaidZkSys { tank });
        assert_eq!(receipt.encoded_2718(), REVERTED);
        let json = serde_json::to_value(&receipt).unwrap();
        assert_eq!(json["frameFeePaid"], "0x7d");
        assert_eq!(json["frameFeeAsset"]["kind"], "prepaidZkSys");
        assert_eq!(
            json["frameFeeAsset"]["tank"],
            serde_json::to_value(tank).unwrap()
        );
    }

    #[test]
    fn logs_are_mapped_once_and_keep_their_frame_and_block_order() {
        let first = Log::new_unchecked(
            Address::ZERO,
            vec![B256::repeat_byte(1)],
            Bytes::from_static(b"one"),
        );
        let second = Log::new_unchecked(
            Address::ZERO,
            vec![B256::repeat_byte(2)],
            Bytes::from_static(b"two"),
        );
        let fr = |status, logs| FrameOutcome {
            status,
            logs,
            gas_used: FrameGas {
                execution: 0,
                state: 0,
            },
        };
        let payload = Payload {
            cumulative_gas_used: 100,
            payer: Address::ZERO,
            frames: vec![
                fr(1, vec![first.clone()]),
                fr(0, vec![]),
                fr(2, vec![]),
                fr(1, vec![second.clone()]),
            ],
        };
        let mut bytes = vec![FRAME_TYPE];
        payload.encode(&mut bytes);
        let receipt = ZkReceiptEnvelope::from_frame_bytes(&bytes, vec![]).unwrap();
        assert_eq!(receipt.logs(), &[first, second]);
        let mut index = 0;
        let mapped = receipt.map_logs(
            |_| {
                index += 1;
                index
            },
            |entry| entry,
        );
        assert_eq!(index, 2);
        assert_eq!(mapped.logs(), &[1, 2]);
        let frame_logs: Vec<_> = mapped
            .as_receipt()
            .unwrap()
            .frames
            .as_ref()
            .unwrap()
            .frame_receipts
            .iter()
            .map(|frame| frame.logs.as_slice())
            .collect();
        assert_eq!(frame_logs, vec![&[1][..], &[], &[], &[2]]);
    }
}
