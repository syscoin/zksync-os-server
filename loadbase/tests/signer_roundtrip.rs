use alloy::{
    consensus::{
        transaction::SignerRecoverable, SignableTransaction, TxEip1559, TxEnvelope, TxLegacy,
        TypedTransaction,
    },
    eips::eip2718::{Decodable2718, Encodable2718},
    network::TxSigner,
    primitives::{address, hex, U256},
    signers::{local::PrivateKeySigner, Signer},
    sol_types::SolValue,
};

// Keep the original Ethers output independent of Alloy's encoder and decoder.
const ETHERS_TRANSFER: &[u8] = &hex!("f86180028252089400000000000000000000000000000000000000020180822d1ea0820c84ddadf91cdda11efac10cefd5ede8e725c8d5b3b5c45b7b25c1e599aa7da067f3ba218970525399b8303f5bfb421ee30e6db24bb59ebb7900cf59185efadb");
const ETHERS_TOKEN_CALL: &[u8] = &hex!("02f8a982167d01010382fde894000000000000000000000000000000000000000280b844a9059cbb0000000000000000000000007e5f4552091a69125d5dfcb7b8c2659029395bdf0000000000000000000000000000000000000000000000000000000000000001c001a0fba7088684d67cc18a6566ff629ad76a52041fb75ceace1432d9bfdc756c4e93a0634a9374a78fac3ac54bf735b4662c5f142452b408c1fa8f2b3a5ab75bd42596");

#[tokio::test]
async fn local_wallet_signed_transactions_recover_after_wire_encoding() {
    let mut scalar = [0; 32];
    scalar[31] = 1;
    let wallet = PrivateKeySigner::from_slice(&scalar)
        .unwrap()
        .with_chain_id(Some(5757));
    let expected = address!("7e5f4552091a69125d5dfcb7b8c2659029395bdf");
    let recipient = address!("0000000000000000000000000000000000000002");
    let transfer = TypedTransaction::Legacy(TxLegacy {
        chain_id: Some(5757),
        nonce: 0,
        to: recipient.into(),
        value: U256::ONE,
        gas_limit: 21_000,
        gas_price: 2,
        ..Default::default()
    });
    let mut calldata = vec![0xa9, 0x05, 0x9c, 0xbb];
    calldata.extend((expected, U256::ONE).abi_encode_params());
    let token_call = TypedTransaction::Eip1559(TxEip1559 {
        chain_id: 5757,
        nonce: 1,
        to: recipient.into(),
        input: calldata.into(),
        gas_limit: 65_000,
        max_fee_per_gas: 3,
        max_priority_fee_per_gas: 1,
        ..Default::default()
    });

    for (mut tx, expected_wire) in [(transfer, ETHERS_TRANSFER), (token_call, ETHERS_TOKEN_CALL)] {
        let sighash = tx.signature_hash();
        let signature = wallet.sign_transaction(&mut tx).await.unwrap();
        let wire = tx.into_envelope(signature).encoded_2718();
        assert_eq!(wire.as_slice(), expected_wire);
        let decoded = TxEnvelope::decode_2718_exact(&wire).unwrap();
        assert_eq!(decoded.signature_hash(), sighash);
        assert_eq!(decoded.recover_signer().unwrap(), expected);
    }
}
