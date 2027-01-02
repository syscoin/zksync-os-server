use super::*;
use crate::commands::prove::ProofCommand;
use alloy::primitives::keccak256;
use alloy::rpc::types::{FeeHistory, Log};
use zksync_os_contract_interface::models::v33_chain_config_hash;

fn direct_proof(number: u64) -> ProofCommand {
    let mut batch = commit_command(number).input;
    batch.batch.chain_address = Address::with_last_byte(1);
    let chain_config = v33_chain_config_hash(batch.batch.batch_info.chain_id);
    let statement = batch.batch.batch_info.guest_public_input(
        batch.batch.previous_stored_batch_info.state_commitment,
        chain_config,
    );
    ProofCommand::direct(batch.with_data(FriProof::DirectGkrReceipt {
        chain_config,
        statement,
    }))
    .unwrap()
}

async fn restart_sender(a: &Asserter, pipelined: bool, settled: u64) -> L1Sender<ProofCommand> {
    let mut sender = mocked_sender_for(mocked_node_provider(a).await);
    sender.to_address = Address::with_last_byte(3);
    sender.l1_block_number = 9;
    sender.config.pipelining_enabled = pipelined;
    sender
        .config
        .operator_signer
        .register_with_wallet(sender.provider.wallet_mut())
        .await
        .unwrap();
    // The proof was pooled at startup and is still pending on the first poll.
    a.push_success(&U64::ZERO);
    a.push_success(&U64::from(1));
    a.push_failure(ErrorPayload {
        code: METHOD_NOT_FOUND_CODE,
        message: "unsupported".into(),
        data: None,
    });
    for nonce in [0, 1, settled, settled] {
        a.push_success(&U64::from(nonce));
    }
    sender
}

fn push_fresh_submission(a: &Asserter, pipelined: bool, nonce: u64) {
    if !pipelined {
        a.push_success(&U64::from(nonce));
    }
    a.push_success(&FeeHistory {
        base_fee_per_gas: vec![1, 1],
        ..Default::default()
    });
    a.push_failure_msg("simulation unavailable");
    let tx = B256::with_last_byte(55);
    let block = B256::with_last_byte(12);
    let mut mined = receipt(tx, block);
    mined.block_number = Some(12);
    let mut header = canonical_block(block);
    header.inner.number = 12;
    a.push_success(&tx);
    if pipelined {
        a.push_success(&mined);
    }
    a.push_success(&mined);
    a.push_success(&header);
    a.push_success(&U64::from(12));
    a.push_success(&header);
    if !pipelined {
        a.push_success(&U256::from(1));
        a.push_success(&U64::from(nonce + 1));
    }
}

