use alloy::{
    consensus::{Block, BlockBody, Sealed},
    primitives::{Address, B256, U256},
};
use anyhow::{Context, Result, ensure};
use futures::StreamExt;
use jsonrpsee::server::ServerBuilder;
use std::{
    collections::BTreeMap,
    path::Path,
    sync::{Arc, RwLock},
};
use tokio::sync::broadcast;
use zk_os_api_0_5_6::dev_frame::{
    LOCAL_PROFILE_VALUE, account_properties_key, inspect_local_call, local_profile_key,
};
use zk_os_basic_system_0_5_6::system_implementation::flat_storage_model::AccountProperties;
use zksync_os_interface::tracing::{NopTracer, NopValidator};
use zksync_os_interface::traits::{PreimageSource, ReadStorage};
use zksync_os_mempool::{
    MarkingTxStream, TxValidatorConfig,
    subpools::l2::{self, L2Subpool},
};
use zksync_os_merkle_tree::{MerkleTree, RocksDBWrapper};
use zksync_os_merkle_tree_api::{MerkleTreeProver, TreeEntry};
use zksync_os_observability::ComponentStateReporter;
use zksync_os_reth_compat::provider::ZkProviderFactory;
use zksync_os_rpc::ReadRpcStorage;
use zksync_os_sequencer::{
    execution::execute_block_in_vm::execute_block_in_vm,
    model::blocks::{InvalidTxPolicy, PreparedBlockCommand, SealPolicy},
};
use zksync_os_storage::{
    db::{BlockReplayStorage, ExecutedBatchStorage},
    in_memory::{Finality, RepositoryInMemory},
};
use zksync_os_storage_api::{
    notifications::{BlockNotification, SubscribeToBlocks},
    *,
};
use zksync_os_types::{BlockStartCursors, ProtocolSemanticVersion, ZkTransaction};
#[derive(Debug, Clone, Default)]
struct State {
    values: BTreeMap<B256, B256>,
    preimages: BTreeMap<B256, Vec<u8>>,
}
impl ReadStorage for State {
    fn read(&mut self, k: B256) -> Option<B256> {
        self.values.get(&k).copied()
    }
}
impl PreimageSource for State {
    fn get_preimage(&mut self, k: B256) -> Option<Vec<u8>> {
        self.preimages.get(&k).cloned()
    }
}
#[derive(Debug, Clone)]
struct Storage {
    states: Arc<RwLock<Vec<State>>>,
    repo: RepositoryInMemory,
    replay: BlockReplayStorage,
    notifications: broadcast::Sender<BlockNotification>,
    finality: Finality,
    batch: ExecutedBatchStorage,
    tree: Arc<MerkleTree<RocksDBWrapper>>,
}
impl Storage {
    fn new(
        root: &Path,
        state: State,
        repo: RepositoryInMemory,
        replay: BlockReplayStorage,
        tree: MerkleTree<RocksDBWrapper>,
    ) -> Self {
        Storage {
            states: Arc::new(RwLock::new(vec![state])),
            notifications: broadcast::channel(8).0,
            repo,
            replay,
            tree: Arc::new(tree),
            batch: ExecutedBatchStorage::new(&root.join("batch")),
            finality: Finality::new(FinalityStatus {
                last_committed_block: 0,
                last_committed_batch: 0,
                last_executed_block: 0,
                last_executed_batch: 0,
                last_finalized_executed_block: 0,
                last_finalized_executed_batch: 0,
            }),
        }
    }
}
impl ReadStateHistory for Storage {
    fn state_view_at(&self, h: u64) -> StateResult<impl ViewState> {
        self.states
            .read()
            .unwrap()
            .get(h as usize)
            .cloned()
            .ok_or(StateError::NotFound(h))
    }
    fn block_range_available(&self) -> std::ops::RangeInclusive<u64> {
        0..=(self.states.read().unwrap().len() - 1) as u64
    }
}
impl SubscribeToBlocks for Storage {
    fn subscribe_to_blocks(&self) -> broadcast::Receiver<BlockNotification> {
        self.notifications.subscribe()
    }
}
// The WAL is durable before the repository and state snapshot are installed.
// RPC readers must only observe the fully applied prefix, including on restart.
impl ReadReplay for Storage {
    fn latest_record(&self) -> u64 {
        *self.block_range_available().end()
    }
    fn get_context(&self, height: u64) -> Option<BlockContext> {
        self.replay
            .get_context(height)
            .filter(|_| height <= self.latest_record())
    }
    fn canonical_hash(&self, height: u64) -> Option<B256> {
        self.replay
            .canonical_hash(height)
            .filter(|_| height <= self.latest_record())
    }
    fn get_replay_record_by_key(&self, height: u64, key: Option<Vec<u8>>) -> Option<ReplayRecord> {
        self.replay
            .get_replay_record_by_key(height, key)
            .filter(|_| height <= self.latest_record())
    }
}
impl ReadRpcStorage for Storage {
    fn repository(&self) -> &dyn ReadRepository {
        &self.repo
    }
    fn block_subscriptions(&self) -> &dyn SubscribeToBlocks {
        self
    }
    fn replay_storage(&self) -> &dyn ReadReplay {
        self
    }
    fn finality(&self) -> &dyn ReadFinality {
        &self.finality
    }
    fn batch(&self) -> &dyn ReadBatch {
        &self.batch
    }
    fn tree(&self) -> &dyn MerkleTreeProver {
        self.tree.as_ref()
    }
}
fn context(general_frames: bool, reference_fees: bool) -> BlockContext {
    BlockContext {
        chain_id: 31337,
        gas_limit: 100_000_000,
        pubdata_limit: 2_000_000,
        execution_version: zksync_os_types::ExecutionVersion::V8 as u32,
        coinbase: Address::repeat_byte(if general_frames { 0xab } else { 0x96 }),
        eip1559_basefee: U256::from(if general_frames { 1 } else { 100_000 }),
        pubdata_price: U256::from(if reference_fees { 0 } else { 10 }),
        native_price: U256::from(u8::from(!reference_fees)),
        blob_fee: U256::ONE,
        ..Default::default()
    }
}
fn genesis(sender: Address, contract: Address) -> State {
    let mut state = State::default();
    let mut code_props = AccountProperties::default();
    let code = zk_os_api_0_5_6::helpers::set_properties_code(
        &mut code_props,
        &alloy::hex::decode("60003560001a806000556010575f5ffd5b00").unwrap(),
    );
    state
        .preimages
        .insert(B256::from(code_props.bytecode_hash.as_u8_array()), code);
    for (addr, props) in [
        (
            sender,
            AccountProperties {
                balance: U256::from(10u128.pow(18)),
                ..Default::default()
            },
        ),
        (contract, code_props),
    ] {
        let hash = B256::from(props.compute_hash().as_u8_array());
        state.values.insert(
            B256::from(account_properties_key(&addr.into_array()).as_u8_array()),
            hash,
        );
        state.preimages.insert(hash, props.encoding().to_vec());
    }
    state.values.insert(
        B256::from(local_profile_key().as_u8_array()),
        B256::from(LOCAL_PROFILE_VALUE),
    );
    state
}
/// Compiled by account PR 423 and executed against the pinned Bogota implementation.
fn canonical_genesis(path: &Path, reference_fees: bool) -> Result<State> {
    use alloy::primitives::{Bytes, b256, keccak256, ruint::aliases::B160};
    use zk_ee_0_5_6::common_structs::derive_flat_storage_key;
    use zk_os_api_0_5_6::frame_profile::{CANONICAL_MARKER, marker_key};

    #[derive(serde::Deserialize)]
    struct Fixture {
        #[serde(rename = "chainId")]
        chain_id: u64,
        alloc: BTreeMap<Address, Account>,
    }
    #[derive(serde::Deserialize)]
    struct Account {
        balance: U256,
        #[serde(with = "alloy::serde::quantity")]
        nonce: u64,
        code: Bytes,
        storage: BTreeMap<B256, U256>,
    }
    let bytes = std::fs::read(path)?;
    let digest = keccak256(&bytes);
    ensure!(
        digest == b256!("3a9c954d0d9bf3939b7ad54fafcd26e62cdb957438c87741b52623dfe006ca09")
            || (!reference_fees
                && digest
                    == b256!("9664d5a3a95c86ef95b408d79681843ddedfe8414c9a4ac73e7cb7a17106a1b5")),
        "unrecognized compiled frame fixture"
    );
    let fixture: Fixture = serde_json::from_slice(&bytes)?;
    ensure!(fixture.chain_id == 31337, "unexpected chain id");
    let mut state = State::default();
    for (address, account) in fixture.alloc {
        let mut props = AccountProperties {
            balance: account.balance,
            nonce: account.nonce,
            ..Default::default()
        };
        if !account.code.is_empty() {
            let padded = zk_os_api_0_5_6::helpers::set_properties_code(&mut props, &account.code);
            state
                .preimages
                .insert(B256::from(props.bytecode_hash.as_u8_array()), padded);
        }
        let hash = B256::from(props.compute_hash().as_u8_array());
        state.values.insert(
            B256::from(account_properties_key(&address.into_array()).as_u8_array()),
            hash,
        );
        state.preimages.insert(hash, props.encoding().to_vec());
        for (slot, value) in account.storage {
            let flat =
                derive_flat_storage_key(&B160::from_be_bytes(address.into_array()), &slot.0.into());
            state.values.insert(
                B256::from(flat.as_u8_array()),
                B256::from(value.to_be_bytes::<32>()),
            );
        }
    }
    state.values.insert(
        B256::from(marker_key().as_u8_array()),
        B256::from(CANONICAL_MARKER),
    );
    Ok(state)
}

