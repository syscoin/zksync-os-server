//! This module provides a unified interface for running blocks and simulating transactions.
//! When adding new ZKsync OS execution version, make sure it is handled in `run_block` and `simulate_tx` methods.
//! Also, update the `LATEST_EXECUTION_VERSION` constant accordingly.

use zk_os_forward_system::run::RunBlockForward as RunBlockForwardV6;
use zk_os_forward_system_0_0_28::run::RunBlockForward as RunBlockForwardV3;
use zk_os_forward_system_0_1_2::run::RunBlockForward as RunBlockForwardV4;
use zk_os_forward_system_0_2_10::run::RunBlockForward as RunBlockForwardV5;
use zk_os_forward_system_0_4_0::run::RunBlockForward as RunBlockForwardV7;
use zk_os_forward_system_0_5_6::run::RunBlockForward as RunBlockForwardV8;
use zksync_os_interface::error::InvalidTransaction;
use zksync_os_interface::tracing::{AnyTracer, AnyTxValidator};
use zksync_os_interface::traits::{
    EncodedTx, NoFriProofSidecar, PreimageSource, ReadStorage, RunBlock, SimulateTx,
    TxResultCallback, TxSource,
};
use zksync_os_interface::types::TxOutput;
use zksync_os_storage_api::BlockContext;

mod adapter;
pub mod apps;
#[cfg(feature = "v33-frame-admission-rehearsal")]
pub mod frame_fee_admission;
#[cfg(feature = "v33-frame-admission-rehearsal")]
mod frame_fee_observation;

pub use adapter::AbiTxSource;
use zksync_os_types::{BlockOutput, BlockPubdata, ExecutionVersion};
macro_rules! into_legacy_block_output {
    ($o:expr) => {{
        let output = $o;
        BlockOutput {
            header: output.header,
            tx_results: output.tx_results,
            frame_receipts: Default::default(),
            frame_fee_payments: Default::default(),
            storage_writes: output.storage_writes,
            account_diffs: output.account_diffs,
            published_preimages: output.published_preimages,
            pubdata: BlockPubdata::Bytes(output.pubdata),
            computational_native_used: output.computational_native_used,
        }
    }};
}

macro_rules! into_pubdata_used_block_output {
    ($o:expr) => {{
        let output = $o;
        BlockOutput {
            header: output.header,
            tx_results: output.tx_results,
            frame_receipts: Default::default(),
            frame_fee_payments: Default::default(),
            storage_writes: output.storage_writes,
            account_diffs: output.account_diffs,
            published_preimages: output.published_preimages,
            pubdata: BlockPubdata::Length(output.pubdata_used),
            computational_native_used: output.computational_native_used,
        }
    }};
}

/// A non-serializable pool reservation issued only by the ordinary private guest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdmittedFrame {
    hash: alloy::primitives::B256,
    reservation: alloy::primitives::U256,
}

impl AdmittedFrame {
    pub fn hash(&self) -> alloy::primitives::B256 {
        self.hash
    }
    pub fn reservation(&self) -> alloy::primitives::U256 {
        self.reservation
    }

    pub fn execute(
        tx: &zksync_os_types::L2Transaction,
        context: BlockContext,
        state: impl zksync_os_storage_api::ViewState,
    ) -> anyhow::Result<Self> {
        use alloy::consensus::Transaction;
        use zksync_os_interface::tracing::{NopTracer, NopValidator};
        use zksync_os_interface::traits::{NoopTxCallback, TxListSource};
        use zksync_os_types::{L2Envelope, ZksyncOsEncode};
        anyhow::ensure!(
            context.chain_id == 31337 && context.execution_version == ExecutionVersion::V8 as u32,
            "unsupported frame admission context"
        );
        let L2Envelope::Frame(frame) = tx.inner() else {
            anyhow::bail!("expected a frame envelope");
        };
        anyhow::ensure!(
            frame.is_general()
                && frame.claimed_sender() == tx.signer()
                && frame.chain_id() == Some(context.chain_id),
            "unexpected frame sender or chain"
        );
        let wire = zk_os_api_0_5_6::frame_wire::FrameTransaction::decode(frame.raw())
            .map_err(|_| anyhow::anyhow!("invalid frame wire"))?;
        let fees = wire
            .validate_static()
            .map_err(|_| anyhow::anyhow!("invalid frame limits"))?
            .fee_budget(context.eip1559_basefee, context.blob_fee)
            .map_err(|_| anyhow::anyhow!("invalid frame fee budget"))?;
        let reservation = fees
            .max_cost
            .checked_add(frame.value())
            .ok_or_else(|| anyhow::anyhow!("frame reservation overflow"))?;
        let output = run_block(
            context,
            state.clone(),
            state,
            TxListSource {
                transactions: vec![tx.clone().encode()].into(),
            },
            NoopTxCallback,
            &mut NopTracer,
            &mut NopValidator,
        )?;
        if let [Err(reason)] = output.tx_results.as_slice() {
            anyhow::bail!("canonical guest rejected frame: {reason:?}");
        }
        let receipt = output
            .frame_receipts
            .get(&0)
            .and_then(|r| r.as_receipt())
            .and_then(|r| r.frames.as_ref());
        anyhow::ensure!(
            matches!(output.tx_results.as_slice(), [Ok(_)])
                && receipt.is_some_and(|r| r.payer == tx.signer()),
            "private pool requires a self-paid frame admitted by the canonical guest"
        );
        Ok(Self {
            hash: *tx.hash(),
            reservation,
        })
    }
}

