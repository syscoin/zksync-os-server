use crate::trace_filter::{is_asset_tracker_root_call, without_ignored_roots};
use alloy::primitives::{Address, B256, Bytes, U256};
use alloy::rpc::types::trace::geth::{CallConfig, CallFrame, CallLogFrame};
use alloy::sol_types::{ContractError, GenericRevertReason};
use zk_os_api_0_5_6::{
    frame_receipt::Status,
    frame_wire::{FrameMode, FrameTransaction, constraints::ATOMIC_BATCH},
};
use zksync_os_evm_errors::EvmError;
use zksync_os_interface::error::InvalidTransaction;
use zksync_os_interface::tracing::{
    AnyTracer, AnyTxValidator, CallModifier, CallResult, EvmFrameInterface, EvmRequest,
    EvmResources, EvmTracer, NopTracer, NopValidator,
};
use zksync_os_interface::traits::{NoopTxCallback, TxListSource};
use zksync_os_interface::types::{ExecutionOutput, ExecutionResult, TxOutput};
use zksync_os_multivm::{run_block, simulate_tx};
use zksync_os_storage_api::{BlockContext, ViewState};
use zksync_os_types::{L2Envelope, ZkEnvelope, ZkTransaction, ZksyncOsEncode};

/// EVM max stack size.
pub const STACK_SIZE: usize = 1024;
/// zksync-os ergs per gas.
pub const ERGS_PER_GAS: u64 = 256;

/// Error message used when the VM terminates a transaction due to resource exhaustion
/// (out of native resources or pubdata limit exceeded).
pub(crate) const RESOURCE_EXHAUSTION_ERROR: &str =
    "ZKsync OS: out of execution resources or pubdata";
/// This message is used only for transactions whose top-level EVM execution succeeded,
/// but whose final tx result was flipped to revert by a post-execution bootloader check.
/// In the current bootloader implementation, that path is specific to pubdata charging.
/// If additional post-execution success-to-revert paths are introduced, this message and
/// the reconciliation logic must be revisited.
pub(crate) const POST_EXECUTION_PUBDATA_ERROR: &str =
    "execution reverted: insufficient gas to cover pubdata cost";

pub fn execute(
    tx: ZkTransaction,
    block_context: BlockContext,
    state_view: impl ViewState,
) -> anyhow::Result<Result<TxOutput, InvalidTransaction>> {
    execute_with(
        tx,
        block_context,
        state_view,
        &mut NopTracer,
        &mut NopValidator,
    )
}

/// Same as [`execute`] but threads caller-supplied tracer + validator
/// through the VM. The bootloader fires `validator.begin_tx` and
/// `validator.finish_tx` around EVM execution.
pub fn execute_with<T: AnyTracer, V: AnyTxValidator>(
    tx: ZkTransaction,
    block_context: BlockContext,
    state_view: impl ViewState,
    tracer: &mut T,
    validator: &mut V,
) -> anyhow::Result<Result<TxOutput, InvalidTransaction>> {
    let encoded_tx = tx.encode();

    simulate_tx(
        encoded_tx,
        block_context,
        state_view.clone(),
        state_view,
        tracer,
        validator,
    )
}

pub fn call_trace_simulate(
    tx: ZkTransaction,
    mut block_context: BlockContext,
    state_view: impl ViewState,
    call_config: CallConfig,
) -> anyhow::Result<CallFrame> {
    let mut tracer = CallTracer::new(call_config);
    let encoded_tx = tx.clone().encode();

    block_context.eip1559_basefee = U256::from(0);

    let tx_result = simulate_tx(
        encoded_tx,
        block_context,
        state_view.clone(),
        state_view,
        &mut tracer,
        &mut NopValidator,
    )?;

    tracer
        .transactions
        .pop()
        .ok_or_else(|| anyhow::anyhow!("no transaction traced"))?
        .resolve(&tx, tx_result.as_ref().ok(), call_config)
}

pub fn call_trace(
    txs: Vec<ZkTransaction>,
    block_context: BlockContext,
    state_view: impl ViewState,
    call_config: CallConfig,
) -> anyhow::Result<Vec<CallFrame>> {
    let mut tracer = CallTracer::new(call_config);
    let tx_source = TxListSource {
        transactions: txs.iter().cloned().map(|tx| tx.encode()).collect(),
    };
    let block_output = run_block(
        block_context,
        state_view.clone(),
        state_view,
        tx_source,
        NoopTxCallback,
        &mut tracer,
        &mut NopValidator,
    )?;

    anyhow::ensure!(
        tracer.transactions.len() == txs.len() && block_output.tx_results.len() == txs.len(),
        "expected {} transactions, recorded {} traces and {} results",
        txs.len(),
        tracer.transactions.len(),
        block_output.tx_results.len(),
    );
    let mut included = 0;
    tracer
        .transactions
        .into_iter()
        .zip(&txs)
        .zip(&block_output.tx_results)
        .map(|((mut trace, tx), result)| {
            if result.is_ok() {
                if !tracer.only_top_call
                    && let ZkEnvelope::L2(L2Envelope::Frame(frame)) = tx.envelope()
                    && frame.is_general()
                {
                    let receipt = block_output
                        .frame_receipts
                        .get(&included)
                        .and_then(|r| r.as_receipt()?.frames.as_ref())
                        .ok_or_else(|| anyhow::anyhow!("missing Frame receipt during replay"))?;
                    if receipt
                        .frame_receipts
                        .iter()
                        .any(|r| r.status == Status::Failed as u8)
                    {
                        mark_atomic_rollbacks(
                            &mut trace.roots,
                            frame,
                            receipt.frame_receipts.iter().map(|r| r.status),
                        )?;
                    }
                }
                included += 1;
            }
            trace.resolve(tx, result.as_ref().ok(), call_config)
        })
        .collect()
}

