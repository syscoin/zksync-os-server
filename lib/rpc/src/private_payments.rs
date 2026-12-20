use crate::ReadRpcStorage;
use alloy::eips::Typed2718;
use alloy::primitives::{Address, B256, U256, b256};
use jsonrpsee::{RpcModule, types::ErrorObjectOwned};
use serde_json::{Value, json};
use zk_os_api_0_5_6::frame_profile::{self, FrameProfile};
use zksync_os_interface::traits::ReadStorage;

const PRIVATE_GUEST_SHA256: B256 =
    b256!("27e3f0b3905621074951c8048ec6a30b5a754338855d80606569ce4ece2a5bfd");
const PROFILE_KEY: B256 = b256!("0180a66fbcaa3faa511a69877c038bc5a705dafcb0dc608c9d5bbc26a10821c9");
const PROFILE_VALUE: B256 =
    b256!("758b3df79f0fdb1b63c5f8c924843ff083a27571457689eea1633e4e2d93f9f3");
pub(crate) fn tx_gas_limit(block_limit: u64) -> u64 {
    block_limit.min(zk_ee_0_5_6::system::metadata::chain_config::DEFAULT_MAX_TX_GAS_LIMIT)
}
fn rpc_error(error: impl std::fmt::Display) -> ErrorObjectOwned {
    ErrorObjectOwned::owned(-32000, error.to_string(), None::<()>)
}
/// Returns the guest profile marker committed in the pinned genesis tree.
pub fn committed_private_profile_marker(
    tree_prover: &dyn zksync_os_merkle_tree_api::MerkleTreeProver,
    expected: B256,
) -> anyhow::Result<Option<B256>> {
    let (proof, tree) = tree_prover
        .prove(0, &[PROFILE_KEY])?
        .ok_or_else(|| anyhow::anyhow!("missing private genesis tree"))?;
    anyhow::ensure!(
        tree.root_hash == expected,
        "private genesis state root mismatch"
    );
    let committed = proof.verify_reads(
        &zksync_os_merkle_tree_api::Blake2Hasher,
        tree_prover.tree_depth(),
        tree,
        &[PROFILE_KEY],
    )?;
    committed
        .read_entries
        .get(&PROFILE_KEY)
        .copied()
        .ok_or_else(|| anyhow::anyhow!("genesis proof omitted requested marker key"))
}

