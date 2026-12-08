use alloy::primitives::{B256, U256, keccak256};
use blake2::{Blake2s256, Digest};
use zksync_os_contract_interface::models::StoredBatchInfo;
use zksync_os_genesis::GenesisState;

pub async fn load_genesis_stored_batch_info(
    genesis_state: &GenesisState,
    genesis_root_hash: B256,
    genesis_root_leaves: u64,
) -> anyhow::Result<StoredBatchInfo> {
    let genesis = genesis_batch_from_header(
        genesis_state.header.hash(),
        genesis_root_hash,
        genesis_root_leaves,
    );
    let state_commitment = genesis.state_commitment;

    anyhow::ensure!(
        genesis_state.expected_genesis_root == state_commitment,
        "Genesis state commitment mismatch, expected from genesis.json {:?}, calculated {state_commitment:?}",
        genesis_state.expected_genesis_root
    );

    Ok(genesis)
}

pub fn genesis_batch_from_header(header: B256, root: B256, leaves: u64) -> StoredBatchInfo {
    let hashes = std::iter::repeat_n(B256::ZERO, 255).chain([header]);
    let state_commitment = chain_state_commitment(root, leaves, 0, hashes, 0);
    StoredBatchInfo {
        batch_number: 0,
        state_commitment,
        number_of_layer1_txs: 0,
        priority_operations_hash: keccak256([]),
        dependency_roots_rolling_hash: B256::ZERO,
        // `DEFAULT_L2_LOGS_TREE_ROOT_HASH` is explicitly set to zero in L1 contracts.
        // See `era-contracts/l1-contracts/contracts/common/Config.sol`.
        l2_to_l1_logs_root_hash: B256::ZERO,
        commitment: B256::from(U256::ONE.to_be_bytes()),
        last_block_timestamp: Some(0),
    }
}

pub fn chain_state_commitment(
    root: B256,
    leaves: u64,
    height: u64,
    hashes: impl Iterator<Item = B256>,
    timestamp: u64,
) -> B256 {
    let mut history = Blake2s256::new();
    for hash in hashes {
        history.update(hash);
    }
    let mut state = Blake2s256::new();
    state.update(root);
    state.update(leaves.to_be_bytes());
    state.update(height.to_be_bytes());
    state.update(history.finalize());
    state.update(timestamp.to_be_bytes());
    B256::from_slice(&state.finalize())
}