async fn run_proofs(sender: L1Sender<ProofCommand>, count: u64) -> (anyhow::Result<()>, Vec<u64>) {
    let (input, rx) = mpsc::channel(2);
    for n in 1..=count {
        input
            .try_send(L1SenderCommand::SendToL1(direct_proof(n)))
            .unwrap();
    }
    drop(input);
    let (output, mut rx_out) = mpsc::channel(3);
    let (reporter, _state) = ComponentStateReporter::new("proof_restart");
    let result = tokio::time::timeout(
        Duration::from_secs(3),
        sender.run_l1_sender(PeekableReceiver::new(rx), output, reporter),
    )
    .await
    .unwrap();
    let mut numbers = Vec::new();
    while let Some(batch) = rx_out.recv().await {
        numbers.push(batch.batch_number());
    }
    (result, numbers)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Outcome {
    Verified,
    WrongTarget,
    WrongBatch,
    WrongReceipt,
    Disappeared,
    LostFrontier,
    ChangedCommitment,
    ChangedParent,
}

async fn push_previous_proof(a: &Asserter, sender: &L1Sender<ProofCommand>, outcome: Outcome) {
    let operator = sender.operator_address().await.unwrap();
    let command = direct_proof(1);
    let batch = &command.as_ref()[0].batch;
    let block = B256::with_last_byte(10);
    let mut tx = pending_eip1559(
        alloy::consensus::TxEip1559 {
            to: if outcome == Outcome::WrongTarget {
                Address::ZERO
            } else {
                sender.to_address
            }
            .into(),
            input: if outcome == Outcome::WrongBatch {
                direct_proof(2).solidity_call(&operator)
            } else {
                command.solidity_call(&operator)
            },
            ..Default::default()
        },
        operator,
    );
    tx.block_number = Some(10);
    tx.block_hash = Some(block);
    let hash = tx.tx_hash();
    let log = Log {
        inner: alloy::primitives::Log::new_unchecked(
            batch.chain_address,
            vec![
                keccak256(b"BlocksVerification(uint256,uint256)"),
                B256::ZERO,
                B256::with_last_byte(1),
            ],
            Bytes::new(),
        ),
        transaction_hash: Some(hash),
        block_number: Some(10),
        block_hash: Some(block),
        log_index: Some(1),
        ..Default::default()
    };
    a.push_success(&B256::with_last_byte(1));
    a.push_success(&U64::from(10));
    a.push_success(&[&log]);
    a.push_success(&tx);
    if matches!(outcome, Outcome::WrongTarget | Outcome::WrongBatch) {
        return;
    }
    if outcome == Outcome::Disappeared {
        push_absent_probe(a, 1);
        push_absent_probe(a, 1);
        return;
    }
    let mut r = receipt(hash, block);
    r.from = operator;
    r.to = Some(sender.to_address);
    let ReceiptEnvelope::Eip1559(inner) = &mut r.inner else {
        unreachable!()
    };
    inner.receipt.status = (outcome != Outcome::WrongReceipt).into();
    inner.receipt.logs.push(log);
    a.push_success(&r);
    a.push_success(&canonical_block(block));
    a.push_success(&U64::from(11));
    a.push_success(&canonical_block(block));
    if outcome == Outcome::WrongReceipt {
        return;
    }
    let mut tip = canonical_block(B256::with_last_byte(11));
    tip.inner.number = 11;
    a.push_success(&Block::<Transaction> {
        header: tip,
        ..Default::default()
    });
    if outcome == Outcome::LostFrontier {
        a.push_success(&B256::ZERO);
        return;
    }
    a.push_success(&B256::with_last_byte(1));
    let stored = match outcome {
        Outcome::ChangedCommitment => B256::ZERO,
        Outcome::ChangedParent => batch
            .batch_info
            .clone()
            .into_stored(!batch.previous_stored_batch_info.state_commitment)
            .hash(),
        _ => batch.stored_batch_info().hash(),
    };
    a.push_success(&stored);
}

#[tokio::test]
async fn mined_direct_proof_is_forwarded_once_before_sending_the_next_batch() {
    for pipelined in [false, true] {
        let a = Asserter::new();
        let sender = restart_sender(&a, pipelined, 1).await;
        push_previous_proof(&a, &sender, Outcome::Verified).await;
        // Exactly one send response is available, for the second batch.
        push_fresh_submission(&a, pipelined, 1);
        let (result, forwarded) = run_proofs(sender, 2).await;
        result.unwrap();
        assert_eq!(forwarded, [1, 2]);
        assert!(a.read_q().is_empty());
    }
}

#[tokio::test]
async fn dropped_and_reverted_proofs_remain_queued_for_submission() {
    for pipelined in [false, true] {
        for settled in [0, 1] {
            let a = Asserter::new();
            let sender = restart_sender(&a, pipelined, settled).await;
            if settled == 1 {
                a.push_success(&B256::ZERO);
            }
            push_fresh_submission(&a, pipelined, settled);
            let (result, forwarded) = run_proofs(sender, 1).await;
            result.unwrap();
            assert_eq!(forwarded, [1]);
            assert!(a.read_q().is_empty());
        }
    }
}

#[tokio::test]
async fn proof_counter_alone_never_advances_the_queue() {
    for pipelined in [false, true] {
        for outcome in [
            Outcome::WrongTarget,
            Outcome::WrongBatch,
            Outcome::WrongReceipt,
            Outcome::Disappeared,
            Outcome::LostFrontier,
            Outcome::ChangedCommitment,
            Outcome::ChangedParent,
        ] {
            let a = Asserter::new();
            let mut sender = restart_sender(&a, pipelined, 1).await;
            sender.config.transaction_timeout = Duration::from_millis(1);
            push_previous_proof(&a, &sender, outcome).await;
            let (result, forwarded) = run_proofs(sender, 1).await;
            let message = result.unwrap_err().to_string();
            let expected = match outcome {
                Outcome::WrongTarget | Outcome::WrongBatch => "settled proof differs",
                Outcome::WrongReceipt => "missing successful verification receipt",
                Outcome::Disappeared => "restart required for nonce recovery",
                _ => "no longer matches the canonical settlement state",
            };
            assert!(message.contains(expected), "{outcome:?}: {message}");
            assert!(forwarded.is_empty());
            assert!(a.read_q().is_empty());
        }
    }
}
