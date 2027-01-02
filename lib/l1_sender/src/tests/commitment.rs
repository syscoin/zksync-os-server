use super::*;
use crate::commands::execute::ExecuteCommand;
use crate::commands::prove::ProofCommand;
use alloy::primitives::keccak256;
use alloy::sol_types::{SolCall, SolValue};
use zksync_os_batch_types::batcher_model::SnarkProof;
use zksync_os_contract_interface::IExecutor;
use zksync_os_contract_interface::models::v33_chain_config_hash;

fn proof_payload(command: &ProofCommand) -> IExecutor::proofPayloadCall {
    let call =
        IExecutor::proveBatchesSharedBridgeCall::abi_decode(&command.solidity_call(&Address::ZERO))
            .unwrap();
    assert_eq!(call._proofData[0], 1);
    IExecutor::proofPayloadCall::abi_decode_raw(&call._proofData[1..]).unwrap()
}

#[test]
fn direct_proof_and_execute_open_the_same_full_guest_statement() {
    let mut input = commit_command(2).input;
    input.batch.chain_address = Address::with_last_byte(1);
    let previous = B256::repeat_byte(0x42);
    input.batch.previous_stored_batch_info.state_commitment = previous;
    input.batch.batch_info.new_state_commitment = B256::repeat_byte(0xab);
    let chain_config = v33_chain_config_hash(input.batch.batch_info.chain_id);
    let statement = input
        .batch
        .batch_info
        .guest_public_input(previous, chain_config);
    let command = ProofCommand::direct(input.with_data(FriProof::DirectGkrReceipt {
        chain_config,
        statement,
    }))
    .unwrap();
    let proof = proof_payload(&command);
    assert!(proof.proof.is_empty());
    assert_eq!(proof.old.batchHash, previous);
    assert_eq!(proof.newInfo[0].commitment, statement);

    let execute = ExecuteCommand::new(command.into(), vec![Default::default()], vec![vec![]]);
    let call = IExecutor::executeBatchesSharedBridgeCall::abi_decode(
        &execute.solidity_call(&Address::ZERO),
    )
    .unwrap();
    assert_eq!(call._executeData[0], 2);
    let (payload,) =
        <(IExecutor::DecodedExecuteData,)>::abi_decode_params(&call._executeData[1..]).unwrap();
    assert_eq!(
        payload.batchesData[0].abi_encode(),
        proof.newInfo[0].abi_encode()
    );
}

#[test]
fn direct_receipt_must_match_local_config_and_parent() {
    for wrong_config in [true, false] {
        let mut input = commit_command(2).input;
        input.batch.chain_address = Address::with_last_byte(1);
        let config = v33_chain_config_hash(input.batch.batch_info.chain_id);
        let previous = input.batch.previous_stored_batch_info.state_commitment;
        let (chain_config, parent) = if wrong_config {
            (!config, previous)
        } else {
            (config, !previous)
        };
        // An internally consistent receipt for another execution must not reach L1.
        let statement = input
            .batch
            .batch_info
            .guest_public_input(parent, chain_config);
        let result = ProofCommand::direct(input.with_data(FriProof::DirectGkrReceipt {
            chain_config,
            statement,
        }));
        assert!(result.is_err());
    }
}

#[test]
fn v33_proof_fold_shifts_only_after_combining_full_commitments() {
    for count in [1, 3] {
        let mut inputs: Vec<SignedBatchEnvelope<FriProof>> = Vec::new();
        let mut statements = Vec::new();
        for number in 1..=count {
            let mut input = commit_command(number).input;
            if let Some(previous) = inputs.last() {
                input.batch.previous_stored_batch_info = previous.batch.stored_batch_info();
            }
            input.batch.batch_info.new_state_commitment = B256::with_last_byte(number as u8);
            statements.push(input.batch.batch_info.guest_public_input(
                input.batch.previous_stored_batch_info.state_commitment,
                v33_chain_config_hash(input.batch.batch_info.chain_id),
            ));
            inputs.push(input);
        }
        let payload = proof_payload(&ProofCommand::new(inputs, SnarkProof::Fake));
        let folded = if count == 1 {
            statements[0]
        } else {
            keccak256(statements.abi_encode_packed())
        };
        assert_eq!(payload.proof[3], U256::from_be_bytes(folded.0) >> 32);
    }
}
