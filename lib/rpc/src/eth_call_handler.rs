use crate::call_fees::{CallFees, CallFeesError};
use crate::config::RpcConfig;
use crate::js_tracer;
use crate::metrics::API_METRICS;
use crate::result::RevertError;
use crate::rpc_storage::{ReadRpcStorage, RpcStorageError};
use crate::sandbox::{CallTracerLimits, call_trace_simulate, execute, execute_with};
use alloy::consensus::transaction::Recovered;
use alloy::consensus::{SignableTransaction, Transaction, TxEip1559, TxEip2930, TxLegacy, TxType};
use alloy::eips::BlockId;
use alloy::network::TransactionBuilder;
use alloy::primitives::{Address, B256, Bytes, Signature, TxKind, U256};
use alloy::rpc::types::state::StateOverride;
use alloy::rpc::types::trace::geth::{CallConfig, GethTrace};
use alloy::rpc::types::{BlockOverrides, TransactionRequest};
use derive_more::Deref;
use serde_json::Value as JsonValue;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::watch;
use zk_os_api::helpers::{get_nonce, validate_l2_tx_intrinsic_native_resources};
use zksync_os_interface::types::ExecutionOutput;
use zksync_os_interface::{
    error::InvalidTransaction,
    types::{ExecutionResult, TxOutput},
};
use zksync_os_storage_api::{
    BlockContext, BlockHashes, RepositoryError, StateError, ViewState,
    state_override_view::{OverriddenStateView, StateOverrideError},
};
use zksync_os_tx_validators::policy_client::{AccessType, PolicyClient, PolicySession};
use zksync_os_types::ZksyncOsEncode;
use zksync_os_types::{
    ExecutionVersion, L1_TX_MINIMAL_GAS_LIMIT, L1Envelope, L1PriorityTxType, L1Tx, L1TxType,
    L2Envelope, REQUIRED_L1_TO_L2_GAS_PER_PUBDATA_BYTE, SYSTEM_TX_TYPE_ID, UpgradeTxType,
    ZkEnvelope, ZkTransaction, ZkTxType,
};

#[derive(Clone, Debug)]
pub struct EthCallHandler<RpcStorage> {
    pub(crate) config: RpcConfig,
    pub(crate) storage: RpcStorage,
    pub(crate) chain_id: u64,
    /// Last block context constructed by sequencer but not necessarily executed yet.
    last_constructed_block_context: watch::Receiver<Option<BlockContext>>,
    /// Optional policy client. When set, `eth_call` and `eth_estimateGas`
    /// route their simulation through it (admit + judge fired by the
    /// bootloader inside `simulate_tx`). Block-build remains authoritative.
    policy_client: Option<PolicyClient>,
}

/// Lets the interop fee updater (in `zksync_os_mempool`) issue read-only local `eth_call`s
/// without depending on this crate.
impl<RpcStorage: ReadRpcStorage> zksync_os_mempool::LocalEthCall for EthCallHandler<RpcStorage> {
    fn call(&self, request: TransactionRequest, block: Option<BlockId>) -> anyhow::Result<Bytes> {
        self.call_impl(request, block, None, None)
            .map_err(anyhow::Error::from)
    }
}

struct ExecutionEnv {
    block_context: BlockContext,
    transaction: ZkTransaction,
}

/// Builds new block context for theoretical pending block using current system state.
pub(crate) fn build_pending_block_context(
    storage: &impl ReadRpcStorage,
    chain_id: u64,
    block_timestamp_offset_seconds: i64,
) -> Result<BlockContext, EthCallError> {
    let latest_block_number = storage.replay_storage().latest_record();
    let latest_block = storage
        .replay_storage()
        .get_replay_record(latest_block_number)
        .expect("latest block record must exist");
    let latest_block_context = latest_block.block_context;

    // Shift block hashes one to the left and append latest block's hash
    let mut block_hashes = latest_block_context.block_hashes.0;
    block_hashes.rotate_left(1);
    // SYSCOIN: BLOCKHASH semantics require the canonical L2 block header hash, not the
    // replay-output divergence hash stored in `ReplayRecord::block_output_hash`.
    // SYSCOIN: canonical replay records must be written with their canonical block hash.
    let latest_block_hash = storage
        .replay_storage()
        .get_canonical_block_hash(latest_block_number)
        .ok_or(EthCallError::MissingCanonicalBlockHash(latest_block_number))?;
    block_hashes[255] = U256::from_be_bytes(latest_block_hash.0);

    // Use current timestamp for pending block
    let millis_since_epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("incorrect system time")
        .as_millis();
    let timestamp = (millis_since_epoch / 1000) as u64;
    let timestamp = if block_timestamp_offset_seconds >= 0 {
        timestamp.saturating_add(block_timestamp_offset_seconds as u64)
    } else {
        timestamp.saturating_sub(block_timestamp_offset_seconds.unsigned_abs())
    };

    Ok(BlockContext {
        chain_id,
        block_number: latest_block_number + 1,
        block_hashes: BlockHashes(block_hashes),
        timestamp,
        // Presume all other fields are the same as latest block, subject to change in the future
        eip1559_basefee: latest_block_context.eip1559_basefee,
        pubdata_price: latest_block_context.pubdata_price,
        native_price: latest_block_context.native_price,
        coinbase: latest_block_context.coinbase,
        gas_limit: latest_block_context.gas_limit,
        pubdata_limit: latest_block_context.pubdata_limit,
        mix_hash: latest_block_context.mix_hash,
        execution_version: latest_block_context.execution_version,
        blob_fee: latest_block_context.blob_fee,
    })
}

impl<RpcStorage: ReadRpcStorage> EthCallHandler<RpcStorage> {
    pub fn new(
        config: RpcConfig,
        storage: RpcStorage,
        chain_id: u64,
        last_constructed_block_context: watch::Receiver<Option<BlockContext>>,
        policy_client: Option<PolicyClient>,
    ) -> Self {
        Self {
            config,
            storage,
            chain_id,
            last_constructed_block_context,
            policy_client,
        }
    }