struct FinishedCalls {
    roots: Vec<CallFrame>,
    execution_succeeded: bool,
}

impl FinishedCalls {
    fn resolve(
        mut self,
        tx: &ZkTransaction,
        output: Option<&TxOutput>,
        config: CallConfig,
    ) -> anyhow::Result<CallFrame> {
        // A general Frame can make several independent calls, including setup and
        // verification. Use the signer's zero-value self-call as the Geth envelope.
        // Gas and status belong to the whole transaction, not to any one action.
        if matches!(tx.envelope(), ZkEnvelope::L2(L2Envelope::Frame(f)) if f.is_general()) {
            let output =
                output.ok_or_else(|| anyhow::anyhow!("included Frame rejected during replay"))?;
            let only_top_call = config.only_top_call.unwrap_or_default();
            let mut root = CallFrame {
                typ: "CALL".into(),
                from: tx.signer(),
                to: Some(tx.signer()),
                value: Some(U256::ZERO),
                gas: U256::from(tx.gas_limit()),
                gas_used: U256::from(output.gas_used),
                calls: if only_top_call {
                    Vec::new()
                } else {
                    self.roots
                },
                ..Default::default()
            };
            root.output = Some(match &output.execution_result {
                ExecutionResult::Success(
                    ExecutionOutput::Call(bytes) | ExecutionOutput::Create(bytes, _),
                ) => Bytes::copy_from_slice(bytes),
                ExecutionResult::Revert(bytes) => {
                    root.error = Some("execution reverted".into());
                    root.revert_reason = maybe_revert_reason(bytes);
                    Bytes::copy_from_slice(bytes)
                }
            });
            if !only_top_call && config.with_log.unwrap_or_default() {
                reconcile_frame_logs(&mut root, output);
            }
            return Ok(root);
        }

        anyhow::ensure!(self.roots.len() <= 1, "unexpected multiple EVM roots");
        if let Some(mut root) = self.roots.pop() {
            if let Some(output) = output {
                reconcile_trace_with_output(&mut root, output, self.execution_succeeded);
            }
            return Ok(root);
        }

        Ok(CallFrame {
            from: tx.signer(),
            gas: U256::from(tx.gas_limit()),
            gas_used: U256::from(tx.gas_limit()),
            to: tx.to(),
            input: tx.input().clone(),
            error: Some("transaction failed before execution".into()),
            value: Some(tx.value()),
            typ: if tx.to().is_some() { "CALL" } else { "CREATE" }.into(),
            ..Default::default()
        })
    }
}

// A failed atomic group rolls back earlier successes but keeps their
// individual success statuses. Native proofs, skipped actions and failures
// before EVM entry have no call frame, so pair only successful body calls.
fn mark_atomic_rollbacks(
    roots: &mut [CallFrame],
    frame: &zksync_os_types::FrameEnvelope,
    statuses: impl ExactSizeIterator<Item = u8>,
) -> anyhow::Result<()> {
    let wire = FrameTransaction::decode(frame.raw())
        .map_err(|_| anyhow::anyhow!("invalid Frame during replay"))?;
    anyhow::ensure!(
        wire.frames().len() == statuses.len(),
        "Frame receipt length mismatch"
    );
    let mut calls = roots
        .iter_mut()
        .filter(|c| c.typ == "CALL" && c.error.is_none());
    let mut pending = Vec::<&mut CallFrame>::new();
    for (action, status) in wire.frames().zip(statuses) {
        let joins_next = action.flags & ATOMIC_BATCH != 0;
        if status == Status::Failed as u8 {
            for prior in pending.drain(..) {
                prior.error = Some("atomic batch reverted".into());
            }
        } else if status == Status::Success as u8
            && matches!(action.mode, FrameMode::Default | FrameMode::Sender)
        {
            let call = calls
                .next()
                .ok_or_else(|| anyhow::anyhow!("missing Frame body call"))?;
            let target = action
                .target
                .map(|a| Address::from(*a))
                .unwrap_or(frame.claimed_sender());
            anyhow::ensure!(
                call.to == Some(target)
                    && call.input.as_ref() == action.data
                    && call.value == Some(action.value),
                "Frame body call differs from replay"
            );
            if joins_next {
                pending.push(call);
            }
        }
        if !joins_next {
            pending.clear();
        }
    }
    anyhow::ensure!(calls.next().is_none(), "extra Frame body call");
    Ok(())
}

// Atomic Frame actions can roll back earlier events without reverting the
// transaction. Keep per-call attribution only if it matches the receipt.
fn reconcile_frame_logs(root: &mut CallFrame, output: &TxOutput) {
    if root
        .iter()
        .flat_map(|call| &call.logs)
        .cloned()
        .map(CallLogFrame::into_log)
        .eq(output.logs.iter().cloned())
    {
        return;
    }
    let mut pending = vec![&mut *root];
    while let Some(call) = pending.pop() {
        call.logs.clear();
        pending.extend(&mut call.calls);
    }
    root.logs = output
        .logs
        .iter()
        .map(|log| CallLogFrame {
            address: Some(log.address),
            topics: Some(log.topics().to_vec()),
            data: Some(log.data.data.clone()),
            ..Default::default()
        })
        .collect();
}

