//! Signed Frame admission and reservations are local to one immutable parent.

use alloy::consensus::Transaction;
use alloy::primitives::{Address, B256, U256, keccak256, ruint::aliases::B160};
use anyhow::{anyhow, ensure};
use std::sync::Arc;
use zk_ee_0_5_6::{common_structs::derive_flat_storage_key, utils::Bytes32};
use zk_os_api_0_5_6::frame_profile::{
    ZKSYS_CHAIN_ID, ZKSYS_GAS_TANK_ADDRESS, ZKSYS_GAS_TANK_RUNTIME_HASH,
};
use zksync_os_storage_api::{BlockContext, ViewState};
use zksync_os_types::{
    ExecutionVersion, FrameFeeAsset, L2Envelope, L2Transaction, ObservedFrameFee, ZksyncOsEncode,
};

const TANK: Address = Address::new(ZKSYS_GAS_TANK_ADDRESS);

/// Read the registered runtime and both credit slots from the same view.
/// An undeployed tank permits native payment only.
pub fn prepaid_credit(
    view: &mut impl ViewState,
    sender: Address,
) -> anyhow::Result<Option<(U256, U256)>> {
    let Some(account) = view.get_account(TANK) else {
        return Ok(None);
    };
    if account.observable_bytecode_hash.is_zero() {
        return Ok(None);
    }
    ensure!(
        account.observable_bytecode_hash.as_u8_array() == ZKSYS_GAS_TANK_RUNTIME_HASH,
        "unexpected zkSYS gas tank runtime"
    );
    let mut read = |slot: B256| {
        let key = derive_flat_storage_key(
            &B160::from_be_bytes(TANK.into_array()),
            &Bytes32::from_array(slot.0),
        );
        U256::from_be_bytes(
            view.read(B256::from(key.as_u8_array()))
                .unwrap_or_default()
                .0,
        )
    };
    let mut input = [0u8; 64];
    input[12..32].copy_from_slice(sender.as_slice());
    let credit = read(keccak256(input));
    let total = read(B256::with_last_byte(1));
    ensure!(credit <= total, "inconsistent prepaid credit");
    Ok(Some((credit, total)))
}

/// Only a successful non-persisting signed guest run can create this token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdmittedFrame(Arc<Hold>);

impl AdmittedFrame {
    pub fn hash(&self) -> B256 {
        self.0.intent.hash
    }
    pub fn reservation(&self) -> U256 {
        self.0.native
    }
    pub fn parent(&self) -> (u64, B256) {
        (self.0.parent.number, self.0.parent.block_hash)
    }
    pub fn compatible_replacement(&self, old: &Self) -> bool {
        self.0.compatible_replacement(&old.0)
    }

    fn funds(
        view: &mut impl ViewState,
        owner: Address,
        parent: Parent,
    ) -> anyhow::Result<(ParentFunds, Option<B256>)> {
        let account = view.get_account(owner);
        let tank = if parent.chain_id == ZKSYS_CHAIN_ID {
            prepaid_credit(view, owner)?.map(|(payer_credit, total_credit)| TankCredit {
                tank: TANK,
                payer_credit,
                total_credit,
            })
        } else {
            None
        };
        let code = account
            .as_ref()
            .filter(|a| !a.bytecode_hash.is_zero())
            .map(|a| B256::from(a.bytecode_hash.as_u8_array()));
        Ok((
            ParentFunds {
                parent,
                owner,
                nonce: account.as_ref().map_or(0, |a| a.nonce),
                native_balance: account.map_or(U256::ZERO, |a| a.balance),
                tank,
            },
            code,
        ))
    }

    pub fn recheck(
        &self,
        tx: &L2Transaction,
        mut state: impl ViewState,
    ) -> Option<(u64, U256, Option<B256>)> {
        let hold = &self.0;
        if hold.intent.hash != *tx.hash()
            || hold.intent.sender != tx.signer()
            || tx.nonce() != hold.intent.nonce
            || tx.chain_id() != Some(hold.parent.chain_id)
        {
            return None;
        }
        let (funds, code) = Self::funds(&mut state, tx.signer(), hold.parent).ok()?;
        hold.recheck(funds).ok()?;
        Some((funds.nonce, funds.native_balance, code))
    }

