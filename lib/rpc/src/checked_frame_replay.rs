//! Replay the locally generated signed wallet vectors through the admission,
//! receipt and debug-call paths using the same unmodified pre-state.
use crate::sandbox::{call_trace, mark_atomic_rollbacks};
use alloy::eips::Encodable2718;
use alloy::primitives::ruint::aliases::B160;
use alloy::primitives::{Address, B256, Bytes, U256};
use alloy::rpc::types::trace::geth::{CallConfig, CallFrame};
use serde_json::Value;
use std::{collections::BTreeMap, path::Path};
use zk_ee::common_structs::derive_flat_storage_key;
use zk_os_api::helpers::set_properties_code;
use zk_os_api_0_5_6::frame_profile;
use zk_os_api_0_5_6::frame_wire::FrameTransaction;
use zk_os_basic_system::system_implementation::flat_storage_model::{
    ACCOUNT_PROPERTIES_STORAGE_ADDRESS, AccountProperties, address_into_special_storage_key,
};
use zksync_os_interface::tracing::{NopTracer, NopValidator};
use zksync_os_interface::traits::{NoopTxCallback, TxListSource};
use zksync_os_interface::traits::{PreimageSource, ReadStorage};
use zksync_os_multivm::run_block;
use zksync_os_storage_api::BlockContext;
use zksync_os_types::{ExecutionVersion, FrameEnvelope, L2Transaction};
use zksync_os_types::{L2Envelope, ZkTransaction, ZksyncOsEncode};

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

fn initial_state(alloc: &Value) -> State {
    assert_eq!(alloc["chainId"], 5757);
    let mut state = State::default();
    for (address, entry) in alloc["alloc"].as_object().unwrap() {
        let address = B160::from_be_bytes(address.parse::<Address>().unwrap().into_array());
        let mut account = AccountProperties {
            nonce: entry["nonce"]
                .as_str()
                .unwrap()
                .parse::<U256>()
                .unwrap()
                .to(),
            balance: entry["balance"].as_str().unwrap().parse().unwrap(),
            ..Default::default()
        };
        let code = alloy::hex::decode(entry["code"].as_str().unwrap()).unwrap();
        if !code.is_empty() {
            let code = set_properties_code(&mut account, &code);
            state
                .preimages
                .insert(account.bytecode_hash.as_u8_array().into(), code);
        }
        let hash = B256::from(account.compute_hash().as_u8_array());
        let key = derive_flat_storage_key(
            &ACCOUNT_PROPERTIES_STORAGE_ADDRESS,
            &address_into_special_storage_key(&address),
        );
        state.preimages.insert(hash, account.encoding().to_vec());
        state.slots.insert(key.as_u8_array().into(), hash);
        for (slot, value) in entry["storage"].as_object().unwrap() {
            let key = derive_flat_storage_key(
                &address,
                &zk_ee::utils::Bytes32::from_array(slot.parse::<U256>().unwrap().to_be_bytes()),
            );
            state.slots.insert(
                key.as_u8_array().into(),
                value.as_str().unwrap().parse::<U256>().unwrap().into(),
            );
        }
    }
    let key = derive_flat_storage_key(
        &B160::from_limbs([0x800b, 0, 0]),
        &zk_ee::utils::Bytes32::ZERO,
    );
    state
        .slots
        .insert(key.as_u8_array().into(), B256::with_last_byte(57));
    state.slots.insert(
        frame_profile::marker_key().as_u8_array().into(),
        frame_profile::ZKSYS_MARKER.into(),
    );
    state
}

