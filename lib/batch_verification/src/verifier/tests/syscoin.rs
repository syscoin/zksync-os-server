use super::*;
use alloy::primitives::b256;
use alloy::sol_types::SolEvent;
use zksync_os_contract_interface::{
    IL1GenesisUpgrade::GenesisUpgrade, IMailbox::NewPriorityRequest, L2CanonicalTransaction,
};
use zksync_os_storage_api::ViewState;
use zksync_os_types::{
    FrameEnvelope, L1PriorityEnvelope, L1UpgradeEnvelope, L2Envelope, ZkEnvelope,
};

const PAYER: Address = address!("abc253229128422c5584555a9aa1a330faf96dc8");
const WITHDRAWER: Address = address!("f93e378eef420171957ef7b73cb38d7aca09c25b");
const PAYMENT: u64 = 12_345;
const PRINCIPAL: u64 = 2_000_000_000_000_000_000;
const DEPOSIT_GAS_LIMIT: u64 = 2_500_000;
const DEPOSIT_GAS_USED: u64 = 348_000;
const DEPOSIT_GAS_PRICE: u64 = 375_000_000;
// SYSCOIN: The UI sends unused priority gas to the L2 recipient. Only
// the executed portion is charged against the prepaid amount.
const CREDIT: u64 = PRINCIPAL + (DEPOSIT_GAS_LIMIT - DEPOSIT_GAS_USED) * DEPOSIT_GAS_PRICE;
const BASE_FEE: u64 = 1_000;
const PAYMENT_GAS_USED: u64 = 791_548;
const WITHDRAWAL_GAS_USED: u64 = 1_034_256;
const WITHDRAWAL: u64 = 1_000_000_000_000_000_000;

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
        traits::{NoFriProofSidecar, NoopTxCallback, TxListSource},
        types::ExecutionResult,
    };
    use zksync_os_types::ZksyncOsEncode;
    let (output, typed) = RunBlockForward::default()
        .run_block_with_frame_receipts(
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
    if let [tx] = record.transactions.as_slice()
        && let ZkEnvelope::L2(L2Envelope::Frame(frame)) = tx.envelope()
    {
        let [(0, raw)] = typed.as_slice() else {
            panic!("expected one typed receipt for the included Frame");
        };
        check_spend(tx, frame, &output, raw);
    } else {
        assert!(typed.is_empty());
    }
    for (tx, result) in record.transactions.iter().zip(output.tx_results) {
        let receipt = result.unwrap();
        if matches!(tx.envelope(), ZkEnvelope::L1(_)) && tx.value() == U256::from(PRINCIPAL) {
            assert_eq!(receipt.gas_used, DEPOSIT_GAS_USED);
        }
        assert!(matches!(
            receipt.execution_result,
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

// SYSCOIN: Only the feature-enabled test may export inputs. Refuse to mix a
// partial or earlier sequence with this run's guest comparison.
fn save_witness(dir: Option<&std::path::Path>, batch: &zksync_os_native_pig::NativeBatchRunOutput) {
    let Some(root) = dir else { return };
    let path = root.join(batch.first_block_number.to_string());
    std::fs::create_dir(&path).unwrap();
    let bytes = batch
        .prover_input
        .iter()
        .flat_map(|word| word.to_le_bytes())
        .collect::<Vec<_>>();
    std::fs::write(path.join("words.le32"), bytes).unwrap();
    std::fs::write(
        path.join("public-input.bin"),
        batch.batch_public_input_hash.0,
    )
    .unwrap();
}

// Reproduce Era's MultisigCommitter digest independently of the server's
// signature helper and commit calldata encoder.
fn multisig_digest(
    previous: &StoredBatchInfo,
    commit: zksync_os_contract_interface::IExecutorV33::CommitBatchInfoZKsyncOS,
) -> B256 {
    use alloy::sol_types::SolValue;
    use zksync_os_contract_interface::IExecutor;

    let domain_type =
        "EIP712Domain(string name,string version,uint256 chainId,address verifyingContract)";
    let commit_type = "CommitBatchesMultisig(address chainAddress,uint256 processBatchFrom,uint256 processBatchTo,bytes batchData)";
    let domain = keccak256(
        (
            keccak256(domain_type),
            keccak256("MultisigCommitter"),
            keccak256("1"),
            U256::from(L1),
            VALIDATOR_TIMELOCK,
        )
            .abi_encode_params(),
    );
    let number = U256::from(commit.batchNumber);
    let body = (IExecutor::StoredBatchInfo::from(previous), vec![commit]).abi_encode_params();
    let data_hash = keccak256([&[5u8][..], body.as_slice()].concat());
    let message =
        keccak256((keccak256(commit_type), DIAMOND, number, number, data_hash).abi_encode_params());
    keccak256([&b"\x19\x01"[..], domain.as_slice(), message.as_slice()].concat())
}

async fn check_external_signature(
    record: &ReplayRecord,
    tree: MerkleTree<RocksDBWrapper>,
    state: &MemoryStateHistory,
    previous: &StoredBatchInfo,
    pending: &PendingBatchInfo,
) {
    use alloy::sol_types::SolValue;
    use zksync_os_contract_interface::{IExecutor, IExecutorV33};

    let mut block = empty_tree_block(&tree, record.protocol_version.clone());
    block.record = record.clone();
    let mut l1 = test_l1_state().await;
    l1.l1_chain_id = L1;
    let mut responder = BatchVerificationResponder::new(
        L2,
        DIAMOND,
        SecretString::from(PRIVATE_KEY.to_owned()),
        DummyFinality::zero(),
        l1,
        state.clone(),
        tree,
        mpsc::channel(1).1,
        broadcast::channel(1).0,
    );
    responder.block_cache.insert(1, Arc::new(block)).unwrap();
    let mut envelope = crate::tests::dummy_batch_envelope(1, 1, 1);
    envelope.batch.chain_address = DIAMOND;
    envelope.batch.previous_stored_batch_info = previous.clone();
    envelope.batch.batch_info = pending.clone();
    let request = encode_verify_batch_request(&envelope, REQUEST_ID).unwrap();
    let mut commit =
        IExecutorV33::CommitBatchInfoZKsyncOS::abi_decode_validate(&request.commit_data).unwrap();
    assert_eq!(
        commit.chainConfigHash,
        B256::from(zksync_os_native_pig::v33_chain_config(L2).unwrap().hash())
    );
    let digest = multisig_digest(previous, commit.clone());
    commit.chainConfigHash = !commit.chainConfigHash;
    let mut wrong_config = request.clone();
    wrong_config.commit_data = commit.abi_encode().into();
    let mut other_chain = request.clone();
    let mut foreign = pending.commit_info.clone();
    foreign.chain_id = CHAIN_ID;
    other_chain.commit_data = IExecutorV33::CommitBatchInfoZKsyncOS::from(foreign)
        .abi_encode()
        .into();
    let mut old_abi = request.clone();
    old_abi.commit_data = IExecutor::CommitBatchInfoZKsyncOS::from(pending.commit_info.clone())
        .abi_encode()
        .into();
    let mut wrong_protocol = old_abi.clone();
    wrong_protocol.execution_protocol_version -= 1;
    let mut wrong_parent = request.clone();
    let mut parent = IExecutor::StoredBatchInfo::from(previous);
    parent.batchHash = !parent.batchHash;
    wrong_parent.prev_commit_data = parent.abi_encode().into();
    let mut extra_parent_word = request.clone();
    extra_parent_word.prev_commit_data =
        [&request.prev_commit_data[..], &[0u8; 32]].concat().into();
    let mut extra_commit_word = request.clone();
    extra_commit_word.commit_data = [&request.commit_data[..], &[0u8; 32]].concat().into();
    let mut wrong_state = request.clone();
    let mut output = pending.commit_info.clone();
    output.new_state_commitment = !output.new_state_commitment;
    wrong_state.commit_data = IExecutorV33::CommitBatchInfoZKsyncOS::from(output)
        .abi_encode()
        .into();
    for invalid in [
        wrong_config,
        other_chain,
        old_abi,
        wrong_protocol,
        wrong_parent,
        extra_parent_word,
        extra_commit_word,
        wrong_state,
    ] {
        assert!(matches!(
            responder.handle_verification_message(invalid).await.result,
            VerifyBatchOutcome::Refused(_)
        ));
    }

    // A refused proposal must leave the responder available for the canonical replay.
    let reply = responder.handle_verification_message(request).await;
    let VerifyBatchOutcome::Approved(bytes) = reply.result else {
        panic!("v33 replay refused: {:?}", reply.result);
    };
    let signature = alloy::primitives::Signature::from_raw(&bytes).unwrap();
    let signer = responder.signer.address();
    assert_eq!(
        signature.recover_address_from_prehash(&digest).unwrap(),
        signer
    );
    assert_ne!(
        signature
            .recover_address_from_prehash(&multisig_digest(previous, commit))
            .unwrap(),
        signer
    );
}

// SYSCOIN: Keep the generic development chain test separate. These are real events
// from an isolated registration on Anvil, using the release genesis and chain IDs.
#[test]
fn registered_v33_reopens_5757_history_and_replays_the_nevm_deposit() {
    run_registration(false);
}

#[test]
#[ignore = "requires --features zk_os_forward_system_0_5_6/zksys-5757"]
fn registered_5757_spends_and_withdraws_reopened_credit() {
    run_registration(true);
}

// The unoptimized VM can exceed libtest's default stack on Darwin. Scope
// the larger stack to this rehearsal, including its Tokio driver.
fn run_registration(spend: bool) {
    std::thread::Builder::new()
        .stack_size(32 << 20)
        .spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(replay_deposit(spend));
        })
        .unwrap()
        .join()
        .unwrap();
}

async fn replay_deposit(spend: bool) {
    let directory = if spend {
        std::env::var_os("ZKSYS_REGISTERED_WITNESS_DIRECTORY").map(PathBuf::from)
    } else {
        None
    };
    if let Some(path) = &directory {
        std::fs::create_dir(path).unwrap();
    }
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
    let initial = run(&record, tree.clone(), &state);
    assert_eq!(initial.upgrade_tx_hash, Some(upgrade_hash));
    assert_eq!(initial.number_of_layer1_txs, 0);
    let (first, _) = initial
        .seal_syscoin_poda_batch(&previous, 1, 1..=1, &protocol, L2, L1)
        .unwrap();
    save_witness(directory.as_deref(), &initial);
    if !spend {
        check_external_signature(&record, tree.clone(), &state, &previous, &first).await;
    }
    drop(tree);
    let previous = first.into_stored(previous.state_commitment);
    assert_eq!(previous.commitment, initial.batch_public_input_hash);
    let service = dir.path().join("block-1.json");
    std::fs::write(&service, serde_json::to_vec(&record).unwrap()).unwrap();
    let (hash, entries) = forward(&record, &mut state.view);
    let open = || MerkleTree::new(RocksDBWrapper::new(&path).unwrap()).unwrap();
    let mut tree = open();
    tree.extend(&entries).unwrap();
    state.block_range = 1..=1;
    assert_eq!(state.view.balance(PAYER), U256::ZERO);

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
                    "efadc4005b8170f8969c7eae1de4ecb35f5a99dfad59e82dad7808591dd49b1d"
                ))
            );
            check_deposit(&request.transaction, PAYER);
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
    let stored = pending.clone().into_stored(previous.state_commitment);
    assert_eq!(stored.commitment, original.batch_public_input_hash);

    assert_eq!(
        original.batch_public_input_hash,
        b256!("8b53e8094873412870ed77e937f6210a063855d326e4d9fa047ea396b9152937")
    );
    drop(state);
    drop(record);

    // Both restarts must start from the same parent. Rebuild the view from the
    // archived service block so a stale in-memory balance cannot mask a replay error.
    for attempt in 0..2 {
        let mut restored = MemoryStateHistory::from_genesis_state(&genesis);
        let first_record: ReplayRecord =
            serde_json::from_slice(&std::fs::read(&service).unwrap()).unwrap();
        assert_eq!(forward(&first_record, &mut restored.view).0, hash);
        restored.block_range = 1..=1;
        assert_eq!(restored.view.balance(PAYER), U256::ZERO);
        let replayed: ReplayRecord =
            serde_json::from_slice(&std::fs::read(&replay).unwrap()).unwrap();
        let reopened = run(&replayed, open(), &restored);
        let (again, _) = reopened
            .seal_syscoin_poda_batch(&previous, 2, 2..=2, &protocol, L2, L1)
            .unwrap();
        assert_eq!(again.clone().into_stored(previous.state_commitment), stored);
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
                .seal_syscoin_poda_batch(&stored, 2, 2..=2, &protocol, L2, L1)
                .is_err()
        );

        let (deposit_hash, writes) = forward(&replayed, &mut restored.view);
        assert_eq!(restored.view.balance(PAYER), U256::from(CREDIT));

        if spend && attempt == 1 {
            save_witness(directory.as_deref(), &reopened);
            open().extend(&writes).unwrap();
            spend_credit(
                restored,
                replayed,
                &path,
                deposit_hash,
                stored.clone(),
                &protocol,
                directory.as_deref(),
            );
        }
    }
}

