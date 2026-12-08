use alloy::eips::Decodable2718;
use std::sync::{Arc, OnceLock};
use zksync_os_interface::traits::{EncodedTx, NextTxResponse, TxSource};
use zksync_os_types::{L2Transaction, TransactionData, ZkEnvelope};

pub(crate) fn convert_tx_to_abi(encoded_tx: EncodedTx) -> Result<EncodedTx, &'static str> {
    match encoded_tx {
        EncodedTx::Abi(b) => Ok(EncodedTx::Abi(b)),
        EncodedTx::Rlp(rlp_bytes, signer) => {
            let envelope = ZkEnvelope::decode_2718(&mut rlp_bytes.as_slice())
                .map_err(|_| "invalid historical EIP-2718 transaction")?;
            let ZkEnvelope::L2(l2_envelope) = envelope else {
                return Err("historical RLP adapter accepts only L2 transactions");
            };
            let tx = L2Transaction::new_unchecked(l2_envelope, signer);
            Ok(EncodedTx::Abi(TransactionData::try_from(tx)?.abi_encode()))
        }
    }
}

/// Adapter for pre-0.1.0 ZKsync OS versions that expect all transactions to be ABI-encoded.
#[derive(Debug)]
pub struct AbiTxSource<T> {
    inner: T,
    conversion_error: Arc<OnceLock<&'static str>>,
}

impl<T> AbiTxSource<T> {
    pub fn new(inner: T) -> Self {
        Self {
            inner,
            conversion_error: Arc::default(),
        }
    }

    /// The legacy VM can only signal block seal. Check this handle before using its output.
    pub fn conversion_error(&self) -> Arc<OnceLock<&'static str>> {
        self.conversion_error.clone()
    }
}

impl<T: TxSource> TxSource for AbiTxSource<T> {
    fn get_next_tx(&mut self) -> NextTxResponse {
        let r = self.inner.get_next_tx();
        match r {
            NextTxResponse::SealBlock => NextTxResponse::SealBlock,
            NextTxResponse::Tx(tx) => match convert_tx_to_abi(tx) {
                Ok(tx) => NextTxResponse::Tx(tx),
                Err(error) => {
                    // The legacy source cannot return errors. Its caller discards the block.
                    let _ = self.conversion_error.set(error);
                    NextTxResponse::SealBlock
                }
            },
        }
    }
}

/// Keep the guest's original attempt indices across both rejected and accepted entries.
/// A type byte identifies a frame only on the RLP path.
pub(super) struct FrameAttempts<T> {
    source: T,
    next_index: usize,
    pub(super) indices: std::rc::Rc<std::cell::RefCell<Vec<usize>>>,
}

impl<T> FrameAttempts<T> {
    pub(super) fn new(source: T) -> Self {
        Self {
            source,
            next_index: 0,
            indices: Default::default(),
        }
    }
}

impl<T: TxSource> TxSource for FrameAttempts<T> {
    fn get_next_tx(&mut self) -> NextTxResponse {
        let response = self.source.get_next_tx();
        if let NextTxResponse::Tx(tx) = &response {
            if matches!(tx, EncodedTx::Rlp(bytes, _) if bytes.first() == Some(&6)) {
                self.indices.borrow_mut().push(self.next_index);
            }
            self.next_index += 1;
        }
        response
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::Address;

    #[test]
    fn historical_vm_rejects_private_payment_without_ecdsa_encoding() {
        let raw = alloy::hex::decode(
            include_str!("../../types/tests/fixtures/private-payment-birth.hex").trim(),
        )
        .unwrap();
        let error = convert_tx_to_abi(EncodedTx::Rlp(raw, Address::ZERO)).unwrap_err();
        assert_eq!(
            error,
            "private payments have no historical ABI representation"
        );
    }
}
