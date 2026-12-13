use alloy::eips::BlockId;
use alloy::primitives::{Address, B256, U256, b256, keccak256};
use alloy::providers::{Provider, ProviderBuilder};
use alloy::sol_types::SolEvent;
use anyhow::{Context, Result, ensure};
use blake2::{Blake2s256, Digest};
use serde::Deserialize;
use std::{fs, path::Path};
use zksync_os_contract_interface::{IL1GenesisUpgrade::GenesisUpgrade, ZkChain};
use zksync_os_genesis::{FileGenesisInputSource, GenesisState, build_genesis};
use zksync_os_server::config::DirectGkrWorkerConfig;
use zksync_os_types::{
    L1UpgradeEnvelope, ProtocolSemanticVersion, SystemTxEnvelope, ZkTransaction,
};

alloy::sol! {
    #[sol(rpc)]
    interface Diamond {
        function getChainId() external view returns (uint256);
        function getL2SystemContractsUpgradeTxHash() external view returns (bytes32);
        function getVerifier() external view returns (address);
    }
    #[sol(rpc)]
    interface Adapter {
        function verificationKeyHash() external view returns (bytes32);
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Pointer {
    rpc_port: u16,
    nevm_genesis: B256,
    diamond: Address,
    registration_block_number: u64,
    registration_block_hash: B256,
    registration_transaction: B256,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkerPins {
    core_genesis: B256,
    guest_sha256: B256,
    adapter: Address,
    adapter_code_hash: B256,
    verification_key_hash: B256,
}
pub(super) struct VerifiedWorker {
    pub(super) core_genesis: B256,
    pub(super) diamond: Address,
    pub(super) config: DirectGkrWorkerConfig,
}
pub(super) struct Registered {
    pointer: Pointer,
    pub(super) genesis: GenesisState,
    pub(super) timestamp: u64,
    pub(super) transactions: Vec<ZkTransaction>,
    pub(super) preimages: Vec<(B256, Vec<u8>)>,
    pub(super) previous_batch_hash: B256,
    pub(super) evidence: serde_json::Value,
}

pub(super) async fn load(genesis_file: &Path, pointer: &Path) -> Result<Registered> {
    let p: Pointer = serde_json::from_slice(&fs::read(pointer)?)?;
    ensure!(
        p.rpc_port != 0 && p.diamond != Address::ZERO && p.registration_block_number > 0,
        "incomplete private registration identity"
    );
    let genesis_json = fs::read(genesis_file)?;
    ensure!(
        B256::from_slice(&sha2::Sha256::digest(&genesis_json))
            == b256!("86d0171ffe8de3eefc3e6ac4869a16ec9839f4ad3262606ee587e91de5d15ed2"),
        "registered genesis differs from the released private allocation"
    );
    let version = ProtocolSemanticVersion::new(0, 33, 2);
    let genesis = build_genesis(
        &FileGenesisInputSource::new(genesis_file.into()),
        31337,
        &version,
    )
    .await?;
    let rpc =
        ProviderBuilder::new().connect_http(format!("http://127.0.0.1:{}", p.rpc_port).parse()?);
    ensure!(
        rpc.get_chain_id().await? == 31338
            && rpc
                .get_block_by_number(0.into())
                .await?
                .context("missing NEVM genesis")?
                .header
                .hash
                == p.nevm_genesis,
        "unexpected private NEVM identity"
    );
    let header = rpc
        .get_block_by_number(p.registration_block_number.into())
        .await?
        .context("registration block missing")?
        .header;
    ensure!(
        header.hash == p.registration_block_hash,
        "registration block is not canonical"
    );
    let at = BlockId::hash_canonical(p.registration_block_hash);
    ensure!(
        !rpc.get_code_at(p.diamond).block_id(at).await?.is_empty(),
        "missing registered diamond code"
    );
    ensure!(
        Diamond::new(p.diamond, &rpc)
            .getChainId()
            .block(at)
            .call()
            .await?
            == U256::from(31337),
        "diamond has the wrong edge chain ID"
    );
    let previous_batch_hash = ZkChain::new(p.diamond, &rpc)
        .stored_batch_hash(0, at)
        .await?;
    let receipt = rpc
        .get_transaction_receipt(p.registration_transaction)
        .await?
        .context("missing registration receipt")?;
    ensure!(
        receipt.status()
            && receipt.block_hash == Some(header.hash)
            && receipt.block_number == Some(p.registration_block_number),
        "receipt does not match private registration"
    );
    let mut events = receipt.inner.logs().iter().filter(|log| {
        log.address() == p.diamond && log.topic0() == Some(&GenesisUpgrade::SIGNATURE_HASH)
    });
    let log = events.next().context("missing diamond GenesisUpgrade")?;
    ensure!(
        events.next().is_none() && !log.removed,
        "ambiguous GenesisUpgrade"
    );
    let event = GenesisUpgrade::decode_log(&log.inner)?.data;
    ensure!(
        event._zkChain == p.diamond
            && ProtocolSemanticVersion::try_from(event._protocolVersion)? == version,
        "wrong GenesisUpgrade identity"
    );
    let upgrade = L1UpgradeEnvelope::try_from(event._l2Transaction)?;
    let upgrade_hash = *upgrade.hash();
    ensure!(
        Diamond::new(p.diamond, &rpc)
            .getL2SystemContractsUpgradeTxHash()
            .block(at)
            .call()
            .await?
            == upgrade_hash,
        "registration event differs from the upgrade committed in the diamond"
    );

    let preimages = event
        ._factoryDeps
        .into_iter()
        .map(|data| (B256::from_slice(&Blake2s256::digest(&data)), data.to_vec()))
        .collect();
    let transactions = vec![
        ZkTransaction::from(upgrade),
        ZkTransaction::from(SystemTxEnvelope::set_sl_chain_id(31338, u64::MAX)),
    ];
    ensure!(
        rpc.get_block_by_number(p.registration_block_number.into())
            .await?
            .context("registration block disappeared")?
            .header
            .hash
            == header.hash,
        "registration changed during qualification"
    );
    let evidence = serde_json::json!({"nevm_genesis":p.nevm_genesis, "diamond":p.diamond, "registration_block_number":p.registration_block_number, "registration_block_hash":header.hash, "registration_transaction":p.registration_transaction, "registered_batch0_hash":previous_batch_hash, "upgrade_transaction":upgrade_hash});
    Ok(Registered {
        pointer: p,
        genesis,
        timestamp: header
            .timestamp
            .checked_add(1)
            .context("registration timestamp overflow")?,
        transactions,
        preimages,
        previous_batch_hash,
        evidence,
    })
}

impl Registered {
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn spawn_ordinary_rpc(
        &self,
        config: zksync_os_rpc::RpcConfig,
        listener: tokio::net::TcpListener,
        storage: super::Storage,
        pool: impl zksync_os_mempool::subpools::l2::L2Subpool,
        genesis_file: &Path,
        bridgehub: Address,
        supplier: Address,
        runtime: &reth_tasks::Runtime,
    ) -> Result<()> {
        use alloy::network::EthereumWallet;
        use std::sync::Arc;
        use zksync_os_contract_interface::l1_discovery::L1State;
        use zksync_os_network::version::ReplayProfile;
        use zksync_os_provider::NodeProvider;
        use zksync_os_types::TransactionAcceptanceState;

        let origin = format!("http://127.0.0.1:{}", self.pointer.rpc_port);
        let provider = NodeProvider::new(
            ProviderBuilder::new()
                .wallet(EthereumWallet::default())
                .connect_http(origin.parse()?),
        )
        .await?
        .with_required_finalized_tag();
        let chain = L1State::resolve_diamond_proxy_l1(provider.clone(), bridgehub, 31337).await?;
        ensure!(
            *chain.address() == self.pointer.diamond,
            "wrong settlement diamond"
        );
        let (root, leaves) = storage
            .tree
            .root_info(0)?
            .context("no registered fixture tree")?;
        let profile = zksync_os_server::verified_private_replay_profile(
            storage.tree.as_ref(),
            &self.genesis,
            root,
            leaves,
            &zksync_os_server::config::GenesisConfig {
                chain_id: Some(31337),
                bridgehub_address: Some(bridgehub),
                bytecode_supplier_address: Some(supplier),
                genesis_input_path: Some(genesis_file.into()),
            },
            &chain,
        )
        .await?;
        ensure!(
            profile == ReplayProfile::CanonicalFrames,
            "expected registered canonical frame genesis"
        );
        let (_, accepting) = tokio::sync::watch::channel(TransactionAcceptanceState::Accepting);
        let (_, pending) = tokio::sync::watch::channel(None);
        zksync_os_rpc::spawn(
            config,
            Some(root),
            listener,
            31337,
            bridgehub,
            supplier,
            storage,
            pool,
            Arc::new(FileGenesisInputSource::new(genesis_file.into())),
            accepting,
            pending,
            None,
            provider.erased(),
            None,
            runtime,
            std::future::ready(()),
        )
        .await
    }

    pub(super) async fn verify_worker(
        &self,
        pins_path: &Path,
        image: &Path,
    ) -> Result<VerifiedWorker> {
        let pins: WorkerPins = serde_json::from_slice(&fs::read(pins_path)?)?;
        ensure!(
            pins.core_genesis
                == b256!("28a2c2d251f46fac05ade79085cbcb2ae4ec67ea24f1f1c7b40a348c00521194"),
            "unexpected private Core genesis"
        );
        ensure!(
            self.pointer.nevm_genesis
                == b256!("c72aa9132cd9a3790b22c29d0427d8815b952b79b0bc6cc5b1b63907907a354e"),
            "unexpected private NEVM genesis"
        );
        ensure!(
            pins.guest_sha256
                == b256!("cbae84f5e989a000f9c8bd0242a1aae0c3b490f0b3e0fe7d9e1a5ef29fb18a52")
                && pins.guest_sha256 == B256::from_slice(&sha2::Sha256::digest(fs::read(image)?)),
            "guest image differs from the private release"
        );
        let p = &self.pointer;
        let rpc = ProviderBuilder::new()
            .connect_http(format!("http://127.0.0.1:{}", p.rpc_port).parse()?);
        let at = BlockId::hash_canonical(p.registration_block_hash);
        ensure!(
            Diamond::new(p.diamond, &rpc)
                .getVerifier()
                .block(at)
                .call()
                .await?
                == pins.adapter,
            "diamond verifier differs from release"
        );
        let code = rpc.get_code_at(pins.adapter).block_id(at).await?;
        ensure!(
            !code.is_empty() && keccak256(code) == pins.adapter_code_hash,
            "adapter runtime differs from release"
        );
        ensure!(
            Adapter::new(pins.adapter, &rpc)
                .verificationKeyHash()
                .block(at)
                .call()
                .await?
                == pins.verification_key_hash,
            "adapter verifier identity differs from release"
        );
        Ok(VerifiedWorker {
            core_genesis: pins.core_genesis,
            diamond: p.diamond,
            config: DirectGkrWorkerConfig {
                result_directory: Default::default(),
                qualification_sha256: Default::default(),
                recursion_hash: Default::default(),
                job_directory: Default::default(),
                guest_sha256: pins.guest_sha256,
                adapter: pins.adapter,
                adapter_code_hash: pins.adapter_code_hash,
                verification_key_hash: pins.verification_key_hash,
            },
        })
    }
}
