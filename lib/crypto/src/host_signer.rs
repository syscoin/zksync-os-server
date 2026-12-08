use alloy::primitives::{Address, hex};
use alloy::signers::k256::ecdsa::{
    RecoveryId, Signature, signature::Error, signature::hazmat::PrehashSigner,
};
use alloy::signers::local::{LocalSigner, LocalSignerError};
use k256_signing::ecdsa::SigningKey;
use k256_signing::elliptic_curve::{Generate, zeroize::Zeroizing};
use std::{fmt, str::FromStr};

#[derive(Clone)]
pub struct HostSigningKey(SigningKey);

impl HostSigningKey {
    pub fn from_slice(bytes: &[u8]) -> Result<Self, Error> {
        SigningKey::from_slice(bytes)
            .map(Self)
            .map_err(|_| Error::new())
    }

    pub fn random() -> Self {
        Self(SigningKey::generate())
    }

    pub fn address(&self) -> Address {
        let point = self.0.verifying_key().to_sec1_point(false);
        Address::from_raw_public_key(&point.as_bytes()[1..])
    }

    /// The serialized configuration is sensitive. Wipe the intermediate key bytes on drop.
    pub fn to_bytes(&self) -> Zeroizing<[u8; 32]> {
        Zeroizing::new(self.0.to_bytes().into())
    }

    pub fn into_signer(self) -> LocalSigner<Self> {
        let address = self.address();
        LocalSigner::new_with_credential(self, address, None)
    }
}

impl fmt::Debug for HostSigningKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostSigningKey").finish_non_exhaustive()
    }
}

impl FromStr for HostSigningKey {
    type Err = LocalSignerError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let mut bytes = Zeroizing::new([0; 32]);
        hex::decode_to_slice(value, bytes.as_mut_slice())?;
        Ok(Self::from_slice(&bytes[..])?)
    }
}

// Alloy 2's local signer expects the earlier ECDSA types. Only the resulting public
// signature and recovery ID cross that boundary.
impl PrehashSigner<(Signature, RecoveryId)> for HostSigningKey {
    fn sign_prehash(&self, prehash: &[u8]) -> Result<(Signature, RecoveryId), Error> {
        let digest: &[u8; 32] = prehash.try_into().map_err(|_| Error::new())?;
        let (signed, id) = self.0.sign_prehash_recoverable(digest);
        let signature = Signature::from_slice(&signed.to_bytes())?;
        let id = RecoveryId::from_byte(id.to_byte()).ok_or_else(Error::new)?;
        Ok((signature, id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::{B256, b256};
    use alloy::signers::{SignerSync, local::PrivateKeySigner};
    use k256_signing::elliptic_curve::zeroize::ZeroizeOnDrop;

    #[test]
    fn patched_local_signatures_recover_with_the_pinned_ethereum_verifier() {
        fn zeroizes<T: ZeroizeOnDrop>() {}
        zeroizes::<SigningKey>();

        let key = [0x44; 32];
        let old = PrivateKeySigner::from_slice(&key).unwrap();
        let updated = HostSigningKey::from_slice(&key).unwrap().into_signer();
        assert_eq!(updated.address(), old.address());

        let hash = B256::repeat_byte(0x63);
        assert_eq!(
            updated.sign_hash_sync(&hash).unwrap(),
            old.sign_hash_sync(&hash).unwrap()
        );
        for digest in [
            B256::ZERO,
            b256!("fffffffffffffffffffffffffffffffebaaedce6af48a03bbfd25e8cd0364141"),
            B256::repeat_byte(0xff),
        ] {
            let signature = updated.sign_hash_sync(&digest).unwrap();
            assert!(signature.normalize_s().is_none());
            assert_eq!(
                signature.recover_address_from_prehash(&digest).unwrap(),
                old.address()
            );
        }
    }

    #[test]
    fn signer_key_text_preserves_the_existing_credentials_format() {
        let key = HostSigningKey::from_slice(&[1; 32]).unwrap();
        let hex_key = hex::encode(&key.to_bytes()[..]);
        assert_eq!(
            key.address(),
            hex_key.parse::<HostSigningKey>().unwrap().address()
        );
        assert_eq!(
            key.address(),
            format!("0x{hex_key}")
                .parse::<HostSigningKey>()
                .unwrap()
                .address()
        );
        assert!(hex::encode([0; 32]).parse::<HostSigningKey>().is_err());
        assert!(hex::encode([0xff; 32]).parse::<HostSigningKey>().is_err());
        assert!(hex::encode([1; 31]).parse::<HostSigningKey>().is_err());
        assert_eq!(
            HostSigningKey::from_slice(&[1; 31]).unwrap().address(),
            PrivateKeySigner::from_slice(&[1; 31]).unwrap().address()
        );
    }
}