    pub(crate) fn create_tx_from_request(
        &self,
        request: TransactionRequest,
        block_context: &BlockContext,
        relax_fee_validation: bool,
    ) -> Result<ZkTransaction, EthCallError> {
        let tx_type = request.minimal_tx_type();

        let TransactionRequest {
            from,
            to,
            gas_price,
            max_fee_per_gas,
            max_priority_fee_per_gas,
            gas,
            value,
            input,
            nonce,
            access_list,
            chain_id,
            // todo(EIP-4844)
            blob_versioned_hashes: _,
            max_fee_per_blob_gas: _,
            sidecar: _,
            // todo(EIP-7702)
            authorization_list: _,
            // EIP-2718 transaction type - ignored
            transaction_type: _,
        } = request;

        let gas_limit = gas.unwrap_or(self.config.eth_call_gas as u64);
        let nonce = if let Some(nonce) = nonce {
            nonce
        } else {
            self.storage
                .state_at_block_number_or_latest(block_context.block_number)?
                .get_account(from.unwrap_or_default())
                .as_ref()
                .map(get_nonce)
                .unwrap_or_default()
        };

        let CallFees {
            max_priority_fee_per_gas,
            gas_price,
        } = CallFees::ensure_fees(
            gas_price,
            max_fee_per_gas,
            max_priority_fee_per_gas,
            block_context.eip1559_basefee.saturating_to(),
            relax_fee_validation,
        )?;
        let chain_id = chain_id.unwrap_or(self.chain_id);
        let from = from.unwrap_or_default();
        let to = to.unwrap_or(TxKind::Create);
        let value = value.unwrap_or_default();
        let input = input.into_input().unwrap_or_default();

        // Mock signature as this is a simulated transaction
        let signature = Signature::new(Default::default(), Default::default(), false);

        match request.transaction_type {
            Some(L1PriorityTxType::TX_TYPE) => {
                let inner = L1Tx {
                    hash: B256::ZERO,
                    initiator: from,
                    to: to.into_to().unwrap_or_default(),
                    gas_limit: request.gas.unwrap_or(self.config.eth_call_gas as u64),
                    gas_per_pubdata_byte_limit: REQUIRED_L1_TO_L2_GAS_PER_PUBDATA_BYTE,
                    max_fee_per_gas: gas_price,
                    max_priority_fee_per_gas: max_priority_fee_per_gas.unwrap_or_default(),
                    nonce,
                    value,
                    to_mint: value + U256::from(gas_price) * U256::from(gas_limit),
                    refund_recipient: Address::default(),
                    input,
                    factory_deps: vec![],
                    marker: std::marker::PhantomData::<L1PriorityTxType>,
                };
                return Ok(L1Envelope { inner }.into());
            }
            Some(UpgradeTxType::TX_TYPE) => {
                return Err(EthCallError::UpgradeTxNotEstimatable);
            }
            Some(SYSTEM_TX_TYPE_ID) => {
                return Err(EthCallError::SystemTxNotEstimatable);
            }
            _ => {}
        }

        // Build each transaction type manually to enforce proper handling of all involved fields.
        // Arguably this is too verbose, but this way we can clearly see which fields are expected to
        // be present in all supported transaction types.
        let tx = match tx_type {
            TxType::Legacy => L2Envelope::from(
                TxLegacy {
                    chain_id: Some(chain_id),
                    nonce,
                    gas_price,
                    gas_limit,
                    to,
                    value,
                    input,
                }
                .into_signed(signature),
            ),
            TxType::Eip2930 => L2Envelope::from(
                TxEip2930 {
                    chain_id,
                    nonce,
                    gas_price,
                    gas_limit,
                    to,
                    value,
                    input,
                    access_list: access_list.unwrap_or_default(),
                }
                .into_signed(signature),
            ),
            TxType::Eip1559 => L2Envelope::from(
                TxEip1559 {
                    chain_id,
                    nonce,
                    max_priority_fee_per_gas: max_priority_fee_per_gas
                        .ok_or(EthCallError::MissingPriorityFee)?,
                    max_fee_per_gas: original_fee_cap(max_fee_per_gas, gas_price),
                    gas_limit,
                    to,
                    value,
                    input,
                    access_list: access_list.unwrap_or_default(),
                }
                .into_signed(signature),
            ),
            TxType::Eip4844 => {
                return Err(EthCallError::Eip4844NotSupported);
            }
            TxType::Eip7702 => {
                return Err(EthCallError::Eip7702NotSupported);
            }
        };
        Ok(Recovered::new_unchecked(tx, from).into())
    }

    /// Builds new block context for theoretical pending block using current system state.
    pub(crate) fn build_pending_block_context(&self) -> Result<BlockContext, EthCallError> {
        build_pending_block_context(
            &self.storage,
            self.chain_id,
            self.config.block_timestamp_offset_seconds,
        )
    }

    fn resolve_block_context(
        &self,
        block_id: Option<BlockId>,
    ) -> Result<BlockContext, EthCallError> {
        let block_id = block_id.unwrap_or_default();
        if block_id.is_pending() {
            let latest_block_number = self.storage.replay_storage().latest_record();
            // Check if last constructed block context has been fully processed yet
            if let Some(pending_block_context) = *self.last_constructed_block_context.borrow()
                && pending_block_context.block_number > latest_block_number
            {
                // If it hasn't, it's the pending block we are looking for
                Ok(pending_block_context)
            } else {
                // If it has, we build new block context using current system state
                self.build_pending_block_context()
            }
        } else {
            let Some(block_number) = self.storage.resolve_block_number(block_id)? else {
                return Err(RpcStorageError::BlockNotFound(block_id).into());
            };
            self.storage
                .replay_storage()
                .get_context(block_number)
                .ok_or(RpcStorageError::BlockNotFound(block_id).into())
        }
    }

    fn prepare_execution_env(
        &self,
        mut request: TransactionRequest,
        block: Option<BlockId>,
        block_overrides: Option<Box<BlockOverrides>>,
    ) -> Result<ExecutionEnv, EthCallError> {
        if block_overrides.is_some() {
            return Err(EthCallError::BlockOverridesNotSupported);
        }

        // SYSCOIN: Call simulation skips normal transaction gas admission. Bound the request
        // before either L1 or L2 construction, without restricting estimate/fill/simulateV1.
        apply_call_gas_budget(&mut request, self.config.eth_call_gas as u64)?;
        let block_context = self.resolve_block_context(block)?;
        let transaction = self.create_tx_from_request(request, &block_context, false)?;
        // SYSCOIN: Unsigned protocol-shaped requests cannot skip configured policy.
        ensure_public_policy_type_supported(self.policy_client.is_some(), transaction.tx_type())?;

        Ok(ExecutionEnv {
            transaction,
            block_context,
        })
    }

    pub fn call_impl(
        &self,
        request: TransactionRequest,
        block: Option<BlockId>,
        state_overrides: Option<StateOverride>,
        block_overrides: Option<Box<BlockOverrides>>,
    ) -> Result<Bytes, EthCallError> {
        let mut execution_env = self.prepare_execution_env(request, block, block_overrides)?;
        execution_env.block_context.eip1559_basefee = U256::from(0);

        let storage_view = self
            .storage
            .state_at_block_number_or_latest(execution_env.block_context.block_number)?;
        let state_view = OverriddenStateView::with_state_overrides(
            storage_view,
            state_overrides.unwrap_or_default(),
        )?;

        // SYSCOIN: Isolate concurrent traces and never trust an unsigned sender exemption.
        // Read intent because `eth_call` is read-only.
        let mut policy_session = self
            .policy_client
            .as_ref()
            .map(|client| client.public_simulation_session(AccessType::Read));
        let res = simulate_with_optional_policy(
            execution_env.transaction,
            execution_env.block_context,
            state_view,
            policy_session.as_mut(),
        )
        .map_err(EthCallError::ForwardSubsystemError)?
        .map_err(map_simulate_invalid_to_call_error)?;

        API_METRICS.call_gas_used[&"eth_call".to_string()].observe(res.gas_used);

        match res.execution_result {
            ExecutionResult::Success(
                ExecutionOutput::Call(return_bytes) | ExecutionOutput::Create(return_bytes, _),
            ) => Ok(Bytes::from(return_bytes)),
            ExecutionResult::Revert(return_bytes) => {
                let error = RevertError::new(Bytes::from(return_bytes));
                Err(EthCallError::Revert(error))?
            }
        }
    }