async fn apply(
    storage: &Storage,
    prev: &State,
    txs: Vec<ZkTransaction>,
    ctx: BlockContext,
    existing: Option<Sealed<ReplayRecord>>,
) -> Result<
    Option<(
        State,
        Sealed<alloy::consensus::Header>,
        Vec<zksync_os_interface::types::AccountDiff>,
    )>,
> {
    let (reporter, _) = ComponentStateReporter::new("private_local_fixture");
    let cmd = PreparedBlockCommand {
        block_context: ctx,
        seal_policy: SealPolicy::UntilExhausted {
            allowed_to_finish_early: false,
        },
        invalid_tx_policy: if existing.is_some() {
            InvalidTxPolicy::Abort
        } else {
            InvalidTxPolicy::RejectAndContinue {
                mark_in_source: false,
            }
        },
        tx_source: MarkingTxStream::unmarkable(futures::stream::iter(txs)),
        metrics_label: "private_fixture",
        protocol_version: ProtocolSemanticVersion::new(0, 33, 2),
        expected_block_output_hash: existing.as_ref().map(|r| r.block_output_hash),
        previous_block_timestamp: ctx.timestamp.saturating_sub(1),
        force_preimages: vec![],
        expect_sl_chain_id_tx_after_upgrade: false,
        starting_cursors: BlockStartCursors::default(),
        interop_roots_per_block: 0,
        strict_subpool_cleanup: false,
    };
    let (block, record, rejected, _) =
        execute_block_in_vm(cmd, prev.clone(), &reporter, NopTracer, NopValidator)
            .await
            .map_err(|_| anyhow::anyhow!("private block failed"))?;
    if !rejected.is_empty() || record.transactions.is_empty() {
        ensure!(
            existing.is_none(),
            "rejected canonical transaction during replay"
        );
        return Ok(None);
    }
    let (block, _) = block.into_parts();
    let hash = block.header.hash();
    let mut next = prev.clone();
    for w in &block.storage_writes {
        next.values.insert(w.key, w.value);
    }
    next.preimages.extend(
        block
            .published_preimages
            .iter()
            .map(|(k, v)| (*k, v.clone())),
    );
    if let Some(expected) = existing {
        ensure!(
            expected.hash() == hash && expected.transactions == record.transactions,
            "replay diverged"
        );
    } else {
        storage
            .replay
            .write(Sealed::new_unchecked(record.clone(), hash), false)
            .await?;
    }
    let header = block.header.clone();
    let diffs = block.account_diffs.clone();
    let mut states = storage.states.write().unwrap();
    let (block, transactions) = storage.repo.populate_in_memory(block, record.transactions);
    states.push(next.clone());
    drop(states);
    let _ = storage.notifications.send(BlockNotification {
        block,
        transactions,
        failed_transactions: Default::default(),
    });
    Ok(Some((next, header, diffs)))
}
// Historical state views are kept in memory by this settlement-free example.
const MAX_FIXTURE_BLOCKS: u64 = 256;