fn check_spend(
    tx: &ZkTransaction,
    frame: &FrameEnvelope,
    block: &zk_os_forward_system_0_5_6::run::output::BlockOutput,
    raw: &[u8],
) {
    let [(index, id, fee)] = block.frame_fee_payments.as_slice() else {
        panic!("expected a single Frame charge");
    };
    assert_eq!(*index, 0);
    assert_eq!(id, tx.hash());
    assert_eq!(Address::from(fee.payer().to_be_bytes::<20>()), tx.signer());
    let receipt = block.tx_results[0].as_ref().unwrap();
    assert_eq!(
        frame.charged_fee(BASE_FEE, receipt.gas_used),
        Some(fee.base() + fee.tip())
    );
    // The registered payment uses the larger reference VM allowance. The
    // withdrawal uses Pali's stateless limit. zkSYS charges the signed budget.
    let (gas, tip, proof_gas) = if tx.signer() == PAYER {
        (PAYMENT_GAS_USED, 5_000, 250_100)
    } else {
        (WITHDRAWAL_GAS_USED, 0, 80_100)
    };
    let decoded = zksync_os_types::ZkReceiptEnvelope::from_frame_bytes(raw, vec![]).unwrap();
    let typed = decoded.as_receipt().unwrap();
    assert_eq!(typed.cumulative_gas_used, gas);
    let data = typed.frames.as_ref().unwrap();
    assert_eq!(data.payer, tx.signer());
    let proof = &data.frame_receipts[0];
    assert_eq!(proof.status, 1);
    assert_eq!(proof.gas_used.execution, proof_gas);
    assert_eq!(proof.gas_used.state, 0);
    assert!(proof.logs.is_empty());
    assert_eq!(
        fee.reserved(),
        U256::from(tx.gas_limit()) * U256::from(BASE_FEE + tip)
    );
    assert_eq!(receipt.gas_used, gas);
    assert_eq!(fee.tip(), U256::from(tip) * U256::from(receipt.gas_used));
    assert_eq!(fee.base() + fee.tip() + fee.refund(), fee.reserved());
    assert_eq!(
        fee.base(),
        U256::from(receipt.gas_used) * U256::from(BASE_FEE)
    );
    if tx.signer() == PAYER {
        assert_eq!(tx.value(), U256::from(PAYMENT));
        assert!(receipt.l2_to_l1_logs.is_empty());
        return;
    }
    assert_eq!(tx.signer(), WITHDRAWER);
    assert_eq!(tx.value(), U256::from(WITHDRAWAL));
    let [message] = receipt.l2_to_l1_logs.as_slice() else {
        panic!("expected a single L2 to L1 withdrawal");
    };
    assert_eq!(message.log.tx_number_in_block, 0);
    assert_eq!(
        message.log.sender,
        address!("0000000000000000000000000000000000008008")
    );
    assert_eq!(
        message.log.key,
        address!("000000000000000000000000000000000001000d").into_word()
    );
    assert_eq!(
        message.log.value,
        keccak256(message.preimage.as_ref().unwrap())
    );
    assert_eq!(
        message.log.value,
        b256!("de0d8504651ff8d42fb94059d6cdd8cce450c8eab7725787e6a7be6e6c4af2ab")
    );
}

