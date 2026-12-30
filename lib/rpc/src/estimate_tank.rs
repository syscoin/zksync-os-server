//! A priced estimate must use the same parent, code and credits for every probe.
use super::*;
use alloy::consensus::Transaction;
use zk_ee_0_5_6::system::{
    frame_context::fee_tank::{FrameFeeBalances, FrameFeeFundingError},
    metadata::chain_config::{ChainConfig, DEFAULT_MAX_TX_GAS_LIMIT},
};
use zk_os_api_0_5_6::frame_profile::{self, FrameProfile, ZKSYS_CHAIN_ID};
use zksync_os_interface::tracing::{NopTracer, NopValidator};
use zksync_os_interface::traits::ReadStorage as _;
use zksync_os_types::ExecutionVersion;

fn estimate_error(message: &'static str) -> EthCallError {
    EthCallError::ForwardSubsystemError(anyhow::anyhow!(message))
}

pub(super) fn priced(request: &TransactionRequest) -> bool {
    matches!(request.transaction_type, None | Some(0..=2))
        && (request.gas_price.unwrap_or_default() != 0
            || request.max_fee_per_gas.unwrap_or_default() != 0
            || request.max_priority_fee_per_gas.unwrap_or_default() != 0)
}

impl<RpcStorage: ReadRpcStorage> EthCallHandler<RpcStorage> {
    pub(super) fn estimate_with_tank(
        &self,
        mut request: TransactionRequest,
        block: BlockId,
        overrides: Option<StateOverride>,
    ) -> Result<U256, EthCallError> {
        if overrides.is_some() || request.chain_id.is_some_and(|id| id != ZKSYS_CHAIN_ID) {
            return Err(estimate_error("expected unmodified zkSYS state"));
        }
        // Resolve a numbered block once. Re-reading 'latest' across a reorg
        // could pair a replaced header's prices with the new branch's funds.
        let (context, number, hash) = if block.is_pending() {
            let context = self.estimate_context(Some(block))?;
            let parent = context
                .block_number
                .checked_sub(1)
                .ok_or_else(|| estimate_error("missing pending parent"))?;
            (
                context,
                parent,
                B256::from(context.block_hashes.0[255].to_be_bytes::<32>()),
            )
        } else {
            let number = self
                .storage
                .resolve_block_number(block)?
                .ok_or(RpcStorageError::BlockNotFound(block))?;
            let hash = canonical_block_hash(&self.storage, number)?;
            self.storage.check_state_hash(block, number)?;
            let context = self.estimate_context(Some(BlockId::number(number)))?;
            if context.block_number != number {
                return Err(estimate_error("zkSYS estimate block mismatch"));
            }
            (context, number, hash)
        };
        if context.chain_id != ZKSYS_CHAIN_ID
            || context.execution_version != ExecutionVersion::V8 as u32
        {
            return Err(estimate_error("expected zkSYS V8 context"));
        }
        let check_snapshot = || {
            if canonical_block_hash(&self.storage, number)? != hash
                || (block.is_pending() && self.storage.replay_storage().latest_record() != number)
            {
                return Err(estimate_error("zkSYS estimate parent changed"));
            }
            Ok(())
        };
        let mut view = self.storage.state_view_at(number)?;
        check_snapshot()?;
        let key = B256::from(frame_profile::marker_key().as_u8_array());
        if frame_profile::from_marker(context.chain_id, view.read(key).unwrap_or_default().0)
            != FrameProfile::Canonical
        {
            return Err(estimate_error("missing zkSYS Frame profile"));
        }
        let sender = request.from.unwrap_or_default();
        let chain = ChainConfig::new(context.chain_id, false, DEFAULT_MAX_TX_GAS_LIMIT)
            .map_err(|_| estimate_error("invalid fee estimate chain config"))?;
        let top = self
            .simulation_gas(request.gas)
            .min(context.gas_limit)
            .min(chain.max_tx_gas_limit());
        request.set_gas_limit(top);
        if request.nonce.is_none() {
            request.nonce = Some(view.nonce(sender).unwrap_or_default());
        }
        let explicit_cap = request.max_fee_per_gas.filter(|fee| *fee != 0);
        let mut tx = self.create_tx_from_request(request, &context, true)?;
        let fee_cap = match tx.inner.inner_mut() {
            ZkEnvelope::L2(L2Envelope::Legacy(inner)) => inner.tx().gas_price,
            ZkEnvelope::L2(L2Envelope::Eip2930(inner)) => inner.tx().gas_price,
            ZkEnvelope::L2(L2Envelope::Eip1559(inner)) => {
                // The common eth_call builder normalizes to the effective
                // price. Preserve the actual cap in the priced wrapper so
                // native admission and the separate tank boundary agree.
                if let Some(cap) = explicit_cap {
                    inner.tx_mut().max_fee_per_gas = cap;
                }
                inner.tx().max_fee_per_gas
            }
            _ => {
                return Err(estimate_error("unsupported fee estimate transaction"));
            }
        };

        let tank = zksync_os_multivm::prepaid_credit(&mut view, sender)
            .map_err(EthCallError::ForwardSubsystemError)?;
        let native = view.balance(sender);
        let native_value = tx.value();
        let cap = U256::from(fee_cap);
        let tip = tx
            .envelope()
            .max_priority_fee_per_gas()
            .map(U256::from)
            .unwrap_or(cap);
        let price = context
            .eip1559_basefee
            .saturating_add(tip.min(cap.saturating_sub(context.eip1559_basefee)))
            .min(cap);
        let no_funds = || {
            EthCallError::InvalidTransaction(InvalidTransaction::LackOfFundForMaxFee {
                fee: native_value,
                balance: native,
            })
        };
        let regions = FrameFeeBalances {
            native_sys: native,
            tank,
        }
        .estimate_gas_regions(native_value, price, cap, top)
        .map_err(|err| match err {
            FrameFeeFundingError::InsufficientNativeValue => no_funds(),
            _ => estimate_error("fee estimate invalid credit state"),
        })?;

        let run = |gas_limit, validator: Option<&mut PolicySession>| {
            let mut attempt = tx.clone();
            set_gas_limit(&mut attempt, gas_limit)?;
            match validator {
                Some(session) => {
                    let mut tracer = session.paired_tracer();
                    execute_with(attempt, context, view.clone(), &mut tracer, session)
                }
                None => execute_with(
                    attempt,
                    context,
                    view.clone(),
                    &mut NopTracer,
                    &mut NopValidator,
                ),
            }
            .map_err(EthCallError::ForwardSubsystemError)
        };
        let mut failure = None;
        let limit = regions
            .search(|gas_limit| match run(gas_limit, None)? {
                Ok(output) => match output.execution_result {
                    ExecutionResult::Success(_) => Ok(true),
                    ExecutionResult::Revert(output) => {
                        failure = Some(EthCallError::Revert(RevertError::new(Bytes::from(output))));
                        Ok(false)
                    }
                },
                Err(err)
                    if is_out_of_gas(&err)
                        || matches!(err, InvalidTransaction::EIP7623IntrinsicGasIsTooLow) =>
                {
                    failure = Some(EthCallError::InvalidTransaction(err));
                    Ok(false)
                }
                Err(err) => Err(EthCallError::InvalidTransaction(err)),
            })?
            .ok_or_else(|| failure.unwrap_or_else(no_funds))?;

        if let Some(client) = &self.policy_client {
            let mut session = client.session(AccessType::Write);
            let result =
                run(limit, Some(&mut session))?.map_err(map_simulate_invalid_to_call_error)?;
            if let ExecutionResult::Revert(data) = result.execution_result {
                return Err(EthCallError::Revert(RevertError::new(Bytes::from(data))));
            }
        }
        check_snapshot()?;
        Ok(U256::from(limit))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::RateLimits;
    use alloy::primitives::BlockNumber;
    use alloy::primitives::{keccak256, ruint::aliases::B160};
    use httpmock::prelude::*;
    use serde_json::json;
    use std::collections::BTreeMap;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    use std::time::Duration;
    use zk_ee_0_5_6::{common_structs::derive_flat_storage_key, utils::Bytes32};
    use zk_os_api::helpers::set_properties_code;
    use zk_os_basic_system::system_implementation::flat_storage_model::{
        ACCOUNT_PROPERTIES_STORAGE_ADDRESS, AccountProperties, address_into_special_storage_key,
    };
    use zksync_os_interface::traits::{PreimageSource, ReadStorage};
    use zksync_os_merkle_tree_api::MerkleTreeProver;
    use zksync_os_storage_api::{
        ReadBatch, ReadFinality, ReadReplay, ReadRepository, ReadStateHistory, ReplayRecord,
        StateResult, notifications::SubscribeToBlocks,
    };
    use zksync_os_tx_validators::policy_client::{Component, Config};

    fn credit_key(tank: Address, sender: Address) -> B256 {
        let mut input = [0u8; 64];
        input[12..32].copy_from_slice(sender.as_slice());
        flat_slot(tank, keccak256(input))
    }

    fn flat_slot(address: Address, slot: B256) -> B256 {
        B256::from(
            derive_flat_storage_key(
                &B160::from_be_bytes(address.into_array()),
                &Bytes32::from_array(slot.0),
            )
            .as_u8_array(),
        )
    }

    fn read_word(view: &mut impl ViewState, key: B256) -> U256 {
        U256::from_be_bytes(view.read(key).unwrap_or_default().0)
    }

    const SENDER: Address = Address::new([0x31; 20]);
    const TANK: Address = Address::new(frame_profile::ZKSYS_GAS_TANK_ADDRESS);
    const TARGET: Address = Address::new([0x42; 20]);
    const BLOCK: u64 = 1;
    const HASH: B256 = B256::new([0x71; 32]);
    const CREDIT: u64 = 60_000 * 1007;

    #[derive(Clone, Debug, Default)]
    struct State {
        slots: Arc<BTreeMap<B256, B256>>,
        preimages: Arc<BTreeMap<B256, Vec<u8>>>,
    }

    impl ReadStorage for State {
        fn read(&mut self, key: B256) -> Option<B256> {
            self.slots.get(&key).copied()
        }
    }

    impl PreimageSource for State {
        fn get_preimage(&mut self, hash: B256) -> Option<Vec<u8>> {
            self.preimages.get(&hash).cloned()
        }
    }

    #[derive(Clone, Debug)]
    struct Store {
        state: State,
        context: BlockContext,
        replace_when_read: Option<Arc<AtomicBool>>,
    }

    impl ReadStateHistory for Store {
        fn state_view_at(&self, number: BlockNumber) -> StateResult<impl ViewState> {
            if number == BLOCK {
                if let Some(changed) = &self.replace_when_read {
                    changed.store(true, Ordering::Relaxed);
                }
                Ok(self.state.clone())
            } else {
                Err(StateError::NotFound(number))
            }
        }
        fn block_range_available(&self) -> std::ops::RangeInclusive<u64> {
            BLOCK..=BLOCK
        }
    }

    impl ReadReplay for Store {
        fn canonical_hash(&self, number: BlockNumber) -> Option<B256> {
            let changed = self
                .replace_when_read
                .as_ref()
                .is_some_and(|v| v.load(Ordering::Relaxed));
            (number == BLOCK).then_some(if changed {
                B256::repeat_byte(0x72)
            } else {
                HASH
            })
        }
        fn get_context(&self, number: BlockNumber) -> Option<BlockContext> {
            (number == BLOCK).then_some(self.context)
        }
        fn get_replay_record_by_key(
            &self,
            _: BlockNumber,
            _: Option<Vec<u8>>,
        ) -> Option<ReplayRecord> {
            unreachable!("test resolves an exact numbered block")
        }
        fn latest_record(&self) -> BlockNumber {
            BLOCK
        }
    }

    impl ReadRpcStorage for Store {
        fn repository(&self) -> &dyn ReadRepository {
            unreachable!()
        }
        fn block_subscriptions(&self) -> &dyn SubscribeToBlocks {
            unreachable!()
        }
        fn replay_storage(&self) -> &dyn ReadReplay {
            self
        }
        fn finality(&self) -> &dyn ReadFinality {
            unreachable!()
        }
        fn batch(&self) -> &dyn ReadBatch {
            unreachable!()
        }
        fn tree(&self) -> &dyn MerkleTreeProver {
            unreachable!()
        }
    }

    fn config() -> RpcConfig {
        RpcConfig {
            address: "127.0.0.1:0".into(),
            eth_call_gas: 100_000,
            js_tracer_timeout: Duration::from_secs(1),
            js_tracer_max_memory_bytes: 0,
            eth_simulate_block_gas_limit: 100_000,
            max_connections: 5,
            max_request_size: 1,
            max_response_size: 1,
            max_batch_size: 8,
            parallel_batches: false,
            max_blocks_per_filter: 8,
            max_logs_per_response: 8,
            stale_filter_ttl: Duration::from_secs(1),
            l2_signer_blacklist: Default::default(),
            local_private_payments_genesis: None,
            ordinary_fixture_max_blocks: None,
            send_raw_transaction_sync_timeout: Duration::from_secs(1),
            gas_price_scale_factor: 1.0,
            estimate_gas_pubdata_price_factor: 1.0,
            rate_limits: RateLimits::None,
            method_filter: Default::default(),
        }
    }

    fn fixture(policy: Option<PolicyClient>, credit: u64) -> EthCallHandler<Store> {
        let mut state = State::default();
        let tank_runtime =
            alloy::hex::decode(include_str!("fixtures/zk_sys_tank.hex").trim()).unwrap();
        assert_eq!(
            keccak256(&tank_runtime).0,
            frame_profile::ZKSYS_GAS_TANK_RUNTIME_HASH
        );
        for (address, runtime) in [
            (SENDER, &[0x00][..]),
            (TANK, tank_runtime.as_slice()),
            // Revert if the actual GASPRICE is not 1007. An unpriced
            // policy rerun cannot accidentally pass the test.
            (
                TARGET,
                &[
                    0x3a, 0x61, 0x03, 0xef, 0x14, 0x60, 0x0b, 0x57, 0x5f, 0x5f, 0xfd, 0x5b, 0x00,
                ][..],
            ),
        ] {
            let mut account = AccountProperties::default();
            let code = set_properties_code(&mut account, runtime);
            let fingerprint = B256::from(account.bytecode_hash.as_u8_array());
            let hash = B256::from(account.compute_hash().as_u8_array());
            let key = zk_ee::common_structs::derive_flat_storage_key(
                &ACCOUNT_PROPERTIES_STORAGE_ADDRESS,
                &address_into_special_storage_key(&B160::from_be_bytes(address.into_array())),
            );
            let preimages = Arc::make_mut(&mut state.preimages);
            preimages.insert(fingerprint, code);
            preimages.insert(hash, account.encoding().to_vec());
            Arc::make_mut(&mut state.slots).insert(B256::from(key.as_u8_array()), hash);
        }
        let slots = Arc::make_mut(&mut state.slots);
        slots.insert(
            flat_slot(
                alloy::primitives::address!("000000000000000000000000000000000000800b"),
                B256::ZERO,
            ),
            B256::with_last_byte(57),
        );
        slots.insert(
            B256::from(frame_profile::marker_key().as_u8_array()),
            B256::from(frame_profile::ZKSYS_MARKER),
        );
        slots.insert(
            credit_key(TANK, SENDER),
            B256::from(U256::from(credit).to_be_bytes::<32>()),
        );
        slots.insert(
            flat_slot(TANK, B256::with_last_byte(1)),
            B256::from(U256::from(CREDIT).to_be_bytes::<32>()),
        );

        let store = Store {
            state,
            replace_when_read: None,
            context: BlockContext {
                chain_id: ZKSYS_CHAIN_ID,
                block_number: BLOCK,
                eip1559_basefee: U256::from(1000),
                native_price: U256::ONE,
                pubdata_price: U256::ONE,
                blob_fee: U256::ONE,
                gas_limit: 100_000,
                pubdata_limit: 1_000_000,
                execution_version: ExecutionVersion::V8 as u32,
                ..BlockContext::default()
            },
        };
        EthCallHandler::new(
            config(),
            store,
            ZKSYS_CHAIN_ID,
            watch::channel(None).1,
            policy,
        )
    }

    fn request(value: u64) -> TransactionRequest {
        serde_json::from_value(json!({
            "from": SENDER,
            "to": TARGET,
            "gas": "0x186a0",
            "maxFeePerGas": "0x5dc",
            "maxPriorityFeePerGas": "0x7",
            "value": U256::from(value),
        }))
        .unwrap()
    }

    #[test]
    fn simulation_ceiling_applies_before_l1_mint_and_l2_execution() {
        let handler = fixture(None, CREDIT);
        for (gas, expected) in [
            (None, 100_000),
            (Some(0), 0),
            (Some(22_000), 22_000),
            (Some(100_000), 100_000),
            (Some(100_001), 100_000),
            (Some(u64::MAX), 100_000),
        ] {
            for kind in [None, Some(L1PriorityTxType::TX_TYPE)] {
                let mut req = request(0);
                req.transaction_type = kind;
                req.nonce = Some(0);
                req.gas = gas;
                let mut tx = handler
                    .prepare_execution_env(req, Some(BlockId::number(BLOCK)), None)
                    .unwrap()
                    .transaction;
                assert_eq!(tx.gas_limit(), expected);
                if let ZkEnvelope::L1(inner) = tx.inner.inner_mut() {
                    assert_eq!(
                        inner.inner.to_mint,
                        U256::from(expected) * U256::from(inner.inner.max_fee_per_gas)
                    );
                } else {
                    assert!(kind.is_none());
                }
            }
        }
    }

    #[test]
    fn simulation_capacity_is_shared_and_returned_on_error() {
        let mut handler = fixture(None, CREDIT);
        handler.simulation_slots = Arc::new(tokio::sync::Semaphore::new(1));
        let other = handler.clone();
        let held = handler.reserve_simulation().unwrap();
        let block = Some(BlockId::number(BLOCK));
        assert!(matches!(
            other.call_impl(request(0), block, None, None),
            Err(EthCallError::SimulationBusy)
        ));
        assert!(matches!(
            other.estimate_gas_impl(request(0), block, None),
            Err(EthCallError::SimulationBusy)
        ));
        drop(held);
        let mut unsupported = request(0);
        unsupported.transaction_type = Some(6);
        assert!(matches!(
            other.call_impl(unsupported, block, None, None),
            Err(EthCallError::FrameRequestUnsupported)
        ));
        assert!(handler.reserve_simulation().is_ok());
    }

    fn on_vm_thread<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        std::thread::Builder::new()
            .stack_size(32 << 20)
            .spawn(f)
            .unwrap()
            .join()
            .unwrap()
    }

