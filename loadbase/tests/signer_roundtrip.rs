use ethers::{
    abi::{encode, Token},
    signers::{LocalWallet, Signer},
    types::{
        transaction::eip2718::TypedTransaction, Address, Eip1559TransactionRequest,
        TransactionRequest,
    },
    utils::rlp::Rlp,
};

#[tokio::test]
async fn local_wallet_signed_transactions_recover_after_wire_encoding() {
    let mut scalar = [0; 32];
    scalar[31] = 1;
    let wallet = LocalWallet::from_bytes(&scalar)
        .unwrap()
        .with_chain_id(5757u64);
    let expected: Address = "0x7e5f4552091a69125d5dfcb7b8c2659029395bdf"
        .parse()
        .unwrap();
    let recipient = Address::from_low_u64_be(2);
    let transfer: TypedTransaction = TransactionRequest::new()
        .to(recipient)
        .value(1)
        .gas(21000)
        .gas_price(2)
        .nonce(0)
        .chain_id(5757)
        .into();
    let mut calldata = vec![0xa9, 0x05, 0x9c, 0xbb];
    calldata.extend(encode(&[
        Token::Address(expected),
        Token::Uint(1u64.into()),
    ]));
    let token_call: TypedTransaction = Eip1559TransactionRequest::new()
        .to(recipient)
        .data(calldata)
        .gas(65000)
        .max_fee_per_gas(3)
        .max_priority_fee_per_gas(1)
        .nonce(1)
        .chain_id(5757)
        .into();

    for tx in [transfer, token_call] {
        let signature = wallet.sign_transaction(&tx).await.unwrap();
        let wire = tx.rlp_signed(&signature);
        let (decoded, signature) = TypedTransaction::decode_signed(&Rlp::new(&wire)).unwrap();
        assert_eq!(decoded.sighash(), tx.sighash());
        assert_eq!(signature.recover(decoded.sighash()).unwrap(), expected);
    }
}