pub fn run_block<
    Storage: ReadStorage,
    PreimgSrc: PreimageSource,
    TrSrc: TxSource,
    TrCallback: TxResultCallback,
    Tracer: AnyTracer,
    Validator: AnyTxValidator,
>(
    block_context: BlockContext,
    mut storage: Storage,
    preimage_source: PreimgSrc,
    tx_source: TrSrc,
    tx_result_callback: TrCallback,
    tracer: &mut Tracer,
    validator: &mut Validator,
) -> Result<BlockOutput, anyhow::Error> {
    let execution_version: ExecutionVersion = block_context
        .execution_version
        .try_into()
        .expect("Unsupported ZKsync OS execution version");
    let output = match execution_version {
        ExecutionVersion::V1 | ExecutionVersion::V2 | ExecutionVersion::V3 => {
            let object = RunBlockForwardV3 {};
            let source = AbiTxSource::new(tx_source);
            let conversion_error = source.conversion_error();
            let output = object
                .run_block(
                    (),
                    block_context,
                    storage,
                    preimage_source,
                    source,
                    NoFriProofSidecar,
                    tx_result_callback,
                    tracer,
                    validator,
                )
                .map_err(|err| anyhow::anyhow!(err))
                .map(|o| into_legacy_block_output!(o));
            if let Some(error) = conversion_error.get() {
                anyhow::bail!("{error}");
            }
            output
        }
        ExecutionVersion::V4 => {
            let object = RunBlockForwardV4 {};
            object
                .run_block(
                    (),
                    block_context,
                    storage,
                    preimage_source,
                    tx_source,
                    NoFriProofSidecar,
                    tx_result_callback,
                    tracer,
                    validator,
                )
                .map_err(|err| anyhow::anyhow!(err))
                .map(|o| into_legacy_block_output!(o))
        }
        ExecutionVersion::V5 => {
            let object = RunBlockForwardV5 {};
            object
                .run_block(
                    (),
                    block_context,
                    storage,
                    preimage_source,
                    tx_source,
                    NoFriProofSidecar,
                    tx_result_callback,
                    tracer,
                    validator,
                )
                .map_err(|err| anyhow::anyhow!(err))
                .map(|o| into_legacy_block_output!(o))
        }
        ExecutionVersion::V6 => {
            let object = RunBlockForwardV6 {};
            object
                .run_block(
                    (),
                    block_context,
                    storage,
                    preimage_source,
                    tx_source,
                    NoFriProofSidecar,
                    tx_result_callback,
                    tracer,
                    validator,
                )
                .map_err(|err| anyhow::anyhow!(err))
                .map(|o| into_legacy_block_output!(o))
        }
        ExecutionVersion::V7 => {
            let chain_config = zksync_os_native_pig::v32_chain_config(block_context.chain_id)?;
            let object = RunBlockForwardV7 {
                fri_verifier_artifacts: None,
            };
            object
                .run_block(
                    chain_config,
                    block_context,
                    storage,
                    preimage_source,
                    tx_source,
                    NoFriProofSidecar,
                    tx_result_callback,
                    tracer,
                    validator,
                )
                .map_err(|err| anyhow::anyhow!(err))
                .map(|o| into_pubdata_used_block_output!(o))
        }
        ExecutionVersion::V8 => {
            use zk_os_api_0_5_6::frame_profile::{self, FrameProfile};
            let chain_id = block_context.chain_id;
            let profile = if chain_id == 31337 {
                let key = alloy::primitives::B256::from(frame_profile::marker_key().as_u8_array());
                frame_profile::from_marker(chain_id, storage.read(key).unwrap_or_default().0)
            } else {
                FrameProfile::Disabled
            };
            let source = adapter::FrameAttempts::new(tx_source);
            let frame_attempts = source.indices.clone();
            let chain_config = zksync_os_native_pig::v33_chain_config(block_context.chain_id)?;
            let object = RunBlockForwardV8 {
                fri_verifier_artifacts: None,
            };
            object
                .run_block_with_frame_receipts(
                    chain_config,
                    block_context,
                    storage,
                    preimage_source,
                    source,
                    NoFriProofSidecar,
                    tx_result_callback,
                    tracer,
                    validator,
                )
                .map_err(|err| anyhow::anyhow!(err))
                .and_then(|(output, receipts)| {
                    #[cfg(feature = "v33-frame-admission-rehearsal")]
                    let fees = frame_fee_observation::from_v8(&output.frame_fee_payments);
                    let mut block = into_pubdata_used_block_output!(output);
                    let attempts = frame_attempts.borrow();
                    let admitted = attempts
                        .iter()
                        .copied()
                        .filter(|i| block.tx_results.get(*i).is_some_and(Result::is_ok));
                    match profile {
                        FrameProfile::Canonical => anyhow::ensure!(
                            admitted.eq(receipts.iter().map(|(i, _)| *i)),
                            "general frame receipt set differs from admitted frame transactions"
                        ),
                        FrameProfile::Legacy => anyhow::ensure!(
                            receipts.is_empty(),
                            "legacy guest produced a canonical frame receipt"
                        ),
                        FrameProfile::Disabled | FrameProfile::Unsupported => anyhow::ensure!(
                            admitted.count() == 0 && receipts.is_empty(),
                            "inactive frame profile admitted a frame transaction"
                        ),
                    }
                    #[cfg(not(feature = "v33-frame-admission-rehearsal"))]
                    block.attach_frame_receipts(receipts)?;
                    #[cfg(feature = "v33-frame-admission-rehearsal")]
                    block.attach_observed_frame_receipts(receipts, fees)?;
                    Ok(block)
                })
        }
    }?;
    output.assert_pubdata_form_for_execution(execution_version);
    Ok(output)
}