    pub fn call_trace_impl(
        &self,
        request: TransactionRequest,
        block: Option<BlockId>,
        call_config: CallConfig,
        state_overrides: Option<StateOverride>,
        block_overrides: Option<Box<BlockOverrides>>,
    ) -> Result<GethTrace, EthCallError> {
        let execution_env = self.prepare_execution_env(request, block, block_overrides)?;
        // SYSCOIN: `debug_traceCall` still executes with `NopValidator`; do not let it bypass
        // the configured policy service for policy-covered transaction types.
        self.ensure_unvalidated_policy_path_allowed(&execution_env.transaction)?;
        let storage_view = self
            .storage
            .state_at_block_number_or_latest(execution_env.block_context.block_number)?;

        // SYSCOIN: Both override paths apply the same request-wide capture capacity.
        match state_overrides {
            Some(overrides) => call_trace_simulate(
                execution_env.transaction,
                execution_env.block_context,
                OverriddenStateView::with_state_overrides(storage_view, overrides)?,
                call_config,
                CallTracerLimits::from_config(&self.config),
            ),
            None => call_trace_simulate(
                execution_env.transaction,
                execution_env.block_context,
                storage_view,
                call_config,
                CallTracerLimits::from_config(&self.config),
            ),
        }
        .map(GethTrace::CallTracer)
        .map_err(|err| {
            if err.is::<zksync_os_tx_validators::trace_budget::TraceBudgetError>() {
                EthCallError::CallTracerError(err)
            } else {
                EthCallError::ForwardSubsystemError(err)
            }
        })
    }

    pub fn call_js_tracer_impl(
        &self,
        request: TransactionRequest,
        block: Option<BlockId>,
        js_cfg: String,
        state_overrides: Option<StateOverride>,
        block_overrides: Option<Box<BlockOverrides>>,
    ) -> Result<JsonValue, EthCallError> {
        // SYSCOIN: Reject untrusted JS before preparing or constructing its interpreter.
        js_tracer::tracer::ensure_custom_js_tracers_enabled(self.config.enable_custom_js_tracers)
            .map_err(EthCallError::CallTracerError)?;
        let execution_env = self.prepare_execution_env(request, block, block_overrides)?;
        // SYSCOIN: JS tracing also uses `NopValidator`, so apply the same policy-bypass guard.
        self.ensure_unvalidated_policy_path_allowed(&execution_env.transaction)?;
        let storage_view = self
            .storage
            .state_at_block_number_or_latest(execution_env.block_context.block_number)?;

        let limits = js_tracer::tracer::JsTracerLimits::from_config(&self.config);
        let mut tracer_output = match state_overrides {
            Some(overrides) => {
                let view = OverriddenStateView::with_state_overrides(storage_view, overrides)?;
                let mut tracer = js_tracer::tracer::JsTracer::new(view.clone(), js_cfg, limits)
                    .map_err(|e| EthCallError::ForwardSubsystemError(anyhow::anyhow!(e)))?;

                zksync_os_multivm::simulate_tx(
                    execution_env.transaction.encode(),
                    execution_env.block_context,
                    view.clone(),
                    view,
                    &mut tracer,
                    &mut zksync_os_interface::tracing::NopValidator,
                )
                .map_err(|e| EthCallError::ForwardSubsystemError(anyhow::anyhow!(e)))
                .and_then(|inner| inner.map_err(EthCallError::InvalidTransaction))?;

                tracer
            }
            None => {
                let mut tracer =
                    js_tracer::tracer::JsTracer::new(storage_view.clone(), js_cfg, limits)
                        .map_err(|e| EthCallError::ForwardSubsystemError(anyhow::anyhow!(e)))?;

                zksync_os_multivm::simulate_tx(
                    execution_env.transaction.encode(),
                    execution_env.block_context,
                    storage_view.clone(),
                    storage_view,
                    &mut tracer,
                    &mut zksync_os_interface::tracing::NopValidator,
                )
                .map_err(|e| EthCallError::ForwardSubsystemError(anyhow::anyhow!(e)))
                .and_then(|inner| inner.map_err(EthCallError::InvalidTransaction))?;

                tracer
            }
        };

        if let Some(err) = tracer_output.take_error() {
            return Err(EthCallError::CallTracerError(err));
        }

        Ok(tracer_output.results.pop().unwrap_or(JsonValue::Null))
    }

    pub fn estimate_gas_impl(
        &self,
        request: TransactionRequest,
        block: Option<BlockId>,
        state_override: Option<StateOverride>,
    ) -> Result<U256, EthCallError> {
        let mut block_context = self.resolve_block_context(block)?;
        // SYSCOIN: Preserve the real pending fee inputs before execution-only pubdata padding so
        // the admission floor matches the transaction the wallet will submit.
        let admission_block_context = block_context;

        // Overestimate pubdata price to leave some space for fluctuations. Usual Ethereum tooling
        // assumes that gas limit stays constant in most scenarios, which is not the case in our system.
        block_context.pubdata_price = U256::from(
            f64::from(block_context.pubdata_price) * self.config.estimate_gas_pubdata_price_factor,
        );

        // Choose storage view (with optional overrides) once and reuse it throughout.
        let storage_view = self
            .storage
            .state_at_block_number_or_latest(block_context.block_number)?;
        match state_override {
            Some(overrides) => self.estimate_gas_with_view(
                request,
                block_context,
                admission_block_context,
                OverriddenStateView::with_state_overrides(storage_view, overrides)?,
            ),
            None => self.estimate_gas_with_view(
                request,
                block_context,
                admission_block_context,
                storage_view,
            ),
        }
    }
}

