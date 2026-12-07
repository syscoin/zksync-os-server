use blake2::{Blake2s256, Digest};

const PREFIX_BYTES: usize = 31;
const CHUNK_BYTES: usize = 2 * 1024 * 1024;
const MAX_CHUNKS: usize = 32;

/// The exact preimages of the ordered IDs checked by the NEVM PoDA validator.
#[derive(Debug)]
pub struct SyscoinPodaBlobs(Vec<u8>);

impl SyscoinPodaBlobs {
    pub(super) fn from_pubdata(mut pubdata: Vec<u8>) -> anyhow::Result<Self> {
        anyhow::ensure!(
            pubdata.starts_with(&[3, 0]),
            "Syscoin PoDA requires v3 full pubdata from the batch program"
        );
        let length = pubdata.len();
        anyhow::ensure!(
            length <= CHUNK_BYTES * MAX_CHUNKS - PREFIX_BYTES,
            "Syscoin PoDA pubdata exceeds the 32-blob limit"
        );
        // The length covers the whole batch. Chunk boundaries include the prefix, so the first
        // full chunk carries 31 fewer payload bytes than subsequent ones.
        pubdata.reserve_exact(PREFIX_BYTES);
        pubdata.resize(length + PREFIX_BYTES, 0);
        pubdata.copy_within(..length, PREFIX_BYTES);
        pubdata[..8].copy_from_slice(&(length as u64).to_be_bytes());
        pubdata[8..PREFIX_BYTES].fill(0);
        Ok(Self(pubdata))
    }

    pub fn chunks(&self) -> std::slice::Chunks<'_, u8> {
        self.0.chunks(CHUNK_BYTES)
    }

    pub(super) fn operator_da_input(&self) -> Vec<u8> {
        self.chunks().flat_map(Blake2s256::digest).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::keccak256;

    #[test]
    fn prefix_counts_towards_first_chunk_and_ids_preserve_order() {
        let mut payload = vec![0x63; CHUNK_BYTES - PREFIX_BYTES + 1];
        payload[..2].copy_from_slice(&[3, 0]);
        let blobs = SyscoinPodaBlobs::from_pubdata(payload.clone()).unwrap();
        let mut chunks = blobs.chunks();
        let first = chunks.next().unwrap();
        assert_eq!(first.len(), CHUNK_BYTES);
        assert_eq!(&first[..8], &(payload.len() as u64).to_be_bytes());
        assert_eq!(&first[8..PREFIX_BYTES], &[0; PREFIX_BYTES - 8]);
        assert_eq!(&first[PREFIX_BYTES..], &payload[..payload.len() - 1]);
        assert_eq!(chunks.next(), Some(&[0x63][..]));
        assert_eq!(chunks.next(), None);

        let first_id = Blake2s256::digest(first);
        let last_id = Blake2s256::digest([0x63]);
        let expected = [&first_id[..], &last_id[..]].concat();
        assert_eq!(blobs.operator_da_input(), expected);
        assert_ne!(
            keccak256(expected),
            keccak256([&last_id[..], &first_id[..]].concat())
        );
    }

    #[test]
    fn rejects_incompatible_headers_and_oversize_pubdata() {
        for payload in [vec![], vec![3], vec![2, 0], vec![3, 1]] {
            assert!(SyscoinPodaBlobs::from_pubdata(payload).is_err());
        }
        let mut oversized = vec![0; MAX_CHUNKS * CHUNK_BYTES - PREFIX_BYTES + 1];
        oversized[0] = 3;
        assert!(
            SyscoinPodaBlobs::from_pubdata(oversized)
                .unwrap_err()
                .to_string()
                .contains("32-blob limit")
        );
    }
}