fn signed_frame(name: &str, sender: Address, id: B256) -> ZkTransaction {
    let signed = std::fs::read_to_string(fixture(name)).unwrap();
    let frame = FrameEnvelope::parse_general(signed.trim().parse().unwrap()).unwrap();
    let tx = ZkEnvelope::L2(L2Envelope::Frame(frame))
        .try_into_recovered()
        .unwrap();
    assert_eq!(tx.signer(), sender);
    assert_eq!(*tx.hash(), id);
    tx
}

fn check_deposit(tx: &L2CanonicalTransaction, recipient: Address) {
    let destination = U256::from_be_slice(recipient.as_slice());
    assert_eq!(tx.to, destination);
    assert_eq!(tx.value, U256::from(PRINCIPAL));
    assert!(tx.data.is_empty());
    assert_eq!(tx.gasLimit, U256::from(DEPOSIT_GAS_LIMIT));
    assert_eq!(tx.gasPerPubdataByteLimit, U256::from(800));
    assert_eq!(tx.maxFeePerGas, U256::from(DEPOSIT_GAS_PRICE));
    assert_eq!(
        tx.reserved[0],
        U256::from(PRINCIPAL + DEPOSIT_GAS_LIMIT * DEPOSIT_GAS_PRICE)
    );
    assert_eq!(tx.reserved[1], destination);
}