impl<RpcStorage: ReadRpcStorage> EthCallHandler<RpcStorage> {
    fn build_estimate_tx<V: ViewState>(
        &self,
        mut request: TransactionRequest,
        block_context: &BlockContext,
        storage_view: &mut V,
    ) -> Result<ZkTransaction, EthCallError> {
        let block_gas_limit = block_context.gas_limit;
        let mut highest_gas_limit = request.gas.unwrap_or(block_gas_limit).min(block_gas_limit);
        // SYSCOIN: `eth_estimateGas` relaxes RPC-layer fee validation, but the bootloader
        // still executes against the real basefee. Clamp explicit underpriced fee fields
        // before computing the balance-derived gas cap and constructing the tx.
        clamp_estimate_request_fees_to_basefee(
            &mut request,
            block_context.eip1559_basefee.saturating_to::<u128>(),
        );

        let max_cost_gas_price =
            estimate_max_cost_gas_price(&request, block_context.eip1559_basefee);
        if !max_cost_gas_price.is_zero() {
            let gas_limit_from_balance =
                max_gas_from_balance(&request, max_cost_gas_price, storage_view)?;
            highest_gas_limit = highest_gas_limit.min(gas_limit_from_balance);
        }
        request.set_gas_limit(highest_gas_limit);
        if request.nonce.is_none() {
            // SYSCOIN: derive omitted estimateGas nonces from the selected view so state overrides
            // are applied consistently to transaction construction and execution.
            request.nonce = Some(
                storage_view
                    .nonce(request.from.unwrap_or_default())
                    .unwrap_or_default(),
            );
        }
        self.create_tx_from_request(request, block_context, true)
    }

    // The flow was heavily borrowed from reth, which in turn closely follows the original geth logic. Source:
    // https://github.com/paradigmxyz/reth/blob/5bc8589162b6e23b07919d82a57eee14353f2862/crates/rpc/rpc-eth-api/src/helpers/estimate.rs
    fn estimate_gas_with_view<V: ViewState + Clone>(
        &self,
        request: TransactionRequest,
        block_context: BlockContext,
        admission_block_context: BlockContext,
        mut storage_view: V,
    ) -> Result<U256, EthCallError> {
        tracing::trace!("Estimating gas with block context {block_context:?}");

        let tx = self.build_estimate_tx(request, &block_context, &mut storage_view)?;
        // SYSCOIN: Reject unsupported policy VM paths before the first estimate probe.
        ensure_public_policy_type_supported(self.policy_client.is_some(), tx.tx_type())?;

        let run_at = |gas_limit: u64| {
            let mut attempt = tx.clone();
            set_gas_limit(&mut attempt, gas_limit)?;
            execute(attempt, block_context, storage_view.clone())
                .map_err(EthCallError::ForwardSubsystemError)
        };

        // SYSCOIN: The initial probe can return revert data before the final policy run.
        // Validate this execution too; otherwise failed estimates bypass unsigned-call policy.
        let res = initial_estimate_probe(self.policy_client.as_ref(), |policy| {
            simulate_with_optional_policy(tx.clone(), block_context, storage_view.clone(), policy)
        })?;
        tracing::trace!(
            "Executed tx in eth_estimateGas with gas limit: {:?}, result {res:?}",
            Probe::Highest(tx.gas_limit())
        );
        if let ExecutionResult::Revert(output) = res.execution_result {
            return Err(EthCallError::Revert(RevertError::new(Bytes::from(output))));
        }

        // NOTE: this is the gas the transaction used, which is less than the transaction requires to succeed.
        let gas_used = res.gas_used;
        let mut range = GasRange::new(gas_used.saturating_sub(1), tx.gas_limit());

        if tx.tx_type() == ZkTxType::L1 {
            range.apply_floor(L1_TX_MINIMAL_GAS_LIMIT);
        }

        // Optimistic check: tx likely passes at gas_used + refund + stipend, scaled by 64/63 (EIP-150).
        // <https://github.com/ethereum/go-ethereum/blob/a5a4fa7032bb248f5a7c40f4e8df2b131c4186a4/eth/gasestimator/gasestimator.go#L135>
        const GAS_STIPEND: u64 = 2_300;
        let optimistic_gas_limit = (gas_used + res.gas_refunded + GAS_STIPEND) * 64 / 63;
        if optimistic_gas_limit > range.lowest && optimistic_gas_limit < range.highest {
            range.apply_probe(
                run_at(optimistic_gas_limit)?,
                Probe::Optimistic(optimistic_gas_limit),
            )?;
        }

        // Binary search narrows the range to find the minimum gas limit needed for the transaction
        // to succeed.
        // <https://github.com/ethereum/go-ethereum/blob/a5a4fa7032bb248f5a7c40f4e8df2b131c4186a4/eth/gasestimator/gasestimator.go#L152>
        let mut mid = range.biased_midpoint();
        while !range.is_narrow_enough() {
            tracing::trace!("Trying to simulate transaction with gas_limit {mid}");
            range.apply_probe(run_at(mid)?, Probe::Midpoint(mid))?;
            mid = range.midpoint();
        }

        // SYSCOIN: The execution search uses `NopValidator`, while V32 mempool admission also
        // enforces native-resource intrinsic gas. Apply the same monotonic floor so an estimate
        // returned by RPC is always admissible by `eth_sendRawTransaction`.
        if let Some(intrinsic_floor) = l2_intrinsic_gas_floor(&tx, &admission_block_context)? {
            range.apply_floor(intrinsic_floor);
        }
        tracing::trace!("Estimated gas limit: {}", range.highest);

        // SYSCOIN: Revalidate the resolved gas limit; gas-sensitive execution can differ
        // from the initial validated probe. Intermediate binary-search probes omit the
        // validator (one round-trip per iteration would be 30+ calls). `Write` intent: gas is
        // state-dependent, so a read-only caller estimating gas would
        // sidechannel state.
        if let Some(policy_client) = &self.policy_client {
            // SYSCOIN: Estimation supplies no authenticated exemption provenance either.
            let mut judged_tx = tx.clone();
            set_gas_limit(&mut judged_tx, range.highest)?;
            let mut policy_session = policy_client.public_simulation_session(AccessType::Write);
            simulate_with_optional_policy(
                judged_tx,
                block_context,
                storage_view,
                Some(&mut policy_session),
            )
            .map_err(EthCallError::ForwardSubsystemError)?
            .map_err(map_simulate_invalid_to_call_error)?;
        }

        Ok(U256::from(range.highest))
    }

    pub fn last_constructed_block_context(&self) -> Option<BlockContext> {
        *self.last_constructed_block_context.borrow()
    }

    pub(crate) fn public_execution_policy_session(&self) -> Option<PolicySession> {
        public_execution_policy_session(self.policy_client.as_ref())
    }

    pub(crate) fn policy_client_configured(&self) -> bool {
        self.policy_client.is_some()
    }

    pub(crate) fn ensure_unvalidated_policy_path_allowed(
        &self,
        _tx: &ZkTransaction,
    ) -> Result<(), EthCallError> {
        // SYSCOIN: debug/simulate paths below still execute with `NopValidator`; when a policy
        // service is configured, do not expose equivalent read/write observations without it.
        if self.policy_client_configured() {
            return Err(EthCallError::PolicyDenied);
        }
        Ok(())
    }
}

