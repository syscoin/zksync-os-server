//! Translate the matching V8 host observation without re-deriving its source.

use alloy::primitives::{Address, B256};
use zk_os_api_0_5_6::frame_receipt::{FrameFeeAsset as VmAsset, ObservedFrameFee as VmFee};
use zksync_os_types::{FrameFeeAsset, ObservedFrameFee};

pub(super) fn from_v8(observed: &[(usize, B256, VmFee)]) -> Vec<(usize, ObservedFrameFee)> {
    observed
        .iter()
        .map(|(index, hash, fee)| {
            let asset = match fee.asset() {
                VmAsset::NativeSys => FrameFeeAsset::NativeSys,
                VmAsset::PrepaidZkSys { tank } => FrameFeeAsset::PrepaidZkSys {
                    tank: Address::from(tank.to_be_bytes::<20>()),
                },
            };
            (
                *index,
                ObservedFrameFee {
                    tx_hash: *hash,
                    payer: Address::from(fee.payer().to_be_bytes::<20>()),
                    asset,
                    reserved: fee.reserved(),
                    base: fee.base(),
                    tip: fee.tip(),
                    refund: fee.refund(),
                },
            )
        })
        .collect()
}