#[tokio::main]
async fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let dir = args.next().context("specify private fixture datadir")?;
    let listen: std::net::SocketAddr = args.next().context("specify loopback address")?.parse()?;
    ensure!(listen.ip().is_loopback(), "loopback required");
    let max_blocks = std::env::var("ORDINARY_PRIVATE_FIXTURE_MAX_BLOCKS")
        .ok()
        .map(|v| v.parse::<u64>())
        .transpose()?
        .unwrap_or(MAX_FIXTURE_BLOCKS);
    ensure!(
        (1..=MAX_FIXTURE_BLOCKS).contains(&max_blocks),
        "invalid fixture block limit"
    );
    let seal_ms = std::env::var("ORDINARY_PRIVATE_FIXTURE_SEAL_INTERVAL_MS")
        .ok()
        .map(|v| v.parse::<u64>())
        .transpose()?
        .unwrap_or(100);
    ensure!(
        (100..=10000).contains(&seal_ms),
        "invalid fixture seal interval"
    );
    let root = Path::new(&dir);
    std::fs::create_dir_all(root)?;
    let arg = args.next();
    let reference_fees = arg.as_deref() == Some("--frame-fixture");
    let general_frames = reference_fees || arg.as_deref() == Some("--frame-fixture-priced");
    let initial_context = context(general_frames, reference_fees);
    let state = if general_frames {
        let path = args
            .next()
            .context("specify the compiled node fixture JSON")?;
        canonical_genesis(Path::new(&path), reference_fees)?
    } else {
        let raw = alloy::hex::decode(include_str!("private_fixtures/birth.hex").trim())?;
        let (claim, _) =
            inspect_local_call(&raw, 31337).map_err(|_| anyhow::anyhow!("bad fixture"))?;
        let sender = arg
            .map(|s| s.parse())
            .transpose()?
            .unwrap_or_else(|| Address::from(claim.sender));
        ensure!(
            sender != Address::ZERO && sender != Address::from(claim.recipient),
            "invalid fixture funding address"
        );
        genesis(sender, Address::from(claim.recipient))
    };
    ensure!(args.next().is_none(), "unexpected fixture arguments");
    let entries: Vec<_> = state
        .values
        .iter()
        .map(|(&key, &value)| TreeEntry { key, value })
        .collect();
    let tree_dir = root.join("genesis-tree");
    let mut tree = MerkleTree::<RocksDBWrapper>::new(RocksDBWrapper::new(&tree_dir)?)?;
    let expected = {
        let mut check = MerkleTree::<zksync_os_merkle_tree::PatchSet>::new(Default::default())?;
        check.extend(&entries)?.root_hash
    };
    if tree.latest_version()?.is_none() {
        ensure!(tree.extend(&entries)?.root_hash == expected);
    }
    ensure!(
        tree.root_hash(0)? == Some(expected),
        "operator genesis does not match datadir"
    );
    let mut header = zksync_os_genesis::genesis_header().into_inner();
    header.state_root = expected;
    header.gas_limit = initial_context.gas_limit;
    header.timestamp = initial_context.timestamp;
    header.base_fee_per_gas = Some(initial_context.eip1559_basefee.to());
    let header = Sealed::new(header);
    let hash = header.hash();
    let repo = RepositoryInMemory::new(Sealed::new_unchecked(
        Block {
            header: header.into_inner(),
            body: BlockBody::default(),
        },
        hash,
    ));
    let replay = BlockReplayStorage::new_without_genesis(&root.join("wal"), 31337);
    if let Some(saved) = replay.get_context(0) {
        ensure!(
            saved.native_price == initial_context.native_price
                && saved.pubdata_price == initial_context.pubdata_price
                && saved.coinbase == initial_context.coinbase,
            "fixture fee context differs from stored genesis"
        );
    } else {
        let r = ReplayRecord {
            block_context: initial_context,
            transactions: vec![],
            previous_block_timestamp: 0,
            node_version: "0.1.0".parse()?,
            protocol_version: ProtocolSemanticVersion::new(0, 33, 2),
            block_output_hash: B256::ZERO,
            force_preimages: vec![],
            starting_cursors: BlockStartCursors::default(),
        };
        replay.write(Sealed::new_unchecked(r, hash), false).await?;
    }
    ensure!(
        replay.canonical_hash(0) == Some(hash),
        "datadir genesis header mismatch"
    );
    let storage = Storage::new(root, state.clone(), repo.clone(), replay.clone(), tree);
    ensure!(
        replay.latest_record() <= max_blocks,
        "fixture history limit exceeded"
    );
    let mut state = state;
    for height in 1..=replay.latest_record() {
        let r = replay
            .get_replay_record_by_key(height, None)
            .context("missing WAL record")?;
        let h = replay
            .canonical_hash(height)
            .context("missing canonical hash")?;
        state = apply(
            &storage,
            &state,
            r.transactions.clone(),
            r.block_context,
            Some(Sealed::new_unchecked(r, h)),
        )
        .await?
        .context("missing canonical block on replay")?
        .0;
    }
    let pool = l2::in_memory(
        ZkProviderFactory::new(storage.clone(), repo, 31337),
        Default::default(),
        TxValidatorConfig {
            max_input_bytes: 8192,
        },
        None,
    );
    let mut config: zksync_os_rpc::RpcConfig =
        zksync_os_server::config::RpcConfig::default().into();
    config.address = listen.to_string();
    config.local_private_payments_genesis = Some(expected);
    config.ordinary_fixture_max_blocks = Some(max_blocks);
    let module =
        zksync_os_rpc::ordinary_private_fixture_rpc(config, storage.clone(), pool.clone())?;
    let http = ServerBuilder::default().build(listen).await?;
    println!("PRIVATE_FIXTURE {} {expected}", http.local_addr()?);
    if general_frames {
        println!(
            "PALI_FRAME_PROFILE {}",
            serde_json::json!({
                "schema": "private-native-frame-v1", "chainId": "0x7a69", "genesisBlockHash": hash
            })
        );
    }
    let _server = http.start(module);
    loop {
        tokio::time::sleep(std::time::Duration::from_millis(seal_ms)).await;
        let mut stream = pool.best_transactions_stream();
        let Some(Some(tx)) = futures::FutureExt::now_or_never(stream.next()) else {
            continue;
        };
        let ctx = zksync_os_rpc::ordinary_fixture_context(storage.replay_storage())?;
        if ctx.block_number > max_blocks {
            zksync_os_mempool::TransactionPool::remove_transactions(&pool, vec![*tx.hash()]);
            continue;
        }
        let hash = *tx.hash();
        let Some((new_state, header, diffs)) = apply(&storage, &state, vec![tx], ctx, None).await?
        else {
            zksync_os_mempool::TransactionPool::remove_transactions(&pool, vec![hash]);
            continue;
        };
        state = new_state;
        zksync_os_mempool::update_local_l2_head(&pool, header, &diffs, vec![hash]);
    }
}