fn l2_intrinsic_gas_floor(
    tx: &ZkTransaction,
    block_context: &BlockContext,
) -> Result<Option<u64>, EthCallError> {
    let Ok(ExecutionVersion::V7) = ExecutionVersion::try_from(block_context.execution_version)
    else {
        return Ok(None);
    };
    let ZkEnvelope::L2(l2_tx) = tx.envelope() else {
        return Ok(None);
    };
    let (access_list_accounts, access_list_storage_keys) = l2_tx
        .access_list()
        .map(|access_list| {
            (
                access_list.len() as u64,
                access_list
                    .iter()
                    .map(|item| item.storage_keys.len())
                    .sum::<usize>() as u64,
            )
        })
        .unwrap_or_default();
    let authorization_list_num = l2_tx
        .authorization_list()
        .map(|authorizations| authorizations.len() as u64)
        .unwrap_or_default();
    let blob_versioned_hashes_num = l2_tx
        .blob_versioned_hashes()
        .map_or(0, |hashes| hashes.len() as u64);
    // `L2Envelope` has no FRI-proof transaction variant, so an RPC transaction cannot carry
    // statement-versioned hashes.
    let statement_versioned_hashes_num = 0;
    // SYSCOIN: Fee-less estimate requests are executed with zero gas price, but wallet fillers
    // submit them at or above the pending base fee. Use that minimum admissible fee here so the
    // returned gas limit includes the same native-resource floor the filled tx will face.
    let tx_max_fee_per_gas = U256::from(l2_tx.max_fee_per_gas());
    let max_fee_per_gas = tx_max_fee_per_gas.max(block_context.eip1559_basefee);
    let max_priority_fee_per_gas = if tx_max_fee_per_gas < block_context.eip1559_basefee {
        U256::ZERO
    } else {
        l2_tx
            .max_priority_fee_per_gas()
            .map(U256::from)
            .unwrap_or(U256::ZERO)
    };
    let satisfies_intrinsic = |gas_limit| {
        validate_l2_tx_intrinsic_native_resources(
            block_context.eip1559_basefee,
            block_context.native_price,
            block_context.pubdata_price,
            gas_limit,
            l2_tx.input().len() as u64,
            access_list_accounts,
            access_list_storage_keys,
            authorization_list_num,
            blob_versioned_hashes_num,
            statement_versioned_hashes_num,
            max_fee_per_gas,
            max_priority_fee_per_gas,
        )
        .is_ok()
    };

    let mut highest = tx.gas_limit();
    if !satisfies_intrinsic(highest) {
        return Err(EthCallError::ForwardSubsystemError(anyhow::anyhow!(
            "transaction does not satisfy V32 intrinsic native-resource limits at block gas limit {highest}"
        )));
    }
    let mut lowest = 0_u64;
    while lowest.saturating_add(1) < highest {
        let midpoint = u64::midpoint(lowest, highest);
        if satisfies_intrinsic(midpoint) {
            highest = midpoint;
        } else {
            lowest = midpoint;
        }
    }
    Ok(Some(highest))
}

/// Simulate `tx`, optionally wiring `policy` as the validator. With a
/// validator, the bootloader fires admit + judge inline; without, the
/// simulation runs with `NopValidator` + `NopTracer`.
fn simulate_with_optional_policy<V: ViewState>(
    tx: ZkTransaction,
    block_context: BlockContext,
    view: V,
    policy: Option<&mut PolicySession>,
) -> anyhow::Result<Result<TxOutput, InvalidTransaction>> {
    if let Some(policy) = policy {
        let mut tracer = policy.paired_tracer();
        execute_with(tx, block_context, view, &mut tracer, policy)
    } else {
        execute(tx, block_context, view)
    }
}

// Full simulations return state-dependent gas and sequential effects, matching estimateGas policy.
fn public_execution_policy_session(client: Option<&PolicyClient>) -> Option<PolicySession> {
    client.map(|client| client.public_simulation_session(AccessType::Write))
}

// SYSCOIN: Bind the highest estimate probe to public provenance before any VM outcome escapes.
fn initial_estimate_probe(
    client: Option<&PolicyClient>,
    run: impl FnOnce(Option<&mut PolicySession>) -> anyhow::Result<Result<TxOutput, InvalidTransaction>>,
) -> Result<TxOutput, EthCallError> {
    let mut session = client.map(|client| client.public_simulation_session(AccessType::Write));
    run(session.as_mut())
        .map_err(EthCallError::ForwardSubsystemError)?
        .map_err(map_simulate_invalid_to_call_error)
}

/// Surface validator denials as `PolicyDenied` so the rpc layer maps them
/// to `TransactionRejected` rather than a generic invalid-transaction error.
fn map_simulate_invalid_to_call_error(err: InvalidTransaction) -> EthCallError {
    match err {
        InvalidTransaction::FilteredByValidator => EthCallError::PolicyDenied,
        _ => EthCallError::InvalidTransaction(err),
    }
}

/// SYSCOIN: VM validator support, not evidence of an authenticated protocol transaction.
/// Public callers can supply an L1 transaction type but the L1 VM path does not
/// run policy hooks. Preserve that path only when no policy is configured.
pub(crate) fn ensure_public_policy_type_supported(
    policy_configured: bool,
    tx_type: ZkTxType,
) -> Result<(), EthCallError> {
    if policy_configured && !tx_type_runs_policy(tx_type) {
        return Err(EthCallError::PolicyDenied);
    }
    Ok(())
}

fn tx_type_runs_policy(tx_type: ZkTxType) -> bool {
    match tx_type {
        ZkTxType::L2(_) => true,
        ZkTxType::L1 | ZkTxType::Upgrade | ZkTxType::System => false,
    }
}

#[derive(Debug, Deref)]
enum Probe {
    Midpoint(u64),
    Highest(u64),
    Optimistic(u64),
}

const ESTIMATE_GAS_ERROR_RATIO: f64 = 0.015;

// SYSCOIN: Reject an excessive explicit allowance instead of silently changing GAS-dependent
// execution. Zero remains a zero allowance, never an escape from the configured limit.
fn apply_call_gas_budget(request: &mut TransactionRequest, limit: u64) -> Result<(), EthCallError> {
    let gas = request.gas.unwrap_or(limit);
    if gas > limit {
        return Err(EthCallError::CallGasLimitExceeded { limit });
    }
    request.gas = Some(gas);
    Ok(())
}

fn is_out_of_gas(err: &InvalidTransaction) -> bool {
    matches!(
        err,
        InvalidTransaction::CallGasCostMoreThanGasLimit
            | InvalidTransaction::OutOfGasDuringValidation
            | InvalidTransaction::OutOfNativeResourcesDuringValidation
    )
}

// Invariant: tx fails at `lowest` (false), tx succeeds at `highest` (true).
struct GasRange {
    lowest: u64,
    highest: u64,
}