// Native account CI compares this fixture with the freshly compiled 5757
// manifest. The host must deploy that exact code from a real priority request.
fn account_profile() -> serde_json::Value {
    serde_json::from_slice(&std::fs::read(fixture("account.json")).unwrap()).unwrap()
}

fn priority(id: u64, origin: B256, to: Address, value: u64) -> ZkTransaction {
    let log = event(&format!("priority-{id}.json"));
    assert_eq!(log.transaction_hash, Some(origin));
    assert_eq!(log.block_number, Some(158 + id));
    let request = NewPriorityRequest::decode_log(&log.inner).unwrap().data;
    assert_eq!(request.transaction.to, U256::from_be_slice(to.as_slice()));
    assert_eq!(request.transaction.value, U256::from(value));
    if id == 4 {
        let account = account_profile();
        let (salt, init) = request.transaction.data.split_at(32);
        let expected_salt: B256 = serde_json::from_value(account["salt"].clone()).unwrap();
        let init_hash: B256 = serde_json::from_value(account["initCodeHash"].clone()).unwrap();
        assert_eq!(B256::from_slice(salt), expected_salt);
        assert_eq!(keccak256(init), init_hash);
        assert_eq!(request.transaction.gasLimit, U256::from(10_000_000));
        assert_eq!(request.transaction.gasPerPubdataByteLimit, U256::from(800));
        assert_eq!(
            request.transaction.maxFeePerGas,
            U256::from(DEPOSIT_GAS_PRICE)
        );
    } else {
        assert_eq!(id, 5);
        check_deposit(&request.transaction, to);
    }
    assert_eq!(request.txId, U256::from(id));
    assert_eq!(
        request.transaction.reserved[0],
        request.transaction.value + request.transaction.maxFeePerGas * request.transaction.gasLimit
    );
    assert!(request.factoryDeps.is_empty());
    let hash = request.txHash;
    let entry = L1PriorityEnvelope::try_from(request).unwrap();
    assert_eq!(entry.priority_id(), id);
    assert_eq!(*entry.hash(), hash);
    ZkTransaction::from(entry)
}

