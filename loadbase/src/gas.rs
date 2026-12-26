use alloy::{
    primitives::{Address, U256},
    providers::{DynProvider, Provider},
    rpc::types::TransactionRequest,
};

pub enum GasMode {
    Fixed(u64),
    EstimateOnce,
}

pub async fn resolve(
    provider: &DynProvider,
    from: Address,
    amount: U256,
    mode: GasMode,
) -> anyhow::Result<u64> {
    match mode {
        GasMode::Fixed(v) => Ok(v),
        GasMode::EstimateOnce => {
            let tx = TransactionRequest::default()
                .from(from)
                .to(from)
                .value(amount);
            Ok(provider.estimate_gas(tx).await?)
        }
    }
}