impl GasRange {
    fn new(lowest: u64, highest: u64) -> Self {
        Self { lowest, highest }
    }

    fn is_narrow_enough(&self) -> bool {
        if self.lowest.saturating_add(1) >= self.highest {
            return true;
        }
        (self.highest - self.lowest) as f64 / (self.highest as f64) < ESTIMATE_GAS_ERROR_RATIO
    }

    fn midpoint(&self) -> u64 {
        u64::midpoint(self.lowest, self.highest)
    }

    fn biased_midpoint(&self) -> u64 {
        self.lowest.saturating_mul(3).min(self.midpoint())
    }

    fn apply_floor(&mut self, floor: u64) {
        self.lowest = self.lowest.max(floor);
        self.highest = self.highest.max(floor);
    }

    fn apply_probe(
        &mut self,
        result: Result<TxOutput, InvalidTransaction>,
        probe: Probe,
    ) -> Result<(), EthCallError> {
        if result.as_ref().is_err_and(is_out_of_gas) {
            self.lowest = *probe;
            return Ok(());
        }
        let res = result.map_err(EthCallError::InvalidTransaction)?;
        tracing::trace!("Executed tx in eth_estimateGas with gas limit: {probe:?}, result {res:?}");
        match res.execution_result {
            ExecutionResult::Success(_) => self.highest = *probe,
            ExecutionResult::Revert(_) => self.lowest = *probe,
        }
        Ok(())
    }
}

// The fee cap controls validation and prepayment independently of GASPRICE.
fn original_fee_cap(requested: Option<u128>, effective: u128) -> u128 {
    requested.unwrap_or(effective)
}

fn set_gas_limit(tx: &mut ZkTransaction, gas_limit: u64) -> Result<(), EthCallError> {
    match tx.inner.inner_mut() {
        ZkEnvelope::L2(L2Envelope::PrivatePayment(_)) => {
            return Err(EthCallError::PrivatePaymentNotEstimatable);
        }
        ZkEnvelope::System(_) => {
            unreachable!("system transactions don't have explicit gas limit");
        }
        ZkEnvelope::L2(L2Envelope::Legacy(inner)) => inner.tx_mut().gas_limit = gas_limit,
        ZkEnvelope::L2(L2Envelope::Eip2930(inner)) => inner.tx_mut().gas_limit = gas_limit,
        ZkEnvelope::L2(L2Envelope::Eip1559(inner)) => inner.tx_mut().gas_limit = gas_limit,
        ZkEnvelope::L2(L2Envelope::Eip4844(inner)) => inner.tx_mut().as_mut().gas_limit = gas_limit,
        ZkEnvelope::L2(L2Envelope::Eip7702(inner)) => inner.tx_mut().gas_limit = gas_limit,
        ZkEnvelope::L1(envelope) => {
            let tx = &mut envelope.inner;
            tx.gas_limit = gas_limit;
            tx.to_mint = tx.value + U256::from(tx.max_fee_per_gas) * U256::from(gas_limit);
        }
        ZkEnvelope::Upgrade(envelope) => envelope.inner.gas_limit = gas_limit,
    }
    Ok(())
}

// SYSCOIN: estimateGas callers often omit all fee fields and expect estimation to run
// without requiring a funded sender. Only clamp explicit fee fields that would otherwise
// produce an underpriced transaction after relaxed RPC validation.
fn clamp_estimate_request_fees_to_basefee(request: &mut TransactionRequest, basefee: u128) {
    if let Some(gas_price) = request.gas_price {
        if gas_price != 0 {
            request.gas_price = Some(gas_price.max(basefee));
        }
    } else if let Some(max_fee_per_gas) = request.max_fee_per_gas {
        // SYSCOIN: preserve this invalid explicit fee shape so `CallFees` can keep
        // returning `FeeCapTooLow` instead of clamping it into a valid estimate.
        if max_fee_per_gas == 0 && request.max_priority_fee_per_gas.unwrap_or_default() != 0 {
            return;
        }
        // SYSCOIN: preserve `TipAboveFeeCap` for requests whose original cap is
        // below the priority fee instead of clamping the cap into a valid shape.
        if max_fee_per_gas < request.max_priority_fee_per_gas.unwrap_or_default() {
            return;
        }
        if max_fee_per_gas != 0 {
            request.max_fee_per_gas = Some(max_fee_per_gas.max(basefee));
        }
    }
}

// Transaction validation reserves gas_limit * gasPrice for legacy requests and
// gas_limit * maxFeePerGas for EIP-1559 requests. A priority-only estimate has
// no explicit cap, so CallFees derives basefee + tip. The estimate ceiling must
// use the matching maximum-cost price; using basefee alone makes the ceiling
// itself unaffordable whenever the simulated price exceeds basefee.
fn estimate_max_cost_gas_price(request: &TransactionRequest, basefee: U256) -> U256 {
    if let Some(gas_price) = request.gas_price {
        return U256::from(gas_price);
    }
    if let Some(max_fee_per_gas) = request.max_fee_per_gas {
        return U256::from(max_fee_per_gas);
    }
    match request.max_priority_fee_per_gas {
        Some(tip) if tip != 0 => basefee.saturating_add(U256::from(tip)),
        _ => U256::ZERO,
    }
}

/// Returns how much gas the sender can afford: `(balance - value) / gas_price`.
fn max_gas_from_balance<V: ViewState>(
    request: &TransactionRequest,
    gas_price: U256,
    storage_view: &mut V,
) -> Result<u64, EthCallError> {
    let balance = storage_view.balance(request.from.unwrap_or_default());

    let value = request.value.unwrap_or_default();
    let balance = balance
        .checked_sub(value)
        .ok_or(EthCallError::InvalidTransaction(
            InvalidTransaction::LackOfFundForMaxFee {
                fee: value,
                balance,
            },
        ))?;

    Ok(balance
        .checked_div(gas_price)
        .unwrap_or_default()
        .saturating_to())
}