// The two independent first-use signatures belong to different deterministic
// test wallets. Fund each from its own priority request, never a state override.
fn spend_credit(
    mut state: MemoryStateHistory,
    mut record: ReplayRecord,
    path: &std::path::Path,
    mut previous_hash: B256,
    mut parent: StoredBatchInfo,
    protocol: &ProtocolSemanticVersion,
    directory: Option<&std::path::Path>,
) {
    let account = account_profile();
    let implementation: Address = serde_json::from_value(account["address"].clone()).unwrap();
    let runtime_hash: B256 = serde_json::from_value(account["runtimeHash"].clone()).unwrap();
    let receiver = address!("aaaa000000000000000000000000000000000070");
    assert!(state.view.get_account(implementation).is_none());
    assert_eq!(state.view.balance(receiver), U256::ZERO);
    assert_eq!(state.view.balance(WITHDRAWER), U256::ZERO);
    let deploy = priority(
        4,
        b256!("e3c461e7bb9cac803f728a840bc63bb340eda536f4971c2b2ea6627ad20b7e0e"),
        address!("4e59b44847b379578588920ca78fbf26c0b4956c"),
        0,
    );
    let payment = signed_frame(
        "payment.hex",
        PAYER,
        b256!("5269a0554cc45879e464bebef66aa19ccd8d107396f764d5f70dd492554300b2"),
    );
    let funding = priority(
        5,
        b256!("edeb5b853f4aa9c9075909bab30268e3636af3c20f50c2cffec4e20af9241bd1"),
        WITHDRAWER,
        PRINCIPAL,
    );
    let withdrawal = signed_frame(
        "withdrawal.hex",
        WITHDRAWER,
        b256!("3c76eb49b20ca229f6ce85f3fb9ec40aeaab8436fbe69bae55873d221bd80465"),
    );
    let open = || MerkleTree::new(RocksDBWrapper::new(path).unwrap()).unwrap();
    for tx in [deploy, payment, funding, withdrawal] {
        let n = record.block_context.block_number + 1;
        record.previous_block_timestamp = record.block_context.timestamp;
        record.block_context.block_number = n;
        record.block_context.timestamp += 5;
        record.block_context.block_hashes = record.block_context.block_hashes.push(previous_hash);
        record.block_context.eip1559_basefee = U256::from(BASE_FEE);
        let priority = matches!(tx.envelope(), ZkEnvelope::L1(_));
        record.transactions = vec![tx];
        state.block_range = (n - 1)..=(n - 1);
        let replay: ReplayRecord =
            serde_json::from_slice(&serde_json::to_vec(&record).unwrap()).unwrap();
        assert_eq!(
            replay.transactions[0].storage_bytes(),
            record.transactions[0].storage_bytes()
        );
        let input = run(&replay, open(), &state);
        if priority {
            assert_eq!(
                input.priority_operations_hash,
                keccak256([keccak256([]).0, record.transactions[0].hash().0].concat())
            );
        }
        assert_eq!((input.chain_id, input.sl_chain_id), (L2, L1));
        assert_eq!(input.number_of_layer1_txs, u64::from(priority));
        assert_eq!(input.number_of_layer2_txs, u64::from(!priority));
        let (sealed, _) = input
            .seal_syscoin_poda_batch(&parent, n, n..=n, protocol, L2, L1)
            .unwrap();
        save_witness(directory, &input);
        parent = sealed.into_stored(parent.state_commitment);
        assert_eq!(parent.commitment, input.batch_public_input_hash);
        let (block_hash, writes) = forward(&replay, &mut state.view);
        previous_hash = block_hash;
        open().extend(&writes).unwrap();
        match n {
            3 => {
                assert_eq!(
                    state
                        .view
                        .get_account(implementation)
                        .unwrap()
                        .observable_bytecode_hash
                        .as_u8_array(),
                    runtime_hash.0
                );
                assert_eq!(state.view.balance(PAYER), U256::from(CREDIT));
            }
            4 => {
                assert_eq!(state.view.balance(receiver), U256::from(PAYMENT));
                assert_eq!(state.view.nonce(PAYER), Some(2));
                assert_eq!(
                    state.view.balance(PAYER),
                    U256::from(CREDIT - PAYMENT - PAYMENT_GAS_USED * (BASE_FEE + 5_000))
                );
                assert_eq!(state.view.balance(WITHDRAWER), U256::ZERO);
            }
            5 => assert_eq!(state.view.balance(WITHDRAWER), U256::from(CREDIT)),
            6 => {
                assert_eq!(state.view.nonce(WITHDRAWER), Some(2));
                assert_eq!(
                    state.view.balance(WITHDRAWER),
                    U256::from(CREDIT - WITHDRAWAL - WITHDRAWAL_GAS_USED * BASE_FEE)
                );
            }
            _ => unreachable!(),
        }
    }
}