pub fn simulate_tx<
    Storage: ReadStorage,
    PreimgSrc: PreimageSource,
    Tracer: AnyTracer,
    Validator: AnyTxValidator,
>(
    transaction: EncodedTx,
    block_context: BlockContext,
    storage: Storage,
    preimage_source: PreimgSrc,
    tracer: &mut Tracer,
    validator: &mut Validator,
) -> Result<Result<TxOutput, InvalidTransaction>, anyhow::Error> {
    let execution_version: ExecutionVersion = block_context
        .execution_version
        .try_into()
        .expect("Unsupported ZKsync OS execution version");
    match execution_version {
        ExecutionVersion::V1 | ExecutionVersion::V2 | ExecutionVersion::V3 => {
            let object = RunBlockForwardV3 {};
            object
                .simulate_tx(
                    (),
                    adapter::convert_tx_to_abi(transaction).map_err(anyhow::Error::msg)?,
                    block_context,
                    storage,
                    preimage_source,
                    tracer,
                    validator,
                )
                .map_err(|err| anyhow::anyhow!(err))
        }
        ExecutionVersion::V4 => {
            let object = RunBlockForwardV4 {};
            object
                .simulate_tx(
                    (),
                    transaction,
                    block_context,
                    storage,
                    preimage_source,
                    tracer,
                    validator,
                )
                .map_err(|err| anyhow::anyhow!(err))
        }
        ExecutionVersion::V5 => {
            let object = RunBlockForwardV5 {};
            object
                .simulate_tx(
                    (),
                    transaction,
                    block_context,
                    storage,
                    preimage_source,
                    tracer,
                    validator,
                )
                .map_err(|err| anyhow::anyhow!(err))
        }
        ExecutionVersion::V6 => {
            let object = RunBlockForwardV6 {};
            object
                .simulate_tx(
                    (),
                    transaction,
                    block_context,
                    storage,
                    preimage_source,
                    tracer,
                    validator,
                )
                .map_err(|err| anyhow::anyhow!(err))
        }
        ExecutionVersion::V7 => {
            let chain_config = zksync_os_native_pig::v32_chain_config(block_context.chain_id)?;
            let object = RunBlockForwardV7 {
                fri_verifier_artifacts: None,
            };
            object
                .simulate_tx(
                    chain_config,
                    transaction,
                    block_context,
                    storage,
                    preimage_source,
                    tracer,
                    validator,
                )
                .map_err(|err| anyhow::anyhow!(err))
        }
        ExecutionVersion::V8 => {
            let chain_config = zksync_os_native_pig::v33_chain_config(block_context.chain_id)?;
            let object = RunBlockForwardV8 {
                fri_verifier_artifacts: None,
            };
            object
                .simulate_tx(
                    chain_config,
                    transaction,
                    block_context,
                    storage,
                    preimage_source,
                    tracer,
                    validator,
                )
                .map_err(|err| anyhow::anyhow!(err))
        }
    }
}
