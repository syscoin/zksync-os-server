//! Prepare a single-batch ValidatorTimelock call from the guest and stored batch records.
use alloy::primitives::{Address, B256};
use anyhow::{Context, Result, ensure};
use clap::Parser;
use std::{fs, path::PathBuf};
use zksync_os_batch_types::PendingBatchInfo;
use zksync_os_contract_interface::models::StoredBatchInfo;
use zksync_os_l1_sender::commands::prove::direct_gkr_prove_call;

#[derive(Parser)]
struct Args {
    #[arg(long)]
    diamond: Address,
    #[arg(long)]
    chain_id: u64,
    #[arg(long)]
    settlement_chain_id: u64,
    #[arg(long)]
    previous: PathBuf,
    #[arg(long)]
    batch: PathBuf,
    /// Exactly 32 bytes exported from the independently executed batch guest.
    #[arg(long)]
    guest_statement: PathBuf,
}
fn main() -> Result<()> {
    let args = Args::parse();
    let previous: StoredBatchInfo = serde_json::from_slice(&fs::read(args.previous)?)?;
    let batch: PendingBatchInfo = serde_json::from_slice(&fs::read(args.batch)?)?;
    ensure!(
        args.chain_id == batch.chain_id && args.settlement_chain_id == batch.sl_chain_id,
        "batch chain IDs differ from the deployment"
    );
    let digest = fs::read(args.guest_statement)?;
    let statement: [u8; 32] = digest
        .as_slice()
        .try_into()
        .context("expected eight guest registers (32 bytes)")?;
    let config = zksync_os_native_pig::v33_chain_config(args.chain_id)?;
    let data = direct_gkr_prove_call(
        args.diamond,
        &previous,
        &batch,
        B256::from(config.hash()),
        statement.into(),
    )?;
    println!("{data}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::{address, b256, keccak256};
    use zksync_os_contract_interface::models::DACommitmentScheme;

    #[test]
    fn registered_batch_matches_executor_and_guest() {
        let previous: StoredBatchInfo =
            serde_json::from_str(include_str!("fixtures/registered_batch0.json")).unwrap();
        let mut batch: PendingBatchInfo =
            serde_json::from_str(include_str!("fixtures/registered_batch1.json")).unwrap();
        let diamond = address!("2ed813775c8d13b1d0dc1d96acffb28a31511235");
        let config = B256::from(zksync_os_native_pig::v33_chain_config(6565).unwrap().hash());
        let statement = b256!("50cb189c59460505649cd48e1e4ef934a03bbbadd5d0c96794518133cded597f");
        assert_eq!(
            config,
            b256!("4eca17b0ae49ab6102f869e022ce951a4c81c0d1086a7285d3577e693acc0c33")
        );
        // Derived independently with cast from the pinned Era BatchDecoder and Executor ABIs.
        let call = direct_gkr_prove_call(diamond, &previous, &batch, config, statement).unwrap();
        assert_eq!(call.len(), 900);
        assert_eq!(
            keccak256(call),
            b256!("e76d51ba746990c8b2d5a786fd3ecc64fbb2a0288d9ee68cd5f43d5e9ebfdcb3")
        );
        assert_eq!(
            batch.clone().into_stored().hash(),
            b256!("a320eb1117a7315fb57687b2f2405605e0b02a2cab9a0e9acf44bb733f8d8ba8")
        );
        assert!(direct_gkr_prove_call(diamond, &previous, &batch, config, B256::ZERO).is_err());
        assert!(direct_gkr_prove_call(diamond, &previous, &batch, B256::ZERO, statement).is_err());
        batch.batch_number = 2;
        assert!(direct_gkr_prove_call(diamond, &previous, &batch, config, statement).is_err());
        batch.batch_number = 1;
        batch.l2_da_commitment_scheme = DACommitmentScheme::BlobsZKsyncOS;
        assert!(direct_gkr_prove_call(diamond, &previous, &batch, config, statement).is_err());
    }
}
