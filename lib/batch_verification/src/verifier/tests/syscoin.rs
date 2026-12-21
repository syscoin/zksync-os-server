use super::*;
use alloy::primitives::b256;
use alloy::sol_types::SolEvent;
use zksync_os_contract_interface::{
    IL1GenesisUpgrade::GenesisUpgrade, IMailbox::NewPriorityRequest,
};
use zksync_os_storage_api::ViewState;
use zksync_os_types::{L1PriorityEnvelope, L1UpgradeEnvelope};

const DIAMOND: Address = address!("d24bff6d38ab1cdfa562757eee7f79444edb8c86");
const L2: u64 = 5757;
const L1: u64 = 57;

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("src/verifier/fixtures/syscoin-5757")
        .join(name)
}

fn event(name: &str) -> alloy::rpc::types::Log {
    let log: alloy::rpc::types::Log =
        serde_json::from_slice(&std::fs::read(fixture(name)).unwrap()).unwrap();
    assert_eq!(log.address(), DIAMOND);
    assert!(!log.removed);
    log
}

fn forward(record: &ReplayRecord, view: &mut MemoryStateView) -> (B256, Vec<TreeEntry>) {
    use zk_os_forward_system_0_5_6::run::RunBlockForward;
    use zksync_os_interface::{
        tracing::{NopTracer, NopValidator},
        traits::{NoFriProofSidecar, NoopTxCallback, RunBlock, TxListSource},
        types::ExecutionResult,
    };
    use zksync_os_types::ZksyncOsEncode;
    let output = RunBlockForward::default()
        .run_block(
            zksync_os_native_pig::v33_chain_config(L2).unwrap(),
            record.block_context,
            view.clone(),
            view.clone(),
            TxListSource {
                transactions: record
                    .transactions
                    .iter()
                    .cloned()
                    .map(|tx| tx.encode())
                    .collect(),
            },
            NoFriProofSidecar,
            NoopTxCallback,
            &mut NopTracer,
            &mut NopValidator,
        )
        .unwrap();
    assert_eq!(output.tx_results.len(), record.transactions.len());
    for result in output.tx_results {
        assert!(matches!(
            result.unwrap().execution_result,
            ExecutionResult::Success(_)
        ));
    }
    let entries = output
        .storage_writes
        .into_iter()
        .map(|write| {
            Arc::make_mut(&mut view.storage).insert(write.key, write.value);
            TreeEntry {
                key: write.key,
                value: write.value,
            }
        })
        .collect();
    Arc::make_mut(&mut view.preimages).extend(output.published_preimages);
    (output.header.hash(), entries)
}

fn run(
    record: &ReplayRecord,
    tree: MerkleTree<RocksDBWrapper>,
    state: &MemoryStateHistory,
) -> zksync_os_native_pig::NativeBatchRunOutput {
    zksync_os_native_pig::generate_syscoin_poda_batch_run(
        &[NativeBatchBlock {
            replay_record: record,
            tree_data: None,
        }],
        state,
        tree,
    )
    .unwrap()
}