/// Reconciles the tracer's view of a transaction with the actual execution result.
///
/// The tracer sees the EVM execution step but misses post-execution checks done by the
/// bootloader (e.g. pubdata cost verification). This function patches the trace only
/// when the top-level frame itself succeeded, but the final tx result is revert.
///
/// The error message below intentionally relies on the current bootloader invariant:
/// the only known post-execution success-to-revert transition is the pubdata charge
/// check. If that stops being true, this logic needs to be generalized.
fn reconcile_trace_with_output(
    frame: &mut CallFrame,
    tx_output: &TxOutput,
    top_level_execution_succeeded: bool,
) {
    if top_level_execution_succeeded
        && let ExecutionResult::Revert(revert_bytes) = &tx_output.execution_result
    {
        frame.gas_used = U256::from(tx_output.gas_used);
        frame.error = Some(POST_EXECUTION_PUBDATA_ERROR.to_string());
        frame.output = Some(Bytes::copy_from_slice(revert_bytes));
        frame.revert_reason = None;
        if frame.typ == "CREATE" || frame.typ == "CREATE2" {
            frame.to = None;
        }
    }
}

#[derive(Default)]
pub struct CallTracer {
    transactions: Vec<FinishedCalls>,
    unfinished_calls: Vec<CallFrame>,
    finished_calls: Vec<CallFrame>,
    current_call_depth: usize,
    current_tx_top_level_execution_succeeded: bool,
    collect_logs: bool,
    only_top_call: bool,

    create_operation_requested: Option<CreateType>,
}

#[derive(Debug)]
enum CreateType {
    Create,
    Create2,
}

impl CallTracer {
    fn new(config: CallConfig) -> Self {
        Self {
            collect_logs: config.with_log.unwrap_or_default(),
            only_top_call: config.only_top_call.unwrap_or_default(),
            ..Default::default()
        }
    }

    fn without_asset_tracker_root_frames(roots: Vec<CallFrame>) -> Vec<CallFrame> {
        without_ignored_roots(roots, |root| {
            is_asset_tracker_root_call(root.from, root.to, root.input.as_ref())
        })
    }
}

impl AnyTracer for CallTracer {
    fn as_evm(&mut self) -> Option<&mut impl EvmTracer> {
        Some(self)
    }
}

impl EvmTracer for CallTracer {
    fn on_new_execution_frame(&mut self, request: impl EvmRequest) {
        self.current_call_depth += 1;

        if !self.only_top_call || self.current_call_depth == 1 {
            // Top-level deployment (initiated by EOA) won't trigger `on_create_request` hook
            // This is always a CREATE
            if self.current_call_depth == 1 && request.modifier() == CallModifier::Constructor {
                self.create_operation_requested = Some(CreateType::Create);
            }

            self.unfinished_calls.push(CallFrame {
                from: request.caller(),
                gas: U256::from(request.resources().ergs / ERGS_PER_GAS),
                gas_used: U256::ZERO, // will be populated later
                to: Some(request.callee()),
                input: Bytes::copy_from_slice(request.input()),
                output: None,        // will be populated later
                error: None,         // can be populated later
                revert_reason: None, // can be populated later
                calls: vec![],       // will be populated later
                logs: vec![],        // will be populated later
                value: if request.modifier() == CallModifier::Static {
                    // STATICCALL frames don't have `value`
                    None
                } else {
                    Some(request.nominal_token_value())
                },
                typ: match request.modifier() {
                    CallModifier::NoModifier => "CALL",
                    CallModifier::Constructor => {
                        match self
                            .create_operation_requested
                            .as_ref()
                            .expect("Should exist")
                        {
                            CreateType::Create => "CREATE",
                            CreateType::Create2 => "CREATE2",
                        }
                    }
                    CallModifier::Delegate | CallModifier::DelegateStatic => "DELEGATECALL",
                    CallModifier::Static => "STATICCALL",
                    CallModifier::EVMCallcode | CallModifier::EVMCallcodeStatic => "CALLCODE",
                    // Call types below are unused and are not expected to be present in the trace
                    CallModifier::ZKVMSystem => {
                        panic!("unexpected call type: ZKVMSystem")
                    }
                    CallModifier::ZKVMSystemStatic => {
                        panic!("unexpected call type: ZKVMSystemStatic")
                    }
                }
                .to_string(),
                ..Default::default()
            })
        }

        // Reset flag, required data is consumed
        if self.create_operation_requested.is_some() {
            self.create_operation_requested = None;
        }
    }