fn load(path: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

#[test]
#[ignore = "requires the checked 5757 OS, PALI_CHECKED_VECTORS and a 64 MiB test stack"]
fn signed_checked_approval_replay() {
    let dir = std::env::var_os("PALI_CHECKED_VECTORS").unwrap();
    let dir = Path::new(&dir);
    let vectors = load(&dir.join("vectors-5757.json"));
    let mut checked = 0;
    for case in vectors["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let mut state = initial_state(&load(&dir.join(format!("alloc-{name}.json"))));
        let mut ctx = BlockContext {
            chain_id: 5757,
            block_number: 1,
            timestamp: 1790000100,
            eip1559_basefee: U256::ONE,
            blob_fee: U256::ONE,
            coinbase: Address::repeat_byte(0xab),
            gas_limit: u64::MAX / 256,
            pubdata_limit: u64::MAX,
            execution_version: ExecutionVersion::V8 as u32,
            ..Default::default()
        };
        for (i, raw) in case["txs"].as_array().unwrap().iter().enumerate() {
            let raw = alloy::hex::decode(raw.as_str().unwrap()).unwrap();
            let frame = FrameEnvelope::parse_general(raw.into()).unwrap();
            let tx = L2Transaction::new_unchecked(
                L2Envelope::Frame(frame.clone()),
                frame.claimed_sender(),
            );
            let hold = zksync_os_multivm::AdmittedFrame::execute(&tx, ctx, state.clone()).unwrap();
            assert!(hold.recheck(&tx, state.clone()).is_some());
            let tx = ZkTransaction::from(tx);
            let output = run_block(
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
            if i == 1 {
                let bytes =
                    std::fs::read_to_string(dir.join(format!("receipt-5757-{name}.hex"))).unwrap();
                assert_eq!(
                    output.frame_receipts[&0].encoded_2718(),
                    alloy::hex::decode(bytes.trim()).unwrap()
                );
                let trace = call_trace(
                    vec![tx],
                    ctx,
                    state.clone(),
                    CallConfig::default().with_log(),
                )
                .unwrap()
                .remove(0);
                let checked_failure = matches!(
                    name,
                    "false-approve-revert"
                        | "false-cleanup-revert"
                        | "empty-revert"
                        | "short-revert"
                        | "nonbool-revert"
                );
                assert_eq!(
                    trace
                        .calls
                        .iter()
                        .any(|c| c.error.as_deref() == Some("Frame RequireTrue failed")),
                    checked_failure,
                    "{name}"
                );
                let logs = trace.iter().flat_map(|c| &c.logs).count();
                assert_eq!(logs, output.tx_results[0].as_ref().unwrap().logs.len());
                eprintln!("{name}: matched admission, receipt, trace and {logs} committed logs");
                checked += 1;
            }
            state
                .slots
                .extend(output.storage_writes.into_iter().map(|w| (w.key, w.value)));
            state.preimages.extend(output.published_preimages);
            ctx.block_hashes = ctx.block_hashes.push(output.header.hash());
            ctx.block_number += 1;
            ctx.timestamp += 1;
        }
    }
    assert!(matches!(checked, 2 | 9));
}

#[test]
#[ignore = "requires the pre-release v33 RequireTrue OS checkout"]
fn require_true_distinguishes_false_reverts_skips_and_later_repeated_calls() {
    let frame = zksync_os_types::FrameEnvelope::parse_general(
        alloy::hex::decode(include_str!("../../types/tests/fixtures/require-true.hex").trim())
            .unwrap()
            .into(),
    )
    .unwrap();
    let wire = FrameTransaction::decode(frame.raw()).unwrap();
    let calls: Vec<_> = wire
        .frames()
        .map(|action| CallFrame {
            to: Some(
                action
                    .target
                    .map(|a| Address::from(*a))
                    .unwrap_or(frame.claimed_sender()),
            ),
            input: Bytes::copy_from_slice(action.data),
            value: Some(action.value),
            output: Some(Bytes::from(vec![0; 32])),
            typ: "CALL".to_string(),
            ..Default::default()
        })
        .collect();
    let statuses = [1, 1, 0, 2, 1];
    for returned in [vec![], vec![1], vec![0; 32], vec![1; 32], vec![0; 33]] {
        let mut roots = calls.clone();
        roots.remove(3);
        roots[2].output = Some(Bytes::from(returned.clone()));
        mark_atomic_rollbacks(&mut roots, &frame, statuses.into_iter()).unwrap();
        assert!(roots[0].error.is_none());
        assert_eq!(roots[1].error.as_deref(), Some("atomic batch reverted"));
        assert_eq!(roots[2].error.as_deref(), Some("Frame RequireTrue failed"));
        assert_eq!(
            roots[2].output.as_ref().map(AsRef::as_ref),
            Some(returned.as_slice())
        );
        assert!(roots[3].error.is_none());
    }
    // A failed check without an EVM-successful root must not steal the
    // later identical application's unflagged false return.
    let mut roots = calls.clone();
    roots.remove(3);
    roots[2].error = Some("execution reverted".into());
    mark_atomic_rollbacks(&mut roots, &frame, statuses.into_iter()).unwrap();
    assert_eq!(roots[2].error.as_deref(), Some("execution reverted"));
    assert!(roots[3].error.is_none());
    let mut roots = calls.clone();
    roots.drain(2..4);
    mark_atomic_rollbacks(&mut roots, &frame, statuses.into_iter()).unwrap();
    assert!(roots[2].error.is_none());
    let mut roots = calls;
    roots.remove(3);
    roots[2].output = Some(Bytes::copy_from_slice(B256::with_last_byte(1).as_slice()));
    assert!(mark_atomic_rollbacks(&mut roots, &frame, statuses.into_iter()).is_err());
    mark_atomic_rollbacks(&mut roots, &frame, [1, 1, 1, 0, 1].into_iter()).unwrap();
    assert_eq!(roots[2].error.as_deref(), Some("atomic batch reverted"));
    assert!(roots[3].error.is_none());
}
