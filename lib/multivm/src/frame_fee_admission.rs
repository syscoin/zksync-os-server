//! Snapshot-bound, self-paid Frame admission. This deliberately performs no
//! state reads, publishes no transaction and activates no V33 profile. The
//! caller must resolve one canonical parent, run the VM against its matching
//! pending context, and read both nonce and funds from that same parent.

use alloy::primitives::{Address, B256, U256};
use zk_os_api_0_5_6::frame_receipt::{FrameFeeAsset, ObservedFrameFee};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Parent {
    pub chain_id: u64,
    pub block_hash: B256,
    pub state_root: B256,
    /// Commitment to the exact pending execution context (including prices),
    /// registered replay profile and pinned fee-tank runtime.
    pub execution_context: B256,
    pub fee_tank: Option<Address>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Intent {
    pub hash: B256,
    pub sender: Address,
    pub nonce: u64,
    /// Complete fee reserve from checked signed limits at this context.
    pub fee_reserve: U256,
    /// Sum of all native value in the authenticated frames.
    pub native_value: U256,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TankCredit {
    pub tank: Address,
    pub payer_credit: U256,
    pub total_credit: U256,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ParentFunds {
    pub parent: Parent,
    pub owner: Address,
    pub nonce: u64,
    pub native_balance: U256,
    /// Read from the pinned tank at `parent`, not a user-supplied override.
    /// If the pinned contract exists but the read failed, do not manufacture a zero.
    pub tank: Option<TankCredit>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FeeSource {
    Sys,
    Prepaid { tank: Address },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Rejected {
    WrongSnapshot,
    WrongAccount,
    WrongNonce,
    WrongVmReceipt,
    WrongPayer,
    WrongReservation,
    WrongSource,
    InvalidTank,
    InsufficientNativeValue,
    InsufficientFees,
    UnexpectedReplacement,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Hold {
    parent: Parent,
    intent: Intent,
    source: FeeSource,
    native: U256,
    prepaid: U256,
}

/// Host-stamped observation from exactly one non-persisting VM run. The
/// executor must capture the parent from the same read view it passes to
/// that run. An estimate or public JSON-RPC object cannot construct this.
pub struct VmFee<'a> {
    pub parent: Parent,
    pub hash: B256,
    pub observed: &'a ObservedFrameFee,
}

impl Hold {
    /// This is the only public constructor. It requires the VM's non-wire fee
    /// observation for the included exact transaction, not a ledger delta or
    /// an unsigned application estimate.
    pub fn from_vm(
        parent: Parent,
        intent: Intent,
        funds: ParentFunds,
        result: VmFee<'_>,
    ) -> Result<Self, Rejected> {
        let observed = result.observed;
        if observed
            .base()
            .checked_add(observed.tip())
            .and_then(|charged| charged.checked_add(observed.refund()))
            != Some(observed.reserved())
        {
            return Err(Rejected::WrongReservation);
        }
        let asset = match observed.asset() {
            FrameFeeAsset::NativeSys => FeeSource::Sys,
            FrameFeeAsset::PrepaidZkSys { tank } => FeeSource::Prepaid {
                tank: Address::from(tank.to_be_bytes::<20>()),
            },
        };
        Self::verify(
            parent,
            intent,
            funds,
            Receipt {
                parent: result.parent,
                tx_hash: result.hash,
                payer: Address::from(observed.payer().to_be_bytes::<20>()),
                source: asset,
                reserved: observed.reserved(),
            },
        )
    }

    fn verify(
        parent: Parent,
        intent: Intent,
        funds: ParentFunds,
        observed: Receipt,
    ) -> Result<Self, Rejected> {
        if observed.parent != parent {
            return Err(Rejected::WrongSnapshot);
        }
        if observed.tx_hash != intent.hash {
            return Err(Rejected::WrongVmReceipt);
        }
        // Scope matches the existing private sender-paid lane. A future sponsor
        // needs a distinct payer snapshot and its own pending-hold accounting.
        if observed.payer != intent.sender {
            return Err(Rejected::WrongPayer);
        }
        if observed.reserved != intent.fee_reserve {
            return Err(Rejected::WrongReservation);
        }

        let hold = Self::quote(parent, intent, funds)?;
        if observed.source != hold.source {
            return Err(Rejected::WrongSource);
        }
        Ok(hold)
    }

    fn quote(parent: Parent, intent: Intent, funds: ParentFunds) -> Result<Self, Rejected> {
        if funds.parent != parent {
            return Err(Rejected::WrongSnapshot);
        }
        if funds.owner != intent.sender {
            return Err(Rejected::WrongAccount);
        }
        if funds.nonce != intent.nonce {
            return Err(Rejected::WrongNonce);
        }
        let native_after_value = funds
            .native_balance
            .checked_sub(intent.native_value)
            .ok_or(Rejected::InsufficientNativeValue)?;

        let tank = match (parent.fee_tank, funds.tank) {
            (Some(pin), Some(tank))
                if pin != Address::ZERO
                    && pin == tank.tank
                    && tank.payer_credit <= tank.total_credit =>
            {
                Some(tank)
            }
            (None, None) => None,
            _ => return Err(Rejected::InvalidTank),
        };
        let source = match tank {
            Some(tank)
                if !intent.fee_reserve.is_zero() && tank.payer_credit >= intent.fee_reserve =>
            {
                FeeSource::Prepaid { tank: tank.tank }
            }
            _ if native_after_value >= intent.fee_reserve => FeeSource::Sys,
            _ => return Err(Rejected::InsufficientFees),
        };
        let (native, prepaid) = match source {
            FeeSource::Sys => (
                intent
                    .native_value
                    .checked_add(intent.fee_reserve)
                    .ok_or(Rejected::InsufficientFees)?,
                U256::ZERO,
            ),
            FeeSource::Prepaid { .. } => (intent.native_value, intent.fee_reserve),
        };
        Ok(Self {
            parent,
            intent,
            source,
            native,
            prepaid,
        })
    }

    /// Last check at insertion time. A head change, reorg, pricing change or
    /// different tank requires fresh VM admission, not retargeting a hold.
    pub fn recheck(&self, funds: ParentFunds) -> Result<(), Rejected> {
        let expected = Self::quote(self.parent, self.intent, funds)?;
        if expected != *self {
            return Err(Rejected::WrongSource);
        }
        Ok(())
    }

    pub fn source(&self) -> FeeSource {
        self.source
    }
    pub fn native(&self) -> U256 {
        self.native
    }
    pub fn prepaid(&self) -> U256 {
        self.prepaid
    }
    pub fn hash(&self) -> B256 {
        self.intent.hash
    }
    pub fn parent(&self) -> Parent {
        self.parent
    }
}

#[derive(Clone, Copy)]
struct Receipt {
    parent: Parent,
    tx_hash: B256,
    payer: Address,
    source: FeeSource,
    reserved: U256,
}

/// Isolated admission transition for one sender/nonce. Call while holding the
/// pool's insertion lock, after normal fee-bump policy. Never release the old
/// hold until the replacement was checked against the same snapshot.
pub fn replace_slot(
    slot: &mut Option<Hold>,
    expected_previous: Option<B256>,
    candidate: Hold,
    funds: ParentFunds,
) -> Result<(), Rejected> {
    candidate.recheck(funds)?;
    if slot.as_ref().map(Hold::hash) != expected_previous {
        return Err(Rejected::UnexpectedReplacement);
    }
    if let Some(previous) = slot {
        if previous.parent() != candidate.parent() {
            return Err(Rejected::WrongSnapshot);
        }
        if previous.intent.sender != candidate.intent.sender
            || previous.intent.nonce != candidate.intent.nonce
        {
            return Err(Rejected::UnexpectedReplacement);
        }
    }
    *slot = Some(candidate);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    const OWNER: Address = Address::new([1; 20]);
    const TANK: Address = Address::new([2; 20]);
    fn q(n: u64) -> U256 {
        U256::from(n)
    }
    fn parent() -> Parent {
        Parent {
            chain_id: 31337,
            block_hash: B256::with_last_byte(7),
            state_root: B256::with_last_byte(8),
            execution_context: B256::with_last_byte(9),
            fee_tank: Some(TANK),
        }
    }
    fn intent(fee: u64, value: u64) -> Intent {
        Intent {
            hash: B256::with_last_byte(10),
            sender: OWNER,
            nonce: 3,
            fee_reserve: q(fee),
            native_value: q(value),
        }
    }
    fn funds(native: u64, credit: u64) -> ParentFunds {
        ParentFunds {
            parent: parent(),
            owner: OWNER,
            nonce: 3,
            native_balance: q(native),
            tank: Some(TankCredit {
                tank: TANK,
                payer_credit: q(credit),
                total_credit: q(credit + 20),
            }),
        }
    }
    fn receipt(intent: Intent, source: FeeSource) -> Receipt {
        Receipt {
            parent: parent(),
            tx_hash: intent.hash,
            payer: OWNER,
            source,
            reserved: intent.fee_reserve,
        }
    }

    #[test]
    fn full_credit_pays_with_zero_sys_and_always_wins_at_the_boundary() {
        let requested = intent(8, 0);
        let prepaid = FeeSource::Prepaid { tank: TANK };
        for native in [0, 8] {
            let available = funds(native, 8);
            let hold =
                Hold::verify(parent(), requested, available, receipt(requested, prepaid)).unwrap();
            assert_eq!((hold.native(), hold.prepaid()), (q(0), q(8)));
            assert_eq!(
                Hold::verify(
                    parent(),
                    requested,
                    available,
                    receipt(requested, FeeSource::Sys)
                ),
                Err(Rejected::WrongSource)
            );
        }
    }

    #[test]
    fn never_splits_fees_or_uses_credit_as_native_value() {
        let requested = intent(8, 3);
        let native = receipt(requested, FeeSource::Sys);
        let prepaid = receipt(requested, FeeSource::Prepaid { tank: TANK });
        assert_eq!(
            Hold::verify(parent(), requested, funds(10, 7), native),
            Err(Rejected::InsufficientFees)
        );
        assert_eq!(
            Hold::verify(parent(), requested, funds(2, 90), prepaid),
            Err(Rejected::InsufficientNativeValue)
        );
        let hold = Hold::verify(parent(), requested, funds(3, 8), prepaid).unwrap();
        assert_eq!((hold.native(), hold.prepaid()), (q(3), q(8)));
        let hold = Hold::verify(parent(), requested, funds(11, 7), native).unwrap();
        assert_eq!((hold.native(), hold.prepaid()), (q(11), q(0)));
    }

    #[test]
    fn receipt_and_parent_binding_fail_closed() {
        let requested = intent(8, 3);
        let proper = receipt(requested, FeeSource::Sys);
        let available = funds(11, 0);
        for (receipt, error) in [
            (
                Receipt {
                    parent: Parent {
                        block_hash: B256::ZERO,
                        ..parent()
                    },
                    ..proper
                },
                Rejected::WrongSnapshot,
            ),
            (
                Receipt {
                    tx_hash: B256::ZERO,
                    ..proper
                },
                Rejected::WrongVmReceipt,
            ),
            (
                Receipt {
                    payer: TANK,
                    ..proper
                },
                Rejected::WrongPayer,
            ),
            (
                Receipt {
                    reserved: q(7),
                    ..proper
                },
                Rejected::WrongReservation,
            ),
        ] {
            assert_eq!(
                Hold::verify(parent(), requested, available, receipt),
                Err(error)
            );
        }
        let hold = Hold::verify(parent(), requested, available, proper).unwrap();
        for changed in [
            Parent {
                block_hash: B256::ZERO,
                ..parent()
            },
            Parent {
                state_root: B256::ZERO,
                ..parent()
            },
            Parent {
                execution_context: B256::ZERO,
                ..parent()
            },
            Parent {
                fee_tank: None,
                ..parent()
            },
        ] {
            assert_eq!(
                hold.recheck(ParentFunds {
                    parent: changed,
                    ..available
                }),
                Err(Rejected::WrongSnapshot)
            );
        }
        assert_eq!(
            hold.recheck(ParentFunds {
                nonce: 4,
                ..available
            }),
            Err(Rejected::WrongNonce)
        );
        assert_eq!(
            hold.recheck(ParentFunds {
                owner: TANK,
                ..available
            }),
            Err(Rejected::WrongAccount)
        );
        assert_eq!(
            hold.recheck(ParentFunds {
                tank: None,
                ..available
            }),
            Err(Rejected::InvalidTank)
        );
        assert_eq!(
            hold.recheck(ParentFunds {
                tank: Some(TankCredit {
                    tank: TANK,
                    payer_credit: q(1),
                    total_credit: q(0)
                }),
                ..available
            }),
            Err(Rejected::InvalidTank)
        );
    }

    #[test]
    fn replacement_swaps_atomically_without_double_reserving() {
        let available = funds(12, 8);
        let tx1 = intent(8, 1);
        let tx2 = Intent {
            hash: B256::with_last_byte(11),
            ..intent(9, 1)
        };
        let first = Hold::verify(
            parent(),
            tx1,
            available,
            receipt(tx1, FeeSource::Prepaid { tank: TANK }),
        )
        .unwrap();
        let second = Hold::verify(parent(), tx2, available, receipt(tx2, FeeSource::Sys)).unwrap();
        let mut slot = None;
        replace_slot(&mut slot, None, first, available).unwrap();
        assert_eq!(
            replace_slot(&mut slot, None, second, available),
            Err(Rejected::UnexpectedReplacement)
        );
        assert_eq!(
            replace_slot(&mut slot, Some(first.hash()), second, funds(9, 8)),
            Err(Rejected::InsufficientFees)
        );
        assert_eq!(slot, Some(first));
        replace_slot(&mut slot, Some(first.hash()), second, available).unwrap();
        assert_eq!(slot, Some(second));
        assert_eq!((second.native(), second.prepaid()), (q(10), q(0)));
    }

    #[test]
    fn free_frame_does_not_touch_prepaid_credit() {
        let requested = intent(0, 1);
        let hold = Hold::verify(
            parent(),
            requested,
            funds(1, 30),
            receipt(requested, FeeSource::Sys),
        )
        .unwrap();
        assert_eq!((hold.native(), hold.prepaid()), (q(1), q(0)));
    }
}