    fn after_execution_frame_completed(&mut self, result: Option<(EvmResources, CallResult)>) {
        assert_ne!(self.current_call_depth, 0);
        let is_top_level_frame = self.current_call_depth == 1;
        let top_level_execution_succeeded =
            matches!(&result, Some((_, CallResult::Successful { .. })));

        if !self.only_top_call || self.current_call_depth == 1 {
            let mut finished_call = self.unfinished_calls.pop().expect("Should exist");

            match result {
                Some((resources, result)) => {
                    finished_call.gas_used = finished_call
                        .gas
                        .saturating_sub(U256::from(resources.ergs / ERGS_PER_GAS));

                    match result {
                        CallResult::Failed { returndata } => {
                            if is_top_level_frame {
                                finished_call
                                    .error
                                    .get_or_insert_with(|| "execution reverted".into());
                            }
                            finished_call.revert_reason = maybe_revert_reason(returndata);
                            finished_call.output = Some(Bytes::copy_from_slice(returndata));
                            if finished_call.typ == "CREATE" || finished_call.typ == "CREATE2" {
                                // Clear `to` field as no contract was created
                                finished_call.to = None;
                            }
                        }
                        CallResult::Successful { returndata } => {
                            if finished_call.typ == "CREATE" || finished_call.typ == "CREATE2" {
                                // output should be already populated in `on_bytecode_change` hook
                            } else {
                                finished_call.output = Some(Bytes::copy_from_slice(returndata));
                            }
                        }
                    };
                }
                None => {
                    // Some unexpected internal failure happened (maybe out of native resources)
                    // Should revert whole tx
                    finished_call.gas_used = finished_call.gas;
                    finished_call.output = None;
                    finished_call.revert_reason = None;
                    if finished_call.typ == "CREATE" || finished_call.typ == "CREATE2" {
                        // Clear `to` field as no contract was created
                        finished_call.to = None;
                    }

                    if self.current_call_depth == 1 {
                        // Add error info to the top-level call

                        // Note: we can't distinguish runtime resources exhaustion from fatal internal errors here.
                        // Tracer should not be used if VM panics.
                        finished_call.error = Some(RESOURCE_EXHAUSTION_ERROR.to_string());
                    }
                }
            }

            if is_top_level_frame {
                self.current_tx_top_level_execution_succeeded &= top_level_execution_succeeded;
            }
            if let Some(parent_call) = self.unfinished_calls.last_mut() {
                parent_call.calls.push(finished_call);
            } else {
                self.finished_calls.push(finished_call);
            }
        }

        self.current_call_depth -= 1;

        // Reset flag in case if frame terminated due to out-of-native / other internal ZKsync OS error
        if self.create_operation_requested.is_some() {
            self.create_operation_requested = None;
        }
    }

    fn begin_tx(&mut self, _calldata: &[u8]) {
        self.current_call_depth = 0;
        self.current_tx_top_level_execution_succeeded = true;
        self.finished_calls.clear();

        // Sanity check
        assert!(self.create_operation_requested.is_none());
    }

    fn finish_tx(&mut self) {
        assert_eq!(self.current_call_depth, 0);
        assert!(self.unfinished_calls.is_empty());

        // Sanity check
        assert!(self.create_operation_requested.is_none());

        let roots =
            Self::without_asset_tracker_root_frames(std::mem::take(&mut self.finished_calls));
        self.transactions.push(FinishedCalls {
            roots,
            execution_succeeded: self.current_tx_top_level_execution_succeeded,
        });
    }

    fn on_event(&mut self, address: Address, topics: Vec<B256>, data: &[u8]) {
        if self.only_top_call && self.current_call_depth > 1 {
            return;
        }

        if self.collect_logs {
            let call = self.unfinished_calls.last_mut().expect("Should exist");
            call.logs.push(CallLogFrame {
                address: if address == Address::ZERO {
                    None
                } else {
                    Some(address)
                },
                topics: if topics.is_empty() {
                    None
                } else {
                    Some(topics)
                },
                data: if data.is_empty() {
                    None
                } else {
                    Some(Bytes::copy_from_slice(data))
                },
                // todo: populate
                position: None,
                index: None,
            })
        }
    }

    fn on_storage_read(
        &mut self,
        _is_transient: bool,
        _address: Address,
        _key: B256,
        _value: B256,
    ) {
    }

    fn on_storage_write(
        &mut self,
        _is_transient: bool,
        _address: Address,
        _key: B256,
        _value: B256,
    ) {
    }

    fn on_bytecode_change(
        &mut self,
        address: Address,
        new_raw_bytecode: Option<&[u8]>,
        _new_internal_bytecode_hash: B256,
        new_observable_bytecode_length: u32,
    ) {
        if self.only_top_call && self.current_call_depth > 1 {
            return;
        }

        let call = self.unfinished_calls.last_mut().expect("Should exist");

        if call.typ == "CREATE" || call.typ == "CREATE2" {
            assert_eq!(address, call.to.expect("Should exist"));
            let deployed_raw_bytecode = new_raw_bytecode.expect("Should be present");

            assert!(deployed_raw_bytecode.len() >= new_observable_bytecode_length as usize);

            // raw bytecode may include internal artifacts (jumptable), so we need to trim it
            call.output = Some(Bytes::copy_from_slice(
                &deployed_raw_bytecode[..new_observable_bytecode_length as usize],
            ));
        } else {
            // should not happen now (system hooks currently do not trigger this hook)
        }
    }

    #[inline(always)]
    fn before_evm_interpreter_execution_step(
        &mut self,
        _opcode: u8,
        _frame_state: impl EvmFrameInterface,
    ) {
    }

    #[inline(always)]
    fn after_evm_interpreter_execution_step(
        &mut self,
        _opcode: u8,
        _frame_state: impl EvmFrameInterface,
    ) {
    }

    /// Opcode failed for some reason. Note: call frame ends immediately
    fn on_opcode_error(&mut self, error: &EvmError, _frame_state: impl EvmFrameInterface) {
        if self.only_top_call
            && (self.current_call_depth > 1 || self.create_operation_requested.is_some())
        {
            // Ignore errors in subcalls if only the top call should be traced
            if self.create_operation_requested.is_some() {
                self.create_operation_requested = None;
            }
            return;
        }

        let current_call = self.unfinished_calls.last_mut().expect("Should exist");
        current_call.error = Some(fmt_error_msg(error));

        // In case we fail after `on_create_request` hook, but before `on_new_execution_frame` hook
        if self.create_operation_requested.is_some() {
            self.create_operation_requested = None;
        }
    }