    pub fn execute(
        tx: &L2Transaction,
        context: BlockContext,
        mut state: impl ViewState,
    ) -> anyhow::Result<Self> {
        use zksync_os_interface::tracing::{NopTracer, NopValidator};
        use zksync_os_interface::traits::{NoopTxCallback, TxListSource};
        ensure!(
            matches!(context.chain_id, 31337 | ZKSYS_CHAIN_ID)
                && context.execution_version == ExecutionVersion::V8 as u32,
            "unsupported frame admission context"
        );
        let L2Envelope::Frame(frame) = tx.inner() else {
            anyhow::bail!("expected a frame envelope");
        };
        ensure!(
            frame.is_general()
                && frame.claimed_sender() == tx.signer()
                && frame.chain_id() == Some(context.chain_id),
            "unexpected frame sender or chain"
        );
        let wire = zk_os_api_0_5_6::frame_wire::FrameTransaction::decode(frame.raw())
            .map_err(|_| anyhow!("invalid frame wire"))?;
        let fees = wire
            .validate_static()
            .map_err(|_| anyhow!("invalid frame limits"))?
            .fee_budget(context.eip1559_basefee, context.blob_fee)
            .map_err(|_| anyhow!("invalid frame fee budget"))?;
        let intent = Intent {
            hash: *tx.hash(),
            sender: tx.signer(),
            nonce: tx.nonce(),
            fee_reserve: fees.max_cost,
            native_value: frame.value(),
        };
        let parent = Parent {
            chain_id: context.chain_id,
            number: context
                .block_number
                .checked_sub(1)
                .ok_or_else(|| anyhow!("missing parent"))?,
            block_hash: B256::from(context.block_hashes.0[255]),
            prices: [
                context.eip1559_basefee,
                context.blob_fee,
                context.pubdata_price,
                context.native_price,
            ],
            fee_tank: None,
        };
        let (mut funds, _) = Self::funds(&mut state, tx.signer(), parent)?;
        funds.parent.fee_tank = funds.tank.map(|credit| credit.tank);
        let output = preflight_then_run(funds.parent, intent, funds, || {
            crate::run_block(
                context,
                state.clone(),
                state,
                TxListSource {
                    transactions: vec![tx.clone().encode()].into(),
                },
                NoopTxCallback,
                &mut NopTracer,
                &mut NopValidator,
            )
        })?;
        if let [Err(reason)] = output.tx_results.as_slice() {
            anyhow::bail!("canonical guest rejected frame: {reason:?}");
        }
        // attach_observed_frame_receipts already binds the exact fee to the receipt payer.
        ensure!(
            matches!(output.tx_results.as_slice(), [Ok(_)]),
            "expected one signed frame"
        );
        let observed = output
            .frame_fee_payments
            .get(&0)
            .ok_or_else(|| anyhow!("missing guest fee"))?;
        let hold = Hold::verify(funds.parent, intent, funds, *observed)
            .map_err(|e| anyhow!("unsupported frame reservation: {e:?}"))?;
        Ok(Self(Arc::new(hold)))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Parent {
    chain_id: u64,
    block_hash: B256,
    number: u64,
    prices: [U256; 4],
    fee_tank: Option<Address>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Intent {
    hash: B256,
    sender: Address,
    nonce: u64,
    /// Complete fee reserve from checked signed limits at this context.
    fee_reserve: U256,
    /// Sum of all native value in the authenticated frames.
    native_value: U256,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct TankCredit {
    tank: Address,
    payer_credit: U256,
    total_credit: U256,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ParentFunds {
    parent: Parent,
    owner: Address,
    nonce: u64,
    native_balance: U256,
    /// Read from the pinned tank at `parent`, not a user-supplied override.
    /// If the pinned contract exists but the read failed, do not manufacture a zero.
    tank: Option<TankCredit>,
}

// This is only a cheap rejection check. The signed guest execution and its
// observed payer remain mandatory before constructing an AdmittedFrame.
fn preflight_then_run<T>(
    parent: Parent,
    intent: Intent,
    funds: ParentFunds,
    run: impl FnOnce() -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    Hold::quote(parent, intent, funds)
        .map_err(|error| anyhow!("frame admission preflight rejected: {error:?}"))?;
    run()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Rejected {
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
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Hold {
    parent: Parent,
    intent: Intent,
    source: FrameFeeAsset,
    native: U256,
    prepaid: U256,
}

impl Hold {
    fn verify(
        parent: Parent,
        intent: Intent,
        funds: ParentFunds,
        observed: ObservedFrameFee,
    ) -> Result<Self, Rejected> {
        observed.paid().ok_or(Rejected::WrongReservation)?;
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
        if observed.asset != hold.source {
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
                FrameFeeAsset::PrepaidZkSys { tank: tank.tank }
            }
            _ if native_after_value >= intent.fee_reserve => FrameFeeAsset::NativeSys,
            _ => return Err(Rejected::InsufficientFees),
        };
        let (native, prepaid) = match source {
            FrameFeeAsset::NativeSys => (
                intent
                    .native_value
                    .checked_add(intent.fee_reserve)
                    .ok_or(Rejected::InsufficientFees)?,
                U256::ZERO,
            ),
            FrameFeeAsset::PrepaidZkSys { .. } => (intent.native_value, intent.fee_reserve),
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
    fn recheck(&self, funds: ParentFunds) -> Result<(), Rejected> {
        let expected = Self::quote(self.parent, self.intent, funds)?;
        if expected != *self {
            return Err(Rejected::WrongSource);
        }
        Ok(())
    }

    fn compatible_replacement(&self, old: &Self) -> bool {
        self.parent == old.parent
            && self.source == old.source
            && self.intent.sender == old.intent.sender
            && self.intent.nonce == old.intent.nonce
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const OWNER: Address = Address::new([1; 20]);
    fn q(n: u64) -> U256 {
        U256::from(n)
    }
    fn parent() -> Parent {
        Parent {
            chain_id: ZKSYS_CHAIN_ID,
            block_hash: B256::with_last_byte(7),
            number: 8,
            prices: [q(9); 4],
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
    fn receipt(intent: Intent, asset: FrameFeeAsset) -> ObservedFrameFee {
        ObservedFrameFee {
            tx_hash: intent.hash,
            payer: OWNER,
            asset,
            reserved: intent.fee_reserve,
            base: intent.fee_reserve,
            tip: U256::ZERO,
            refund: U256::ZERO,
        }
    }

    #[test]
    fn full_credit_pays_with_zero_sys_and_always_wins_at_the_boundary() {
        let requested = intent(8, 0);
        let prepaid = FrameFeeAsset::PrepaidZkSys { tank: TANK };
        for native in [0, 8] {
            let available = funds(native, 8);
            let hold =
                Hold::verify(parent(), requested, available, receipt(requested, prepaid)).unwrap();
            assert_eq!((hold.native, hold.prepaid), (q(0), q(8)));
            assert_eq!(
                Hold::verify(
                    parent(),
                    requested,
                    available,
                    receipt(requested, FrameFeeAsset::NativeSys)
                ),
                Err(Rejected::WrongSource)
            );
        }
    }

    #[test]
    fn known_funding_and_nonce_failures_do_not_run_the_guest() {
        let requested = intent(8, 3);
        for available in [
            funds(0, 0),
            funds(10, 7),
            funds(2, 90),
            ParentFunds {
                nonce: 4,
                ..funds(11, 0)
            },
        ] {
            let executed = std::cell::Cell::new(false);
            let result = preflight_then_run(parent(), requested, available, || {
                executed.set(true);
                Ok(())
            });
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("preflight rejected")
            );
            assert!(!executed.get());
        }
    }

    #[test]
    fn funded_preflight_still_requires_guest_success() {
        for (requested, available) in [
            (intent(8, 3), funds(11, 0)),
            (intent(8, 0), funds(0, 8)),
            (intent(8, 3), funds(3, 8)),
        ] {
            let executed = std::cell::Cell::new(false);
            let result: anyhow::Result<()> =
                preflight_then_run(parent(), requested, available, || {
                    executed.set(true);
                    anyhow::bail!("guest authorization rejected");
                });
            assert!(executed.get());
            assert_eq!(
                result.unwrap_err().to_string(),
                "guest authorization rejected"
            );
        }
    }

    #[test]
    fn never_splits_fees_or_uses_credit_as_native_value() {
        let requested = intent(8, 3);
        let native = receipt(requested, FrameFeeAsset::NativeSys);
        let prepaid = receipt(requested, FrameFeeAsset::PrepaidZkSys { tank: TANK });
        assert_eq!(
            Hold::verify(parent(), requested, funds(10, 7), native),
            Err(Rejected::InsufficientFees)
        );
        assert_eq!(
            Hold::verify(parent(), requested, funds(2, 90), prepaid),
            Err(Rejected::InsufficientNativeValue)
        );
        let hold = Hold::verify(parent(), requested, funds(3, 8), prepaid).unwrap();
        assert_eq!((hold.native, hold.prepaid), (q(3), q(8)));
        let hold = Hold::verify(parent(), requested, funds(11, 7), native).unwrap();
        assert_eq!((hold.native, hold.prepaid), (q(11), q(0)));
    }

    #[test]
    fn receipt_and_parent_binding_fail_closed() {
        let requested = intent(8, 3);
        let proper = receipt(requested, FrameFeeAsset::NativeSys);
        let available = funds(11, 0);
        for (receipt, error) in [
            (
                ObservedFrameFee {
                    refund: q(1),
                    ..proper
                },
                Rejected::WrongReservation,
            ),
            (
                ObservedFrameFee {
                    tx_hash: B256::ZERO,
                    ..proper
                },
                Rejected::WrongVmReceipt,
            ),
            (
                ObservedFrameFee {
                    payer: TANK,
                    ..proper
                },
                Rejected::WrongPayer,
            ),
            (
                ObservedFrameFee {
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
                number: 0,
                ..parent()
            },
            Parent {
                prices: [U256::ZERO; 4],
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
    fn replacement_requires_the_same_parent_and_asset() {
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
            receipt(tx1, FrameFeeAsset::PrepaidZkSys { tank: TANK }),
        )
        .unwrap();
        let second = Hold::verify(
            parent(),
            tx2,
            available,
            receipt(tx2, FrameFeeAsset::NativeSys),
        )
        .unwrap();
        assert!(!second.compatible_replacement(&first));
        let third = Hold::verify(
            parent(),
            tx2,
            funds(12, 12),
            receipt(tx2, FrameFeeAsset::PrepaidZkSys { tank: TANK }),
        )
        .unwrap();
        assert!(third.compatible_replacement(&first));
        assert!(
            !Hold {
                parent: Parent {
                    block_hash: B256::ZERO,
                    ..parent()
                },
                ..third
            }
            .compatible_replacement(&first)
        );
    }

    #[test]
    fn dropping_below_full_credit_does_not_retarget_a_pending_hold() {
        let request = intent(8, 3);
        let mut observed = receipt(request, FrameFeeAsset::PrepaidZkSys { tank: TANK });
        let hold = Hold::verify(parent(), request, funds(11, 8), observed).unwrap();
        assert_eq!(hold.recheck(funds(11, 7)), Err(Rejected::WrongSource));
        observed.asset = FrameFeeAsset::PrepaidZkSys { tank: OWNER };
        assert_eq!(
            Hold::verify(parent(), request, funds(11, 8), observed),
            Err(Rejected::WrongSource)
        );
        let native = receipt(request, FrameFeeAsset::NativeSys);
        let empty = Parent {
            fee_tank: None,
            ..parent()
        };
        let before = ParentFunds {
            parent: empty,
            tank: None,
            ..funds(11, 0)
        };
        assert_eq!(
            Hold::verify(empty, request, before, native).unwrap().native,
            q(11)
        );
        assert_eq!(
            Hold::verify(empty, request, before, observed),
            Err(Rejected::WrongSource)
        );
    }

    #[test]
    fn free_frame_does_not_touch_prepaid_credit() {
        let requested = intent(0, 1);
        let hold = Hold::verify(
            parent(),
            requested,
            funds(1, 30),
            receipt(requested, FrameFeeAsset::NativeSys),
        )
        .unwrap();
        assert_eq!((hold.native, hold.prepaid), (q(1), q(0)));
    }

    // The worker's synthetic tank and ERC-20 state precedes the two signed Frames
    // from the pinned zkOS api/tests/fixtures/pali-5757-prepaid.hex (u32 LE lengths).
    #[test]
    #[ignore = "requires synthetic PALI_FRAME_FIXTURE and a 64 MiB VM test stack"]
    fn pali_5757_signed_prepaid_admission() {
        let input = std::fs::read(std::env::var_os("PALI_FRAME_FIXTURE").unwrap()).unwrap();
        check_prepaid_pair(&input, 10_100, 946_201_368);
    }

    #[test]
    #[ignore = "requires zk_os_api_0_5_6/zksys-5757 and a 64 MiB VM test stack"]
    fn pali_5757_v1_signed_prepaid_admission() {
        // zkOS api/tests/canonical_frame_blocks.rs::check_prepaid_pair with
        // eels-pali-5757-server-v1.json and pali-5757-prepaid-v1.hex. The new
        // implementation needs a larger deployed proof budget without an approval key.
        let input = include_bytes!("../tests/fixtures/pali-5757-prepaid-v1.bin");
        check_prepaid_pair(input, 30_100, 966_341_368);
    }

    fn check_prepaid_pair(mut data: &[u8], deployed_proof_gas: u64, deployed_reserve: u64) {
        use std::collections::BTreeMap;
        use zksync_os_interface::{
            tracing::{NopTracer, NopValidator},
            traits::{NoopTxCallback, PreimageSource, ReadStorage, TxListSource},
            types::ExecutionResult,
        };
        use zksync_os_types::FrameEnvelope;
        #[derive(Clone, Default)]
        struct State {
            slots: BTreeMap<B256, B256>,
            preimages: BTreeMap<B256, Vec<u8>>,
        }
        impl ReadStorage for State {
            fn read(&mut self, key: B256) -> Option<B256> {
                self.slots.get(&key).copied()
            }
        }
        impl PreimageSource for State {
            fn get_preimage(&mut self, key: B256) -> Option<Vec<u8>> {
                self.preimages.get(&key).cloned()
            }
        }
        fn count(data: &mut &[u8]) -> usize {
            u32::from_le_bytes(data.split_off(..4).unwrap().try_into().unwrap()) as usize
        }
        fn bytes(data: &mut &[u8]) -> Vec<u8> {
            let len = count(data);
            data.split_off(..len).unwrap().to_vec()
        }
        fn word(data: &mut &[u8]) -> B256 {
            B256::from_slice(data.split_off(..32).unwrap())
        }
        let mut state = State::default();
        for _ in 0..count(&mut data) {
            state.slots.insert(word(&mut data), word(&mut data));
        }
        for _ in 0..count(&mut data) {
            state.preimages.insert(word(&mut data), bytes(&mut data));
        }
        let mut ctx = BlockContext {
            chain_id: ZKSYS_CHAIN_ID,
            block_number: 1,
            timestamp: 1001,
            eip1559_basefee: q(1000),
            pubdata_price: q(10),
            native_price: q(10),
            blob_fee: U256::ONE,
            coinbase: Address::new([0x53; 20]),
            mix_hash: U256::ONE,
            gas_limit: u64::MAX / 256,
            pubdata_limit: u64::MAX,
            execution_version: ExecutionVersion::V8 as u32,
            ..BlockContext::default()
        };
        let mut credit = q(10_000_000_000);
        for (nonce, proof_gas, reserve) in [
            (0, 10_100, 1_465_894_935),
            (2, deployed_proof_gas, deployed_reserve),
        ] {
            let frame = FrameEnvelope::parse_general(bytes(&mut data).into()).unwrap();
            let wire = zk_os_api_0_5_6::frame_wire::FrameTransaction::decode(frame.raw()).unwrap();
            let signed = wire.frames().next().unwrap();
            assert_eq!(signed.proof().unwrap().1.len(), 48 + 548);
            assert_eq!(signed.execution_limit, proof_gas);
            assert_eq!(frame.gas_limit() * 1_007, reserve);
            let sender = frame.claimed_sender();
            let tx = L2Transaction::new_unchecked(L2Envelope::Frame(frame), sender);
            assert_eq!(tx.nonce(), nonce);
            assert_eq!(state.balance(sender), U256::ZERO);
            assert_eq!(
                prepaid_credit(&mut state, sender).unwrap().unwrap().0,
                credit
            );
            let hold = AdmittedFrame::execute(&tx, ctx, state.clone()).unwrap();
            assert_eq!(hold.0.prepaid, q(reserve));
            assert_eq!(hold.reservation(), U256::ZERO);
            assert_eq!(hold.recheck(&tx, state.clone()).unwrap().1, U256::ZERO);
            let output = crate::run_block(
                ctx,
                state.clone(),
                state.clone(),
                TxListSource {
                    transactions: vec![tx.clone().encode()].into(),
                },
                NoopTxCallback,
                &mut NopTracer,
                &mut NopValidator,
            )
            .unwrap();
            let result = output.tx_results[0].as_ref().unwrap();
            assert!(matches!(
                result.execution_result,
                ExecutionResult::Success(_)
            ));
            let receipt = output.frame_receipts[&0].as_receipt().unwrap();
            assert_eq!(receipt.cumulative_gas_used, result.gas_used);
            let frames = receipt.frames.as_ref().unwrap();
            assert_eq!(frames.payer, sender);
            let proof = &frames.frame_receipts[0];
            assert_eq!(proof.status, 1);
            assert_eq!(proof.gas_used.execution, proof_gas);
            assert_eq!(proof.gas_used.state, 0);
            assert!(proof.logs.is_empty());
            let fee = output.frame_fee_payments[&0];
            assert_eq!(fee.tx_hash, hold.hash());
            assert_eq!(fee.payer, sender);
            assert_eq!(fee.base, q(result.gas_used * 1_000));
            assert_eq!(fee.tip, q(result.gas_used * 7));
            assert_eq!(fee.asset, FrameFeeAsset::PrepaidZkSys { tank: TANK });
            assert_eq!(fee.reserved, hold.0.prepaid);
            credit -= fee.paid().unwrap();
            state
                .slots
                .extend(output.storage_writes.into_iter().map(|w| (w.key, w.value)));
            state.preimages.extend(output.published_preimages);
            assert_eq!(
                prepaid_credit(&mut state, sender).unwrap().unwrap().0,
                credit
            );
            assert_eq!(state.balance(sender), U256::ZERO);
            assert!(hold.recheck(&tx, state.clone()).is_none());
            ctx.block_hashes = ctx.block_hashes.push(output.header.hash());
            ctx.block_number += 1;
            ctx.timestamp += 1;
            assert!(AdmittedFrame::execute(&tx, ctx, state.clone()).is_err());
            eprintln!(
                "signed Frame {} verified, nonce {nonce}, proof gas {proof_gas}, prepaid {reserve}, remaining {credit}",
                hold.hash()
            );
        }
        assert!(data.is_empty());
    }
}
