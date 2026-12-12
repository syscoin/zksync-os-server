use crate::config::GenesisConfig;
use crate::main_node_client::MainNodeClient;
use alloy::primitives::Address;
use anyhow::Context;
use std::sync::Arc;
use zksync_os_genesis::{FileGenesisInputSource, GenesisInput, GenesisInputSource};

/// Returns
/// (bridgehub_address, bytecode_supplier_address, chain_id, genesis_input_source)
pub async fn load_remote_config(
    main_node_client: &MainNodeClient,
    en_local_genesis_config: &GenesisConfig,
) -> anyhow::Result<(Address, Address, u64, Arc<dyn GenesisInputSource>)> {
    let remote_bridgehub_address = main_node_client.bridgehub_contract().await?;
    if let Some(local_bridgehub_address) = en_local_genesis_config.bridgehub_address {
        anyhow::ensure!(
            remote_bridgehub_address == local_bridgehub_address,
            "Bridgehub address mismatch: remote = {remote_bridgehub_address}, local = {local_bridgehub_address}",
        );
    }

    let bytecode_supplier_address = match main_node_client.bytecode_supplier_contract().await {
        Ok(result) => {
            if let Some(local_bytecode_supplier_address) =
                en_local_genesis_config.bytecode_supplier_address
            {
                anyhow::ensure!(
                    result == local_bytecode_supplier_address,
                    "Bytecode Supplier address mismatch: remote = {result}, local = {local_bytecode_supplier_address}",
                );
            }
            result
        }
        // todo: remove when `main_node_rpc_client.get_bytecode_supplier_contract()` is deployed everywhere
        Err(_) => {
            tracing::info!(
                "Cannot read bytecode supplier contract address from the Main Node. This is expected if Main Node runs an older version. Using local config value instead..."
            );
            en_local_genesis_config
                .bytecode_supplier_address
                .context("`genesis_bytecode_supplier_address` config must be provided when running against an older version of Main Node (`main_node_rpc_client.get_bytecode_supplier_contract()` is not available)")?
        }
    };

    let remote_chain_id: u64 = u64::from_be_bytes(
        main_node_client
            .chain_id()
            .await?
            .context("missing chain_id")?
            .to_be_bytes(),
    );
    if let Some(local_chain_id) = en_local_genesis_config.chain_id {
        anyhow::ensure!(
            remote_chain_id == local_chain_id,
            "chain id mismatch: remote = {remote_chain_id}, local = {local_chain_id}",
        );
    }

    let local = match en_local_genesis_config.genesis_input_path.clone() {
        Some(path) => Some(FileGenesisInputSource::new(path).genesis_input().await?),
        None => None,
    };
    let genesis_input_source = pinned_genesis_source(
        Arc::new(MainNodeGenesisInputSource::new(main_node_client.clone())),
        local,
    )
    .await?;

    Ok((
        remote_bridgehub_address,
        bytecode_supplier_address,
        remote_chain_id,
        genesis_input_source,
    ))
}

async fn pinned_genesis_source(
    remote: Arc<dyn GenesisInputSource>,
    local: Option<GenesisInput>,
) -> anyhow::Result<Arc<dyn GenesisInputSource>> {
    let Some(local) = local else {
        return Ok(remote);
    };
    anyhow::ensure!(
        remote.genesis_input().await? == local,
        "Genesis input mismatch between local file and main node"
    );
    // Bootstrap and RPC must see the exact value that passed the pin check.
    Ok(Arc::new(local))
}

#[derive(Debug)]
pub struct MainNodeGenesisInputSource {
    rpc_client: MainNodeClient,
}

impl MainNodeGenesisInputSource {
    pub fn new(rpc_client: MainNodeClient) -> Self {
        Self { rpc_client }
    }
}

#[async_trait::async_trait]
impl GenesisInputSource for MainNodeGenesisInputSource {
    async fn genesis_input(&self) -> anyhow::Result<zksync_os_genesis::GenesisInput> {
        let genesis = self.rpc_client.genesis_input().await?;
        Ok(genesis)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn pinned_genesis_reuses_the_checked_input() {
        let input: GenesisInput = serde_json::from_value(serde_json::json!({
            "initial_contracts": [], "additional_storage": [],
            "genesis_root": alloy::primitives::B256::ZERO,
        }))
        .unwrap();
        let remote: Arc<dyn GenesisInputSource> = Arc::new(input.clone());
        let pinned = pinned_genesis_source(remote.clone(), Some(input.clone()))
            .await
            .unwrap();
        assert!(!Arc::ptr_eq(&pinned, &remote));
        assert_eq!(pinned.genesis_input().await.unwrap(), input);
        let mut different = input;
        different.genesis_root = alloy::primitives::B256::repeat_byte(1);
        assert!(
            pinned_genesis_source(remote.clone(), Some(different))
                .await
                .is_err()
        );
        assert!(Arc::ptr_eq(
            &pinned_genesis_source(remote.clone(), None).await.unwrap(),
            &remote
        ));
    }
}