pub(crate) fn checked_genesis(
    chain_id: u64,
    storage: &impl ReadRpcStorage,
    expected: B256,
) -> anyhow::Result<FrameProfile> {
    let marker = committed_private_profile_marker(storage.tree(), expected)?
        .ok_or_else(|| anyhow::anyhow!("private profile marker missing from pinned genesis"))?;
    anyhow::ensure!(
        storage.state_view_at(0)?.read(PROFILE_KEY) == Some(marker),
        "private genesis marker mismatch"
    );
    let profile = frame_profile::from_marker(chain_id, marker.0);
    anyhow::ensure!(
        matches!(profile, FrameProfile::Legacy | FrameProfile::Canonical),
        "unsupported private genesis profile"
    );
    Ok(profile)
}
fn snapshot(
    storage: &impl ReadRpcStorage,
    genesis: B256,
    requested: Option<u64>,
) -> anyhow::Result<(u64, B256)> {
    anyhow::ensure!(
        checked_genesis(31337, storage, genesis)? == FrameProfile::Legacy,
        "unsupported private payment RPC profile"
    );
    let height = requested.unwrap_or_else(|| storage.replay_storage().latest_record());
    let ctx = storage
        .replay_storage()
        .get_context(height)
        .ok_or_else(|| anyhow::anyhow!("missing sealed context"))?;
    anyhow::ensure!(
        ctx.chain_id == 31337
            && ctx.execution_version == zksync_os_types::ExecutionVersion::V8 as u32,
        "wrong private block context"
    );
    let block = storage
        .replay_storage()
        .canonical_hash(height)
        .ok_or_else(|| anyhow::anyhow!("missing sealed hash"))?;
    anyhow::ensure!(
        storage.state_view_at(height)?.read(PROFILE_KEY) == Some(PROFILE_VALUE),
        "private state marker mismatch"
    );
    Ok((height, block))
}
pub(crate) fn register(
    module: &mut RpcModule<()>,
    storage: impl ReadRpcStorage,
    genesis: B256,
    has_capacity: impl Fn() -> bool + Send + Sync + Clone + 'static,
) -> anyhow::Result<()> {
    let s = storage.clone();
    module.register_blocking_method(
        "zks_getPrivatePaymentProfile",
        move |params, _, _| -> Result<Value, ErrorObjectOwned> {
            if !params.parse::<Vec<Value>>()?.is_empty() {
                return Err(rpc_error("unexpected profile arguments"));
            }
            let (height, hash) = snapshot(&s, genesis, None).map_err(rpc_error)?;
            let block = s
                .repository()
                .get_block_by_number(height)
                .map_err(rpc_error)?
                .ok_or_else(|| rpc_error("missing sealed header"))?;
            if block.hash() != hash {
                return Err(rpc_error("sealed header hash mismatch"));
            }
            let fee = block
                .header
                .base_fee_per_gas
                .ok_or_else(|| rpc_error("missing sealed base fee"))?;
            let context = s
                .replay_storage()
                .get_context(height)
                .ok_or_else(|| rpc_error("missing sealed prices"))?;
            Ok(json!({
                "nativePrice": context.native_price,
                "pubdataPrice": context.pubdata_price,
                "baseFeePerGas": U256::from(fee),
                "schema": "ordinary-private-v1",
                "chainId": "0x7a69",
                "genesisStateRoot": genesis,
                "guestSha256": PRIVATE_GUEST_SHA256,
                "profileMarker": PROFILE_VALUE,
                "blockNumber": U256::from(height),
                "blockHash": hash,
            }))
        },
    )?;
    let budgets = storage.clone();
    module.register_blocking_method(
        "zks_checkPrivatePaymentBudget",
        move |params, _, _| -> Result<Value, ErrorObjectOwned> {
            use alloy::primitives::U64;
            let (height, gas, fee, tip, length): (U64, U64, U256, U256, U64) = params.parse()?;
            let (height, hash) =
                snapshot(&budgets, genesis, Some(height.to())).map_err(rpc_error)?;
            let ctx = budgets
                .replay_storage()
                .get_context(height)
                .ok_or_else(|| rpc_error("missing sealed fee context"))?;
            let gas = gas.to::<u64>();
            let len = length.to::<u64>();
            let ok = has_capacity()
                && gas <= tx_gas_limit(ctx.gas_limit)
                && zk_os_api_0_5_6::helpers::validate_local_call_budget(
                    gas,
                    fee,
                    tip,
                    len,
                    ctx.eip1559_basefee,
                    ctx.native_price,
                    ctx.pubdata_price,
                )
                .is_ok();
            Ok(json!({"blockHash":hash,"ok":ok}))
        },
    )?;
    let receipts = storage.clone();
    module.register_blocking_method(
        "zks_getPrivatePaymentReceipt",
        move |params, _, _| -> Result<Value, ErrorObjectOwned> {
            let id: B256 = params.one()?;
            let Some(stored) = receipts
                .repository()
                .get_stored_transaction(id)
                .map_err(rpc_error)?
            else {
                return Ok(Value::Null);
            };
            if stored.receipt.ty() != 6 {
                return Ok(Value::Null);
            }
            let meta = stored.meta;
            let (_, hash) =
                snapshot(&receipts, genesis, Some(meta.block_number)).map_err(rpc_error)?;
            if hash != meta.block_hash {
                return Err(rpc_error("receipt is not on the sealed chain"));
            }
            Ok(json!({
                "transactionHash": id,
                "transactionIndex": U256::from(meta.tx_index_in_block),
                "blockHash": hash,
                "blockNumber": U256::from(meta.block_number),
                "type": "0x6",
                "status": if stored.receipt.status() { "0x1" } else { "0x0" },
                "from": stored.tx.signer(),
                "to": stored.tx.to(),
                "gasUsed": U256::from(meta.gas_used),
                "effectiveGasPrice": U256::from(meta.rpc_gas_price(&stored.tx)),
            }))
        },
    )?;
    module.register_blocking_method(
        "zks_getPrivatePaymentAccount",
        move |params, _, _| -> Result<Value, ErrorObjectOwned> {
            let (address, height): (Address, Option<alloy::primitives::U64>) = params.parse()?;
            let (height, hash) =
                snapshot(&storage, genesis, height.map(|h| h.to())).map_err(rpc_error)?;
            let mut state = storage.state_view_at(height).map_err(rpc_error)?;
            let mut preimages = state.clone();
            let address_bytes = address.into_array();
            let account = zk_os_api_0_5_6::dev_frame::read_dev_account(
                &mut state,
                &mut preimages,
                &address_bytes,
            )
            .map_err(|_| rpc_error("invalid account preimage"))?;
            let key = zk_os_api_0_5_6::dev_frame::dev_commitment_key(&address_bytes);
            let commitment = state
                .read(B256::from(key.as_u8_array()))
                .filter(|v| *v != B256::ZERO);
            Ok(json!({
                "address": address,
                "nonce": U256::from(account.nonce),
                "rotation": U256::from(account.nonce),
                "balance": account.balance,
                "installedCommitment": commitment,
                "blockNumber": U256::from(height),
                "blockHash": hash,
            }))
        },
    )?;
    Ok(())
}