    /// Special cases, when error happens in frame before any opcode is executed (unfortunately we can't provide access to state)
    /// Note: call frame ends immediately
    fn on_call_error(&mut self, error: &EvmError) {
        if self.only_top_call
            && (self.current_call_depth > 1 || self.create_operation_requested.is_some())
        {
            // Ignore errors in subcalls if only the top call should be traced
            if self.create_operation_requested.is_some() {
                self.create_operation_requested = None;
            }
            return;
        }

        let current_call = self.unfinished_calls.last_mut().expect("Should exist");
        current_call.error = Some(fmt_error_msg(error));

        if self.create_operation_requested.is_some() {
            self.create_operation_requested = None;
        }
    }

    /// We should treat selfdestruct as a special kind of a call
    fn on_selfdestruct(
        &mut self,
        beneficiary: Address,
        token_value: U256,
        frame_state: impl EvmFrameInterface,
    ) {
        if self.only_top_call && self.current_call_depth > 1 {
            return;
        }

        // Following Geth implementation: https://github.com/ethereum/go-ethereum/blob/2dbb580f51b61d7ff78fceb44b06835827704110/core/vm/instructions.go#L894
        //
        // It's debatable whether post-Cancun SELFDESTRUCT invocation should create a "SELFDESTURCT"
        // frame for "old" contracts that cannot be destroyed.
        // * reth treats such calls as "CALL" frames
        // * geth treats such calls as "SELFDESTRUCT" frames, but there is an issue that debates
        //   this behavior (https://github.com/ethereum/go-ethereum/issues/32376)
        let call_frame = CallFrame {
            from: frame_state.address(),
            gas: Default::default(),
            gas_used: Default::default(),
            to: Some(beneficiary),
            input: Default::default(),
            output: None,
            error: None,
            revert_reason: None,
            calls: vec![],
            logs: vec![],
            value: Some(token_value),
            typ: "SELFDESTRUCT".to_string(),
            ..Default::default()
        };

        if let Some(parent_call) = self.unfinished_calls.last_mut() {
            parent_call.calls.push(call_frame);
        } else {
            self.finished_calls.push(call_frame);
        }
    }

    fn on_create_request(&mut self, is_create2: bool) {
        // Can't be some - `on_new_execution_frame` or `on_opcode_error` should reset flag
        assert!(self.create_operation_requested.is_none());

        self.create_operation_requested = if is_create2 {
            Some(CreateType::Create2)
        } else {
            Some(CreateType::Create)
        };
    }
}

/// Returns a non-empty revert reason if the output is a revert/error.
pub(crate) fn maybe_revert_reason(output: &[u8]) -> Option<String> {
    let reason = match GenericRevertReason::decode(output)? {
        GenericRevertReason::ContractError(err) => {
            match err {
                // return the raw revert reason and don't use the revert's display message
                ContractError::Revert(revert) => revert.reason,
                err => err.to_string(),
            }
        }
        GenericRevertReason::RawString(err) => err,
    };
    if reason.is_empty() {
        None
    } else {
        Some(reason)
    }
}