// SYSCOIN: Keep the generic development chain test separate. These are real events
// from an isolated registration on Anvil, using the release genesis and chain IDs.
#[tokio::test]
async fn registered_v33_reopens_5757_history_and_replays_the_nevm_deposit() {
    let registration = event("upgrade.json");
    assert_eq!(
        registration.transaction_hash,
        Some(b256!(
            "38a8140e6015682f822f1c09406ae74586f2fdc21121fef16877a3010b8c1b89"
        ))
    );
    let data = GenesisUpgrade::decode_log(&registration.inner)
        .unwrap()
        .data;
    assert_eq!(data._zkChain, DIAMOND);
    assert!(data._factoryDeps.is_empty());
    let protocol = ProtocolSemanticVersion::try_from(data._protocolVersion).unwrap();
    assert_eq!(protocol, ProtocolSemanticVersion::new(0, 33, 2));
    let upgrade = L1UpgradeEnvelope::try_from(data._l2Transaction).unwrap();
    let upgrade_hash = *upgrade.hash();

    let genesis = build_genesis(
        &FileGenesisInputSource::new(fixture("genesis.json")),
        L2,
        &protocol,
    )
    .await
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tree");
    let tree = genesis_tree(&genesis, &path);
    let previous = genesis_stored_batch_info(&genesis, &tree);
    assert_eq!(
        previous.hash(),
        b256!("d1ea5af56a570abacb04af5eee3997e0b4697dfb4560e9716b402b8970f04651")
    );
    let mut record = empty_replay_record(protocol.clone());
    record.block_context.chain_id = L2;
    record.block_context.block_hashes = genesis.context.block_hashes.push(genesis.header.hash());
    record.transactions = vec![
        ZkTransaction::from(upgrade),
        ZkTransaction::from(SystemTxEnvelope::set_sl_chain_id(L1, u64::MAX)),
    ];
    record.block_context.timestamp = 1_733_000_421;
    let mut state = MemoryStateHistory::from_genesis_state(&genesis);
    let initial = run(&record, tree, &state);
    assert_eq!(initial.upgrade_tx_hash, Some(upgrade_hash));
    assert_eq!(initial.number_of_layer1_txs, 0);
    let (first, _) = initial
        .seal_syscoin_poda_batch(&previous, 1, 1..=1, &protocol, L2, L1)
        .unwrap();
    let previous = first.into_stored();
    let service = dir.path().join("block-1.json");
    std::fs::write(&service, serde_json::to_vec(&record).unwrap()).unwrap();
    let (hash, entries) = forward(&record, &mut state.view);
    let open = || MerkleTree::new(RocksDBWrapper::new(&path).unwrap()).unwrap();
    let mut tree = open();
    tree.extend(&entries).unwrap();
    state.block_range = 1..=1;
    let recipient = address!("a1c91592efdfa6be5ca898ad13874ee9dd0cca3b");
    assert_eq!(state.view.balance(recipient), U256::ZERO);

    // Service transactions must occupy their own block before admitting deposits.
    record.block_context.block_number = 2;
    record.previous_block_timestamp = record.block_context.timestamp;
    record.block_context.timestamp = 1_733_000_806;
    record.block_context.block_hashes = record.block_context.block_hashes.push(hash);
    record.transactions.clear();
    let mut priority_hash = keccak256([]);
    for id in 0..4u64 {
        let log = event(&format!("priority-{id}.json"));
        assert_eq!(log.block_number, Some(158 + id));
        let request = NewPriorityRequest::decode_log(&log.inner).unwrap().data;
        assert_eq!(request.txId, U256::from(id));
        assert!(request.factoryDeps.is_empty());
        if id == 3 {
            assert_eq!(
                log.transaction_hash,
                Some(b256!(
                    "9f264a62998b3068cc77fdc6f8c4eeca7bff3529b5a17c84e833f8c95ec8f973"
                ))
            );
            assert_eq!(
                request.transaction.to,
                U256::from_be_slice(recipient.as_slice())
            );
            assert_eq!(
                request.transaction.value,
                U256::from(2_000_000_000_000_000_000u64)
            );
            assert_eq!(
                request.transaction.reserved[0],
                U256::from(2_001_125_000_000_000_000u64)
            );
        } else {
            assert_eq!(request.transaction.value, U256::ZERO);
        }
        let expected = request.txHash;
        let envelope = L1PriorityEnvelope::try_from(request).unwrap();
        assert_eq!(envelope.priority_id(), id);
        assert_eq!(*envelope.hash(), expected);
        priority_hash = keccak256([priority_hash.0, expected.0].concat());
        record.transactions.push(ZkTransaction::from(envelope));
    }

    let replay = dir.path().join("block-2.json");
    std::fs::write(&replay, serde_json::to_vec(&record).unwrap()).unwrap();
    let original = run(&record, tree, &state);
    assert_eq!(original.upgrade_tx_hash, None);
    assert_eq!(original.number_of_layer1_txs, 4);
    assert_eq!(original.priority_operations_hash, priority_hash);
    let (pending, _) = original
        .seal_syscoin_poda_batch(&previous, 2, 2..=2, &protocol, L2, L1)
        .unwrap();

    assert_eq!(
        original.batch_public_input_hash,
        b256!("d0d0065537e27d4b6a3e98e8f6f9e6b6c2a42c238c709ee6949a3d030af7b4c0")
    );
    drop(state);
    drop(record);

    // Both restarts must start from the same parent. Rebuild the view from the
    // archived service block so a stale in-memory balance cannot mask a replay error.
    for _ in 0..2 {
        let mut restored = MemoryStateHistory::from_genesis_state(&genesis);
        let first_record: ReplayRecord =
            serde_json::from_slice(&std::fs::read(&service).unwrap()).unwrap();
        assert_eq!(forward(&first_record, &mut restored.view).0, hash);
        restored.block_range = 1..=1;
        assert_eq!(restored.view.balance(recipient), U256::ZERO);
        let replayed: ReplayRecord =
            serde_json::from_slice(&std::fs::read(&replay).unwrap()).unwrap();
        let reopened = run(&replayed, open(), &restored);
        let (again, _) = reopened
            .seal_syscoin_poda_batch(&previous, 2, 2..=2, &protocol, L2, L1)
            .unwrap();
        assert_eq!(
            serde_json::to_value(&pending).unwrap(),
            serde_json::to_value(&again).unwrap()
        );
        assert_eq!(
            original.batch_public_input_hash,
            reopened.batch_public_input_hash
        );
        assert_eq!(original.pubdata, reopened.pubdata);
        assert!(original.prover_input == reopened.prover_input);
        assert!(
            reopened
                .seal_syscoin_poda_batch(&previous, 2, 2..=2, &protocol, L2, 31337)
                .is_err()
        );
        assert!(
            reopened
                .seal_syscoin_poda_batch(
                    &pending.clone().into_stored(),
                    2,
                    2..=2,
                    &protocol,
                    L2,
                    L1
                )
                .is_err()
        );

        forward(&replayed, &mut restored.view);
        assert_eq!(
            restored.view.balance(recipient),
            U256::from(2_000_000_000_000_000_000u64)
        );
    }
}
