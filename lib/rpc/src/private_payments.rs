use crate::ReadRpcStorage;
use alloy::eips::Typed2718;
use alloy::primitives::{Address, B256, U256, b256};
use jsonrpsee::{RpcModule, types::ErrorObjectOwned};
use serde_json::{Value, json};
use zksync_os_interface::traits::ReadStorage;

const PROFILE_KEY: B256 = b256!("0180a66fbcaa3faa511a69877c038bc5a705dafcb0dc608c9d5bbc26a10821c9");
const PROFILE_VALUE: B256 =
    b256!("758b3df79f0fdb1b63c5f8c924843ff083a27571457689eea1633e4e2d93f9f3");
pub(crate) fn tx_gas_limit(block_limit: u64) -> u64 {
    block_limit.min(zk_ee::system::metadata::chain_config::DEFAULT_MAX_TX_GAS_LIMIT)
}
fn rpc_error(error: impl std::fmt::Display) -> ErrorObjectOwned {
    ErrorObjectOwned::owned(-32000, error.to_string(), None::<()>)
}
pub(crate) fn checked_genesis(storage: &impl ReadRpcStorage, expected: B256) -> anyhow::Result<()> {
    let (_, tree) = storage
        .tree()
        .prove(0, &[PROFILE_KEY])?
        .ok_or_else(|| anyhow::anyhow!("missing private genesis tree"))?;
    anyhow::ensure!(
        tree.root_hash == expected,
        "private genesis state root mismatch"
    );
    anyhow::ensure!(
        storage.state_view_at(0)?.read(PROFILE_KEY) == Some(PROFILE_VALUE),
        "private genesis marker mismatch"
    );
    Ok(())
}
fn snapshot(
    storage: &impl ReadRpcStorage,
    genesis: B256,
    requested: Option<u64>,
) -> anyhow::Result<(u64, B256)> {
    checked_genesis(storage, genesis)?;
    let height = requested.unwrap_or_else(|| storage.replay_storage().latest_record());
    let ctx = storage
        .replay_storage()
        .get_context(height)
        .ok_or_else(|| anyhow::anyhow!("missing sealed context"))?;
    anyhow::ensure!(
        ctx.chain_id == 31337
            && ctx.execution_version == zksync_os_types::ExecutionVersion::V7 as u32,
        "wrong private block context"
    );
    let block = storage
        .replay_storage()
        .get_canonical_block_hash(height)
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
    program: B256,
    has_capacity: impl Fn() -> bool + Send + Sync + Clone + 'static,
) -> anyhow::Result<()> {
    let s = storage.clone();
    module.register_blocking_method("zks_getPrivatePaymentProfile",move |params,_,_|->Result<Value,ErrorObjectOwned>{
        if !params.parse::<Vec<Value>>()?.is_empty() { return Err(rpc_error("unexpected profile arguments")); }
        let (height,hash)=snapshot(&s,genesis,None).map_err(rpc_error)?;
        let block=s.repository().get_block_by_number(height).map_err(rpc_error)?.ok_or_else(||rpc_error("missing sealed header"))?;
        if block.hash()!=hash { return Err(rpc_error("sealed header hash mismatch")); }
        let fee=U256::from(block.header.base_fee_per_gas.ok_or_else(||rpc_error("missing sealed base fee"))?);
        let ctx=s.replay_storage().get_context(height).ok_or_else(||rpc_error("missing sealed prices"))?;
        Ok(json!({"nativePrice":ctx.native_price,"pubdataPrice":ctx.pubdata_price,"baseFeePerGas":fee,"schema":"ordinary-private-v1","chainId":"0x7a69","genesisStateRoot":genesis,"guestSha256":program,"profileMarker":PROFILE_VALUE,"blockNumber":U256::from(height),"blockHash":hash}))
    })?;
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
                && zk_os_api::helpers::validate_local_call_budget(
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
    module.register_blocking_method("zks_getPrivatePaymentReceipt", move |params, _, _| -> Result<Value, ErrorObjectOwned> {
        let id: B256 = params.one()?;
        let Some(stored) = receipts.repository().get_stored_transaction(id).map_err(rpc_error)? else { return Ok(Value::Null); };
        if stored.receipt.ty()!=6 { return Ok(Value::Null); }
        let meta = stored.meta;
        let (_,hash)=snapshot(&receipts,genesis,Some(meta.block_number)).map_err(rpc_error)?;
        if hash!=meta.block_hash {return Err(rpc_error("receipt is not on the sealed chain")); }
        Ok(json!({"transactionHash":id,"transactionIndex":U256::from(meta.tx_index_in_block),
            "blockHash":hash,"blockNumber":U256::from(meta.block_number),"type":"0x6",
            "status":if stored.receipt.status() {"0x1"}else{"0x0"}, "from":stored.tx.signer(),
            "to":stored.tx.to(),"gasUsed":U256::from(meta.gas_used),"effectiveGasPrice":U256::from(meta.effective_gas_price)}))
    })?;
    module.register_blocking_method("zks_getPrivatePaymentAccount",move |params,_,_|->Result<Value,ErrorObjectOwned>{
        let (address,height):(Address,Option<alloy::primitives::U64>)=params.parse()?;
        let (height,hash)=snapshot(&storage,genesis,height.map(|h|h.to())).map_err(rpc_error)?;
        let mut state=storage.state_view_at(height).map_err(rpc_error)?;
        let mut preimages=state.clone();
        let acct=zk_os_api::dev_frame::read_dev_account(&mut state,&mut preimages,&address.into_array()).map_err(|_|rpc_error("invalid account preimage"))?;
        let commitment=state.read(B256::from(zk_os_api::dev_frame::dev_commitment_key(&address.into_array()).as_u8_array())).filter(|v|*v!=B256::ZERO);
        Ok(json!({"address":address,"nonce":U256::from(acct.nonce),"rotation":U256::from(acct.nonce),"balance":acct.balance,"installedCommitment":commitment,"blockNumber":U256::from(height),"blockHash":hash}))
    })?;
    Ok(())
}