/// Error types returned by `eth_call` implementation
#[derive(Debug, thiserror::Error)]
pub enum EthCallError {
    /// Policy service rejected the simulation request at the RPC admit
    /// boundary.
    #[error("simulation denied by policy service")]
    PolicyDenied,
    // todo: temporary, needs to be supported eventually
    #[error("block overrides are not supported in `eth_call`")]
    BlockOverridesNotSupported,
    // SYSCOIN: Operator resource limits are client errors, not VM or storage failures.
    #[error("call gas exceeds the configured limit of {limit}")]
    CallGasLimitExceeded { limit: u64 },
    #[error("simulation gas exceeds the configured request limit of {limit}")]
    SimulateGasLimitExceeded { limit: u64 },
    #[error("invalid `eth_simulateV1` params: {0}")]
    SimulateInvalidParams(String),
    #[error("invalid block override in `eth_simulateV1`: {0}")]
    SimulateInvalidBlockOverride(&'static str),
    #[error("block numbers must be in order: {got} <= {parent}")]
    SimulateBlockNumberInvalid { got: u64, parent: u64 },
    #[error("block timestamps must be in order: {got} <= {parent}")]
    SimulateBlockTimestampInvalid { got: u64, parent: u64 },
    #[error("block gas limit exceeded by the block's transactions")]
    SimulateBlockGasLimitExceeded,
    #[error("movePrecompileToAddress is not supported by this execution backend")]
    SimulateMovePrecompileNotSupported,
    // todo(EIP-4844)
    #[error("EIP-4844 transactions are not supported")]
    Eip4844NotSupported,
    // todo(EIP-7702)
    #[error("EIP-7702 transactions are not supported")]
    Eip7702NotSupported,
    #[error("upgrade transactions cannot be estimated")]
    UpgradeTxNotEstimatable,
    #[error("system transactions cannot be estimated")]
    SystemTxNotEstimatable,
    #[error("a signed private payment gas reservation is immutable")]
    PrivatePaymentNotEstimatable,
    #[error("missing canonical block hash for block {0}")]
    MissingCanonicalBlockHash(u64),

    /// Error while decoding or validating transaction request fees.
    #[error(transparent)]
    CallFees(#[from] CallFeesError),
    /// Missing a mandatary field `maxPriorityFeePerGas`. Only returned if transaction's minimal
    /// buildable type enforces this field to be present (i.e., not legacy or EIP-2930).
    #[error("missing `maxPriorityFeePerGas` field for EIP-1559 transaction")]
    MissingPriorityFee,

    /// Thrown if executing a transaction failed during estimate/call
    #[error("execution reverted: {0}")]
    Revert(RevertError),

    // Below is more or less temporary as the error hierarchy in ZKsync OS is going through a major
    // refactoring.
    /// Internal error propagated by ZKsync OS. Boxed due to its large size.
    #[error("ZKsync OS error: {0:?}")]
    ForwardSubsystemError(anyhow::Error),
    /// Transaction is invalid according to ZKsync OS.
    #[error("invalid transaction: {0:?}")]
    InvalidTransaction(InvalidTransaction),

    #[error(transparent)]
    Storage(#[from] RpcStorageError),
    #[error(transparent)]
    Repository(#[from] RepositoryError),
    #[error(transparent)]
    State(#[from] StateError),
    #[error(transparent)]
    StateOverride(#[from] StateOverrideError),

    /// Error occurred during debug tracing
    #[error("Tracer error: {0:?}")]
    CallTracerError(anyhow::Error),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simulation_keeps_signed_fee_cap_and_effective_price_distinct() {
        let fees = CallFees::ensure_fees(None, Some(8), Some(1), 3, false).unwrap();
        assert_eq!(fees.gas_price, 4);
        assert_eq!(original_fee_cap(Some(8), fees.gas_price), 8);
        assert_eq!(original_fee_cap(Some(0), 0), 0);
        assert_eq!(original_fee_cap(None, 4), 4);
    }

    #[tokio::test]
    async fn full_simulation_requires_write_policy_without_sender_exemption() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use zksync_os_interface::tracing::{BeginTxContext, TxValidator};
        use zksync_os_tx_validators::policy_client::{
            Component, Config, DEFAULT_POLICY_TRACE_LIMITS,
        };

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let service = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            let mut chunk = [0; 1024];
            let body_start = loop {
                let size = stream.read(&mut chunk).await.unwrap();
                assert_ne!(size, 0);
                bytes.extend_from_slice(&chunk[..size]);
                if let Some(index) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
                    break index + 4;
                }
            };
            let headers = std::str::from_utf8(&bytes[..body_start]).unwrap();
            assert!(headers.starts_with("POST /admit "));
            let length = headers
                .lines()
                .find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .map(|value| value.trim().parse::<usize>().unwrap())
                })
                .unwrap();
            while bytes.len() - body_start < length {
                let size = stream.read(&mut chunk).await.unwrap();
                assert_ne!(size, 0);
                bytes.extend_from_slice(&chunk[..size]);
            }
            let request: serde_json::Value =
                serde_json::from_slice(&bytes[body_start..body_start + length]).unwrap();
            let response = if request["accessType"] == "read" {
                r#"{"allow":true}"#
            } else {
                r#"{"allow":false}"#
            };
            stream.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", response.len(), response).as_bytes()).await.unwrap();
            request
        });
        let from = Address::from([0x11; 20]);
        let client = PolicyClient::new(Config {
            url: format!("http://{address}"),
            component: Component::Rpc,
            request_timeout: std::time::Duration::from_secs(5),
            protocol_version: "1".into(),
            expected_protocol_version: None,
            bypass_from: std::collections::HashSet::from([from]),
            trace_limits: DEFAULT_POLICY_TRACE_LIMITS,
            auth_token: Some("simulation-policy-test".into()),
        })
        .unwrap();
        let result = tokio::task::spawn_blocking(move || {
            let mut policy = public_execution_policy_session(Some(&client)).unwrap();
            policy.begin_tx(&BeginTxContext {
                from,
                to: Some(Address::ZERO),
                value: U256::ZERO,
                calldata: &[],
                gas_limit: 21_000,
            })
        })
        .await
        .unwrap();
        assert!(matches!(
            result,
            Err(InvalidTransaction::FilteredByValidator)
        ));
        assert_eq!(service.await.unwrap()["accessType"], "write");
        assert!(public_execution_policy_session(None).is_none());
    }

    // SYSCOIN: Exercise the first-probe policy boundary with a closed local transport, not VM work.
    #[tokio::test]
    async fn initial_estimate_probe_enforces_public_policy_before_a_failure_result() {
        use zksync_os_interface::tracing::{BeginTxContext, TxValidator};
        use zksync_os_tx_validators::policy_client::{
            Component, Config, DEFAULT_POLICY_TRACE_LIMITS,
        };

        let from = Address::from([0x11; 20]);
        let socket =
            std::env::temp_dir().join(format!("estimate-policy-{}.sock", std::process::id()));
        assert!(!socket.exists());
        let client = PolicyClient::new(Config {
            url: format!("unix://{}", socket.display()),
            component: Component::Rpc,
            request_timeout: std::time::Duration::from_millis(50),
            protocol_version: "1".into(),
            expected_protocol_version: None,
            bypass_from: std::collections::HashSet::from([from]),
            trace_limits: DEFAULT_POLICY_TRACE_LIMITS,
            auth_token: None,
        })
        .unwrap();
        let error = tokio::task::spawn_blocking(move || {
            initial_estimate_probe(Some(&client), |session| {
                let session = session.expect("initial probes must wire configured policy");
                let context = BeginTxContext {
                    from,
                    to: Some(Address::ZERO),
                    value: U256::ZERO,
                    calldata: &[],
                    gas_limit: 21_000,
                };
                Ok(session.begin_tx(&context).map(|()| {
                    panic!("an unsigned caller unexpectedly inherited a sender exemption")
                }))
            })
        })
        .await
        .unwrap()
        .unwrap_err();
        assert!(matches!(error, EthCallError::PolicyDenied));
    }