    #[test]
    #[ignore = "requires the zkOS zksys-5757 guest profile"]
    fn zero_sys_priced_request_and_policy_use_the_same_paid_probe() {
        let mock = MockServer::start();
        let admit = mock.mock(|when, then| {
            when.method(POST).path("/admit").json_body_includes(
                json!({
                    "from": SENDER, "to": TARGET, "accessType": "write"
                })
                .to_string(),
            );
            then.status(200).json_body(json!({"allow":true}));
        });
        let judge = mock.mock(|when, then| {
            when.method(POST).path("/judge").json_body_includes(
                json!({
                    "from": SENDER, "accessType": "write"
                })
                .to_string(),
            );
            then.status(200).json_body(json!({"allow":true}));
        });
        let policy = PolicyClient::new(Config {
            url: mock.base_url(),
            component: Component::Rpc,
            request_timeout: Duration::from_secs(2),
            protocol_version: "1".into(),
            expected_protocol_version: None,
            bypass_from: Default::default(),
            auth_token: Some("local-fixture-only".into()),
        })
        .unwrap();
        let gas = on_vm_thread(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let _guard = runtime.enter();
            let handler = fixture(Some(policy), CREDIT);
            let amount = handler
                .estimate_gas_impl(request(0), Some(BlockId::number(BLOCK)), None)
                .unwrap();
            let mut state = handler.storage.state.clone();
            assert_eq!(state.balance(SENDER), U256::ZERO);
            assert_eq!(
                read_word(&mut state, credit_key(TANK, SENDER)),
                U256::from(CREDIT)
            );
            amount
        });
        assert!(gas >= U256::from(21_000) && gas <= U256::from(60_000));
        assert!(
            serde_json::to_value(gas)
                .unwrap()
                .as_str()
                .unwrap()
                .starts_with("0x")
        );
        admit.assert_calls(1);
        judge.assert_calls(1);
    }

    #[test]
    #[ignore = "requires the zkOS zksys-5757 guest profile"]
    fn pending_estimate_uses_the_sealed_parent() {
        on_vm_thread(move || {
            let handler = fixture(None, CREDIT);
            let pending = handler
                .estimate_gas_impl(request(0), Some(BlockId::pending()), None)
                .unwrap();
            let sealed = handler
                .estimate_gas_impl(request(0), Some(BlockId::number(BLOCK)), None)
                .unwrap();
            assert_eq!(pending, sealed);
        });
    }

    #[test]
    #[ignore = "requires the zkOS zksys-5757 guest profile"]
    fn rejects_missing_funds_native_value_and_noncanonical_inputs() {
        on_vm_thread(move || {
            let block = Some(BlockId::number(BLOCK));
            let handler = fixture(None, CREDIT);
            assert!(matches!(
                handler.estimate_gas_impl(request(1), block, None),
                Err(EthCallError::InvalidTransaction(
                    InvalidTransaction::LackOfFundForMaxFee { .. }
                ))
            ));
            assert!(
                handler
                    .estimate_gas_impl(request(0), block, Some(StateOverride::default()))
                    .is_err()
            );

            let mut replaced = fixture(None, CREDIT);
            replaced.storage.replace_when_read = Some(Arc::new(AtomicBool::new(false)));
            for selector in [BlockId::number(BLOCK), BlockId::pending()] {
                replaced
                    .storage
                    .replace_when_read
                    .as_ref()
                    .unwrap()
                    .store(false, Ordering::Relaxed);
                let error = replaced
                    .estimate_gas_impl(request(0), Some(selector), None)
                    .unwrap_err();
                assert!(matches!(error, EthCallError::ForwardSubsystemError(err)
                    if err.to_string().contains("parent changed")));
            }
            let mut wrong = request(0);
            wrong.chain_id = Some(31337);
            assert!(handler.estimate_gas_impl(wrong, block, None).is_err());
            let mut bad = fixture(None, CREDIT);
            Arc::make_mut(&mut bad.storage.state.slots)
                .remove(&B256::from(frame_profile::marker_key().as_u8_array()));
            assert!(bad.estimate_gas_impl(request(0), block, None).is_err());
            let inconsistent = fixture(None, CREDIT + 1);
            assert!(
                inconsistent
                    .estimate_gas_impl(request(0), block, None)
                    .is_err()
            );
            let unfunded = fixture(None, 0);
            assert!(matches!(
                unfunded.estimate_gas_impl(request(0), block, None),
                Err(EthCallError::InvalidTransaction(
                    InvalidTransaction::LackOfFundForMaxFee { .. }
                ))
            ));
        });
    }
}
