use alloy::eips::BlockId;
use alloy::primitives::{Address, B256, U256, b256};
use alloy::providers::{Provider, ProviderBuilder};
use alloy::sol_types::SolEvent;
use anyhow::{Context, Result, ensure};
use blake2::{Blake2s256, Digest};
use serde::Deserialize;
use std::{fs, path::Path};
use zksync_os_contract_interface::{IL1GenesisUpgrade::GenesisUpgrade, ZkChain};
use zksync_os_genesis::{FileGenesisInputSource, GenesisState, build_genesis};
use zksync_os_types::{
    L1UpgradeEnvelope, ProtocolSemanticVersion, SystemTxEnvelope, ZkTransaction,
};

alloy::sol! { #[sol(rpc)] interface Diamond { function getChainId() external view returns (uint256); function getL2SystemContractsUpgradeTxHash() external view returns (bytes32); } }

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

pub(super) struct Registered {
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