#[tokio::test]
async fn rpc_reads_only_applied_blocks_while_the_wal_is_ahead() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let state = State::default();
    let tree = MerkleTree::<RocksDBWrapper>::new(RocksDBWrapper::new(&root.join("tree"))?)?;
    let header = zksync_os_genesis::genesis_header();
    let repo = RepositoryInMemory::new(Sealed::new_unchecked(
        Block {
            header: header.clone().into_inner(),
            body: BlockBody::default(),
        },
        header.hash(),
    ));
    let replay = BlockReplayStorage::new_without_genesis(&root.join("wal"), 31337);
    for height in 0..=1 {
        let record = ReplayRecord {
            block_context: BlockContext {
                block_number: height,
                timestamp: 70 + height,
                ..context(true, false)
            },
            transactions: vec![],
            previous_block_timestamp: 69 + height,
            node_version: "0.1.0".parse()?,
            protocol_version: ProtocolSemanticVersion::new(0, 33, 2),
            block_output_hash: B256::ZERO,
            force_preimages: vec![],
            starting_cursors: BlockStartCursors::default(),
        };
        let hash = if height == 0 {
            header.hash()
        } else {
            !header.hash()
        };
        replay
            .write(Sealed::new_unchecked(record, hash), false)
            .await?;
    }
    let storage = Storage::new(root, state.clone(), repo, replay.clone(), tree);
    let rpc = storage.replay_storage();
    assert_eq!(replay.latest_record(), 1);
    assert_eq!(rpc.latest_record(), 0);
    assert!(rpc.get_context(1).is_none());
    assert!(rpc.get_replay_record(1).is_none());
    assert!(rpc.canonical_hash(1).is_none());
    let next = zksync_os_rpc::ordinary_fixture_context(rpc)?;
    assert_eq!(next.timestamp, 71);
    assert_eq!(next.block_number, 1);
    assert_eq!(
        next.block_hashes.0[255],
        U256::from_be_bytes(header.hash().0)
    );
    storage.states.write().unwrap().push(state);
    assert_eq!(rpc.latest_record(), 1);
    assert_eq!(rpc.canonical_hash(1), Some(!header.hash()));
    assert!(rpc.get_context(1).is_some());
    Ok(())
}