/// Converts [`EvmError`] to a geth-style error message (if possible).
///
/// See https://github.com/ethereum/go-ethereum/blob/9ce40d19a8240844be24b9692c639dff45d13d68/core/vm/errors.go#L26-L45
pub(crate) fn fmt_error_msg(error: &EvmError) -> String {
    match error {
        // todo: missing `ErrGasUintOverflow`: likely not propagated during tx decoding
        EvmError::Revert => "execution reverted".to_string(),
        EvmError::OutOfGas => "out of gas".to_string(),
        EvmError::InvalidJump => "invalid jump destination".to_string(),
        EvmError::ReturnDataOutOfBounds => "return data out of bounds".to_string(),
        EvmError::InvalidOpcode(opcode) => format!("invalid opcode: {opcode}"),
        EvmError::StackUnderflow => "stack underflow".to_string(),
        EvmError::StackOverflow => {
            format!("stack limit reached {} ({})", STACK_SIZE, STACK_SIZE - 1)
        }
        EvmError::CallNotAllowedInsideStatic => "write protection".to_string(),
        EvmError::StateChangeDuringStaticCall => "write protection".to_string(),
        // geth returns "out of gas", we provide a more fine-grained error
        EvmError::MemoryLimitOOG => format!("out of gas (memory limit reached {}))", u32::MAX - 31),
        // geth returns "out of gas", we provide a more fine-grained error
        EvmError::InvalidOperandOOG => "out of gas (invalid operand)".to_string(),
        EvmError::CodeStoreOutOfGas => "contract creation code storage out of gas".to_string(),
        EvmError::CallTooDeep => "max call depth exceeded".to_string(),
        EvmError::InsufficientBalance => "insufficient balance for transfer".to_string(),
        EvmError::CreateCollision => "contract address collision".to_string(),
        EvmError::NonceOverflow => "nonce uint64 overflow".to_string(),
        EvmError::CreateContractSizeLimit => "max code size exceeded".to_string(),
        EvmError::CreateInitcodeSizeLimit => "max initcode size exceeded".to_string(),
        EvmError::CreateContractStartingWithEF => {
            "invalid code: must not begin with 0xef".to_string()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trace_filter::{
        ASSET_TRACKER_ADDRESS, ASSET_TRACKER_ROOT_SELECTOR, L2_BASE_TOKEN_ADDRESS,
    };
    use alloy::sol_types::{Revert, SolError};
    use zksync_os_interface::tracing::EvmTracer;

    #[derive(Default)]
    struct TestStack;

    impl zksync_os_interface::tracing::EvmStackInterface for TestStack {
        fn to_slice(&self) -> &[U256] {
            &[]
        }

        fn len(&self) -> usize {
            0
        }

        fn peek_n(&self, _index: usize) -> Result<&U256, EvmError> {
            unreachable!("stack access is not expected in these tests")
        }
    }

    #[derive(Default)]
    struct TestFrame {
        address: Address,
        stack: TestStack,
    }

    impl EvmFrameInterface for TestFrame {
        fn instruction_pointer(&self) -> usize {
            0
        }

        fn resources(&self) -> EvmResources {
            EvmResources::default()
        }

        fn stack(&self) -> &impl zksync_os_interface::tracing::EvmStackInterface {
            &self.stack
        }

        fn caller(&self) -> Address {
            Address::ZERO
        }

        fn address(&self) -> Address {
            self.address
        }

        fn calldata(&self) -> &[u8] {
            &[]
        }

        fn return_data(&self) -> &[u8] {
            &[]
        }

        fn heap(&self) -> &[u8] {
            &[]
        }

        fn bytecode(&self) -> &[u8] {
            &[]
        }

        fn call_value(&self) -> &U256 {
            static ZERO: U256 = U256::ZERO;
            &ZERO
        }

        fn refund_counter(&self) -> u32 {
            0
        }

        fn is_static(&self) -> bool {
            false
        }

        fn is_constructor(&self) -> bool {
            false
        }
    }

    fn make_tx_output(execution_result: ExecutionResult) -> TxOutput {
        TxOutput {
            execution_result,
            gas_used: 50_000,
            gas_refunded: 0,
            computational_native_used: 100,
            native_used: 200,
            pubdata_used: 300,
            contract_address: None,
            logs: vec![],
            l2_to_l1_logs: vec![],
            storage_writes: vec![],
        }
    }

    fn make_empty_call_frame() -> CallFrame {
        CallFrame {
            from: Address::ZERO,
            gas: U256::ZERO,
            gas_used: U256::ZERO,
            to: None,
            input: Bytes::new(),
            output: Some(Bytes::from(vec![0xaa, 0xbb])),
            error: None,
            revert_reason: None,
            calls: vec![],
            logs: vec![],
            value: None,
            typ: "CALL".to_string(),
            ..Default::default()
        }
    }

    fn make_create_call_frame() -> CallFrame {
        CallFrame {
            to: Some(Address::from([0x11; 20])),
            typ: "CREATE".to_string(),
            output: Some(Bytes::from(vec![0xca, 0xfe])),
            ..make_empty_call_frame()
        }
    }

    #[test]
    fn general_frame_keeps_order_and_uses_transaction_outcome() {
        use zksync_os_types::{FrameEnvelope, L2Transaction, SystemTxEnvelope};

        let frame = FrameEnvelope::parse_general(
            alloy::primitives::hex::decode(
                include_str!("../../types/tests/fixtures/eip8141-proxy-install.hex").trim(),
            )
            .unwrap()
            .into(),
        )
        .unwrap();
        let sender = frame.claimed_sender();
        let tx: ZkTransaction =
            L2Transaction::new_unchecked(L2Envelope::Frame(frame), sender).into();
        let mut first = make_empty_call_frame();
        first.to = Some(Address::repeat_byte(1));
        let mut second = make_empty_call_frame();
        second.error = Some("execution reverted".into());

        let trace = || {
            let mut tracer = CallTracer::default();
            tracer.begin_tx(&[]);
            tracer
                .finished_calls
                .extend([first.clone(), second.clone()]);
            tracer.finish_tx();
            tracer.transactions.pop().unwrap()
        };
        let config = CallConfig::default();
        let output = make_tx_output(ExecutionResult::Success(ExecutionOutput::Call(vec![0x42])));
        let root = trace().resolve(&tx, Some(&output), config).unwrap();
        assert_eq!(root.from, sender);
        assert_eq!(root.to, Some(sender));
        assert_eq!(root.typ, "CALL");
        assert_eq!(root.value, Some(U256::ZERO));
        assert_eq!(root.gas_used, U256::from(output.gas_used));
        assert_eq!(root.output, Some(Bytes::from_static(&[0x42])));
        assert!(root.error.is_none());
        assert_eq!(root.calls, [first.clone(), second.clone()]);
        let top = trace()
            .resolve(&tx, Some(&output), config.only_top_call())
            .unwrap();
        assert_eq!(
            top,
            CallFrame {
                calls: vec![],
                ..root
            }
        );

        let reverted = make_tx_output(ExecutionResult::Revert(vec![]));
        let root = trace().resolve(&tx, Some(&reverted), config).unwrap();
        assert_eq!(root.error.as_deref(), Some("execution reverted"));
        assert!(trace().resolve(&tx, None, config).is_err());
        let system = ZkTransaction::from(SystemTxEnvelope::set_sl_chain_id(57, u64::MAX));
        assert!(trace().resolve(&system, Some(&output), config).is_err());
    }

    #[test]
    fn failed_group_rolls_back_prior_payment_only() {
        // Sender calls with values 7, 0, 5, 11. The first three are atomic.
        let tx = zksync_os_types::FrameEnvelope::parse_general(Bytes::from_static(
            &alloy::primitives::hex!(
                "06f84f82167dc08094" "1111111111111111111111111111111111111111" "ec"
                "ca020480c482c350800780" "ca020480c482c350808080"
                "ca028080c482c350800580" "ca028080c482c350800b80"
                "c684ffffffff80c0"
            ),
        ))
        .unwrap();
        let mut calls = [7u64, 0, 11].map(|value| CallFrame {
            to: Some(tx.claimed_sender()),
            value: Some(U256::from(value)),
            ..make_empty_call_frame()
        });
        calls[1].error = Some("execution reverted".into());
        let statuses = [1, 0, 2, 1];
        assert!(mark_atomic_rollbacks(&mut calls[1..], &tx, statuses.into_iter()).is_err());
        mark_atomic_rollbacks(&mut calls, &tx, statuses.into_iter()).unwrap();
        assert_eq!(calls[0].error.as_deref(), Some("atomic batch reverted"));
        assert_eq!(calls[1].error.as_deref(), Some("execution reverted"));
        assert!(calls[2].error.is_none());
    }

    #[test]
    fn reverted_sender_self_call_rolls_back_its_group_but_keeps_rotation() {
        // Structural SENDER trace with short calldata tags. A separate rotation
        // precedes an atomic self-call, external call and cleanup self-call.
        let tx = zksync_os_types::FrameEnvelope::parse_general(Bytes::from_static(
            &alloy::primitives::hex!(
                "06f86c82167dc08094" "1111111111111111111111111111111111111111" "f848"
                "ca028080c482c350808080"
                "ce020480c482c35080808479430cff"
                "de0204942222222222222222222222222222222222222222c482c350808080"
                "ce028080c482c35080808479430cff"
                "c684ffffffff80c0"
            ),
        ))
        .unwrap();
        let sender = tx.claimed_sender();
        let call = |to, input| CallFrame {
            from: sender,
            to: Some(to),
            value: Some(U256::ZERO),
            input,
            ..make_empty_call_frame()
        };
        let mut calls = [
            call(sender, Bytes::new()),
            call(sender, Bytes::from_static(&[0x79, 0x43, 0x0c, 0xff])),
            call(Address::repeat_byte(0x22), Bytes::new()),
            call(sender, Bytes::from_static(&[0x79, 0x43, 0x0c, 0xff])),
        ];
        // The token CALL itself succeeded with false. Its caller reverted.
        let token = CallFrame {
            output: Some(Bytes::from_static(&[0; 32])),
            ..call(Address::repeat_byte(0x33), Bytes::new())
        };
        calls[3].calls.push(token.clone());
        calls[3].error = Some("execution reverted".into());
        mark_atomic_rollbacks(&mut calls, &tx, [1, 1, 1, 0].into_iter()).unwrap();
        assert!(calls[0].error.is_none());
        assert_eq!(calls[1].error.as_deref(), Some("atomic batch reverted"));
        assert_eq!(calls[2].error.as_deref(), Some("atomic batch reverted"));
        assert_eq!(calls[3].error.as_deref(), Some("execution reverted"));
        assert_eq!(calls[3].calls, [token]);
    }

    #[test]
    fn general_frame_logs_exclude_rolled_back_actions() {
        let event = CallLogFrame {
            address: Some(Address::repeat_byte(1)),
            ..Default::default()
        };
        let mut first = make_empty_call_frame();
        first.logs.push(event.clone());
        let mut root = make_empty_call_frame();
        root.calls.push(first.clone());
        let mut output = make_tx_output(ExecutionResult::Success(ExecutionOutput::Call(vec![])));
        output.logs.push(event.into_log());
        reconcile_frame_logs(&mut root, &output);
        assert!(root.logs.is_empty());
        assert_eq!(root.calls, [first.clone()]);

        // An atomic action can roll back even though the outer transaction succeeded.
        root.calls[0].calls.push(first);
        reconcile_frame_logs(&mut root, &output);
        assert!(
            root.calls
                .iter()
                .flat_map(CallFrame::iter)
                .all(|call| call.logs.is_empty())
        );
        assert_eq!(root.logs.len(), 1);
        assert_eq!(root.logs.pop().unwrap().into_log(), output.logs[0]);
        output.logs.clear();
        reconcile_frame_logs(&mut root, &output);
        assert!(root.logs.is_empty());
    }

    #[test]
    fn reconcile_patches_frame_when_tracer_missed_revert() {
        let tx_output = make_tx_output(ExecutionResult::Revert(
            Revert::from("coincidental success bytes").abi_encode(),
        ));
        let mut frame = make_empty_call_frame();

        reconcile_trace_with_output(&mut frame, &tx_output, true);

        let error = frame.error.expect("missing patched error");
        assert_eq!(error, POST_EXECUTION_PUBDATA_ERROR);
        assert_eq!(frame.gas_used, U256::from(50_000));
        assert_eq!(
            frame.output,
            Some(Bytes::from(
                Revert::from("coincidental success bytes").abi_encode()
            ))
        );
        assert!(frame.revert_reason.is_none());
    }

    #[test]
    fn reconcile_no_op_when_top_level_execution_failed() {
        let tx_output = make_tx_output(ExecutionResult::Revert(vec![]));
        let mut frame = make_empty_call_frame();
        frame.error = Some("execution reverted".to_string());
        frame.output = Some(Bytes::new());

        reconcile_trace_with_output(&mut frame, &tx_output, false);

        let error = frame.error.expect("missing preserved error");
        assert_eq!(error, "execution reverted");
        assert_eq!(frame.gas_used, U256::ZERO);
        assert_eq!(frame.output, Some(Bytes::new()));
        assert!(frame.revert_reason.is_none());
    }

    #[test]
    fn reconcile_no_op_on_success() {
        let tx_output = make_tx_output(ExecutionResult::Success(ExecutionOutput::Call(vec![
            1, 2, 3,
        ])));
        let mut frame = make_empty_call_frame();
        let original_output = frame.output.clone();

        reconcile_trace_with_output(&mut frame, &tx_output, true);

        assert!(frame.error.is_none());
        assert_eq!(frame.output, original_output);
        assert_eq!(frame.gas_used, U256::ZERO);
    }

    #[test]
    fn reconcile_keeps_existing_non_resource_error() {
        let tx_output = make_tx_output(ExecutionResult::Revert(vec![0xde, 0xad]));
        let mut frame = make_empty_call_frame();
        frame.error = Some("execution reverted".to_string());

        reconcile_trace_with_output(&mut frame, &tx_output, false);

        assert_eq!(frame.error.as_deref(), Some("execution reverted"));
        assert_eq!(frame.output, Some(Bytes::from(vec![0xaa, 0xbb])));
        assert_eq!(frame.gas_used, U256::ZERO);
    }

    #[test]
    fn reconcile_clears_created_address_for_post_execution_revert() {
        let tx_output = make_tx_output(ExecutionResult::Revert(vec![]));
        let mut frame = make_create_call_frame();

        reconcile_trace_with_output(&mut frame, &tx_output, true);

        assert_eq!(frame.error.as_deref(), Some(POST_EXECUTION_PUBDATA_ERROR));
        assert!(frame.to.is_none());
    }

    #[test]
    fn create_request_tracks_create_opcode_type() {
        let mut tracer = CallTracer::default();

        tracer.on_create_request(false);
        assert!(matches!(
            tracer.create_operation_requested,
            Some(CreateType::Create)
        ));

        // Use a fresh tracer for the CREATE2 case instead of mutating internal state.
        let mut tracer = CallTracer::default();

        tracer.on_create_request(true);
        assert!(matches!(
            tracer.create_operation_requested,
            Some(CreateType::Create2)
        ));
    }

    #[test]
    fn finish_tx_ignores_asset_tracker_root_frames_when_actual_root_exists() {
        let mut tracer = CallTracer::default();
        let mut actual_root = make_empty_call_frame();
        actual_root.to = Some(Address::from([0x11; 20]));
        let mut asset_tracker_root = make_empty_call_frame();
        asset_tracker_root.from = L2_BASE_TOKEN_ADDRESS;
        asset_tracker_root.to = Some(ASSET_TRACKER_ADDRESS);
        asset_tracker_root.input = Bytes::copy_from_slice(&ASSET_TRACKER_ROOT_SELECTOR);

        tracer.begin_tx(&[]);
        tracer.finished_calls.push(actual_root);
        tracer.finished_calls.push(asset_tracker_root);
        tracer.finish_tx();

        assert_eq!(tracer.transactions.len(), 1);
        assert_eq!(tracer.transactions[0].roots.len(), 1);
        assert_eq!(
            tracer.transactions[0].roots[0].to,
            Some(Address::from([0x11; 20]))
        );
        assert!(tracer.transactions[0].roots[0].calls.is_empty());
        assert!(tracer.finished_calls.is_empty());
        assert!(tracer.transactions[0].execution_succeeded);
    }

    #[test]
    fn only_top_call_ignores_nested_logs() {
        let mut tracer = CallTracer {
            collect_logs: true,
            only_top_call: true,
            ..Default::default()
        };
        tracer.current_call_depth = 2;
        tracer.unfinished_calls.push(make_empty_call_frame());

        tracer.on_event(
            Address::from([0x22; 20]),
            vec![B256::from([0x33; 32])],
            &[0x44],
        );

        assert!(tracer.unfinished_calls[0].logs.is_empty());
    }

    #[test]
    fn only_top_call_ignores_nested_selfdestruct() {
        let mut tracer = CallTracer {
            only_top_call: true,
            ..Default::default()
        };
        tracer.current_call_depth = 2;
        tracer.unfinished_calls.push(make_empty_call_frame());

        tracer.on_selfdestruct(
            Address::from([0x22; 20]),
            U256::from(7),
            TestFrame {
                address: Address::from([0x11; 20]),
                ..Default::default()
            },
        );

        assert!(tracer.unfinished_calls[0].calls.is_empty());
    }

    #[test]
    fn only_top_call_ignores_nested_create_bytecode_changes() {
        let mut tracer = CallTracer {
            only_top_call: true,
            ..Default::default()
        };
        tracer.current_call_depth = 2;
        let original_output = Bytes::from(vec![0xca, 0xfe]);
        tracer.unfinished_calls.push(CallFrame {
            output: Some(original_output.clone()),
            ..make_create_call_frame()
        });

        tracer.on_bytecode_change(
            Address::from([0x22; 20]),
            Some(&[0xde, 0xad, 0xbe, 0xef]),
            B256::ZERO,
            4,
        );

        assert_eq!(tracer.unfinished_calls[0].output, Some(original_output));
    }

    #[test]
    fn only_top_call_ignores_nested_create_pre_frame_opcode_error() {
        let mut tracer = CallTracer {
            only_top_call: true,
            ..Default::default()
        };
        tracer.current_call_depth = 1;
        tracer.unfinished_calls.push(make_empty_call_frame());
        tracer.on_create_request(false);

        tracer.on_opcode_error(&EvmError::OutOfGas, TestFrame::default());

        assert!(tracer.unfinished_calls[0].error.is_none());
        assert!(tracer.create_operation_requested.is_none());
    }

    #[test]
    fn only_top_call_ignores_nested_create_pre_frame_call_error() {
        let mut tracer = CallTracer {
            only_top_call: true,
            ..Default::default()
        };
        tracer.current_call_depth = 1;
        tracer.unfinished_calls.push(make_empty_call_frame());
        tracer.on_create_request(true);

        tracer.on_call_error(&EvmError::OutOfGas);

        assert!(tracer.unfinished_calls[0].error.is_none());
        assert!(tracer.create_operation_requested.is_none());
    }
}
