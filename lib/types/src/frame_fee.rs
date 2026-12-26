//! Host-only Frame fee observations. Never part of the protocol receipt bytes.

use alloy::primitives::{Address, B256, Bytes, U256};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum FrameFeeAsset {
    NativeSys,
    PrepaidZkSys { tank: Address },
}

impl FrameFeeAsset {
    /// Nonempty versioned tag for optional, trailing transaction metadata.
    pub fn metadata_bytes(self) -> Bytes {
        match self {
            Self::NativeSys => Bytes::from_static(&[1]),
            Self::PrepaidZkSys { tank } => {
                let mut bytes = [2; 21];
                bytes[1..].copy_from_slice(tank.as_slice());
                Bytes::copy_from_slice(&bytes)
            }
        }
    }

    pub fn from_metadata_bytes(bytes: &[u8]) -> Option<Self> {
        match bytes {
            [1] => Some(Self::NativeSys),
            [2, address @ ..] if address.len() == 20 => {
                let tank = Address::from_slice(address);
                (tank != Address::ZERO).then_some(Self::PrepaidZkSys { tank })
            }
            _ => None,
        }
    }
}

/// A copy of the host VM's observed settlement for one included attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ObservedFrameFee {
    pub tx_hash: B256,
    pub payer: Address,
    pub asset: FrameFeeAsset,
    pub reserved: U256,
    pub base: U256,
    pub tip: U256,
    pub refund: U256,
}

impl ObservedFrameFee {
    pub fn paid(self) -> Option<U256> {
        let paid = self.base.checked_add(self.tip)?;
        if paid.checked_add(self.refund) != Some(self.reserved) {
            return None;
        }
        if let FrameFeeAsset::PrepaidZkSys { tank } = self.asset
            && (tank == Address::ZERO || self.reserved.is_zero())
        {
            return None;
        }
        Some(paid)
    }
}