    // SYSCOIN: With no policy configured, ordinary execution outcomes are unchanged.
    #[test]
    fn initial_estimate_probe_preserves_unprotected_execution_outcomes() {
        for execution_result in [
            ExecutionResult::Success(ExecutionOutput::Call(vec![])),
            ExecutionResult::Revert(vec![1, 2]),
        ] {
            let expected = execution_result.clone();
            let output = initial_estimate_probe(None, |session| {
                assert!(session.is_none());
                Ok(Ok(TxOutput {
                    execution_result,
                    gas_used: 21_000,
                    gas_refunded: 0,
                    computational_native_used: 0,
                    native_used: 0,
                    pubdata_used: 0,
                    contract_address: None,
                    logs: vec![],
                    l2_to_l1_logs: vec![],
                    storage_writes: vec![],
                }))
            })
            .unwrap();
            match (output.execution_result, expected) {
                (
                    ExecutionResult::Success(ExecutionOutput::Call(actual)),
                    ExecutionResult::Success(ExecutionOutput::Call(expected)),
                )
                | (ExecutionResult::Revert(actual), ExecutionResult::Revert(expected)) => {
                    assert_eq!(actual, expected);
                }
                _ => panic!("initial probe changed its execution outcome"),
            }
        }
    }

    // SYSCOIN: Both ordinary and service calls pass this admission boundary before construction.
    #[test]
    fn call_gas_budget_preserves_defaults_and_rejects_excess() {
        let limit = 10_000_000;
        for transaction_type in [None, Some(0), Some(2), Some(L1PriorityTxType::TX_TYPE)] {
            for gas in [None, Some(0), Some(21_000), Some(limit)] {
                let mut request = TransactionRequest {
                    transaction_type,
                    gas,
                    nonce: Some(7),
                    ..Default::default()
                };
                let mut expected = request.clone();
                expected.gas = Some(gas.unwrap_or(limit));
                apply_call_gas_budget(&mut request, limit).unwrap();
                assert_eq!(request, expected);
            }
            for gas in [limit + 1, u64::MAX] {
                let mut request = TransactionRequest {
                    transaction_type,
                    gas: Some(gas),
                    ..Default::default()
                };
                assert!(matches!(
                    apply_call_gas_budget(&mut request, limit),
                    Err(EthCallError::CallGasLimitExceeded { limit: 10_000_000 })
                ));
            }
        }
        let mut request = TransactionRequest::default();
        apply_call_gas_budget(&mut request, 0).unwrap();
        assert_eq!(request.gas, Some(0));
        request.gas = Some(1);
        assert!(apply_call_gas_budget(&mut request, 0).is_err());
    }

    #[test]
    fn tx_type_runs_policy_only_for_l2_variants() {
        use alloy::consensus::TxType;
        assert!(tx_type_runs_policy(ZkTxType::L2(TxType::Legacy.into())));
        assert!(tx_type_runs_policy(ZkTxType::L2(TxType::Eip1559.into())));
        assert!(!tx_type_runs_policy(ZkTxType::L1));
        assert!(!tx_type_runs_policy(ZkTxType::Upgrade));
        assert!(!tx_type_runs_policy(ZkTxType::System));
    }

    #[test]
    fn public_policy_simulations_fail_closed_for_unsupported_vm_types() {
        // SYSCOIN: Preserve no-policy controls while rejecting unsupported public policy paths.
        assert!(
            ensure_public_policy_type_supported(true, ZkTxType::L2(TxType::Legacy.into())).is_ok()
        );
        for ty in [ZkTxType::L1, ZkTxType::Upgrade, ZkTxType::System] {
            assert!(matches!(
                ensure_public_policy_type_supported(true, ty),
                Err(EthCallError::PolicyDenied)
            ));
            assert!(ensure_public_policy_type_supported(false, ty).is_ok());
        }
    }

    #[test]
    fn gas_range_is_complete_for_zero_and_adjacent_bounds() {
        assert!(GasRange::new(0, 0).is_narrow_enough());
        assert!(GasRange::new(0, 1).is_narrow_enough());
        assert!(GasRange::new(1, 2).is_narrow_enough());
        assert!(!GasRange::new(0, 2).is_narrow_enough());
    }

    #[test]
    fn gas_range_biased_midpoint_does_not_overflow() {
        let range = GasRange::new(u64::MAX / 2 + 1, u64::MAX);

        assert_eq!(range.biased_midpoint(), range.midpoint());
    }

    #[test]
    fn estimate_fee_clamp_preserves_explicit_zero_fees() {
        let mut legacy = TransactionRequest::default().gas_price(0);
        clamp_estimate_request_fees_to_basefee(&mut legacy, 100);
        assert_eq!(legacy.gas_price, Some(0));

        let mut eip1559 = TransactionRequest::default()
            .max_fee_per_gas(0)
            .max_priority_fee_per_gas(0);
        clamp_estimate_request_fees_to_basefee(&mut eip1559, 100);
        assert_eq!(eip1559.max_fee_per_gas, Some(0));
    }

    #[test]
    fn estimate_fee_clamp_raises_positive_underpriced_fees() {
        let mut legacy = TransactionRequest::default().gas_price(1);
        clamp_estimate_request_fees_to_basefee(&mut legacy, 100);
        assert_eq!(legacy.gas_price, Some(100));

        let mut eip1559 = TransactionRequest::default()
            .max_fee_per_gas(1)
            .max_priority_fee_per_gas(0);
        clamp_estimate_request_fees_to_basefee(&mut eip1559, 100);
        assert_eq!(eip1559.max_fee_per_gas, Some(100));
    }

    #[test]
    fn estimate_balance_cap_preserves_affordability_for_all_fee_shapes() {
        let basefee = U256::from(10);
        let legacy = TransactionRequest::default().gas_price(120);
        assert_eq!(
            estimate_max_cost_gas_price(&legacy, basefee),
            U256::from(120)
        );

        let eip1559 = TransactionRequest::default()
            .max_fee_per_gas(20)
            .max_priority_fee_per_gas(10);
        let max_cost_price = estimate_max_cost_gas_price(&eip1559, basefee);
        assert_eq!(max_cost_price, U256::from(20));

        let balance = U256::from(1_000);
        let old_basefee_ceiling = balance / basefee;
        assert!(old_basefee_ceiling * max_cost_price > balance);

        let fee_cap_ceiling = balance / max_cost_price;
        assert!(fee_cap_ceiling * max_cost_price <= balance);

        let priority_only = TransactionRequest::default().max_priority_fee_per_gas(7);
        assert_eq!(
            estimate_max_cost_gas_price(&priority_only, basefee),
            U256::from(17)
        );
    }
}
