//! Build pending VM context from the canonical header identity used by the sequencer.

use alloy::primitives::{B256, U256};
use zksync_os_storage_api::BlockContext;

/// The replay output fingerprint is not an Ethereum block hash. Only pass the
/// canonical parent header hash accepted by the caller's snapshot reads.
pub(crate) fn build(
    parent: BlockContext,
    header_hash: B256,
    cached: Option<BlockContext>,
    timestamp: u64,
) -> Option<BlockContext> {
    let block_number = parent.block_number.checked_add(1)?;
    let parent_word = U256::from_be_bytes(header_hash.0);
    if let Some(cached) = cached
        && cached.chain_id == parent.chain_id
        && cached.block_number == block_number
        && cached.block_hashes.0[255] == parent_word
    {
        return Some(cached);
    }
    Some(BlockContext {
        block_number,
        block_hashes: parent.block_hashes.push(header_hash),
        timestamp,
        ..parent
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_block_exposes_the_canonical_parent_and_preserves_earlier_history() {
        let mut parent = BlockContext {
            chain_id: 5757,
            block_number: 9,
            ..Default::default()
        };
        parent.block_hashes.0[255] = U256::from(8);
        let canonical = B256::with_last_byte(9);
        let replay_fingerprint = B256::with_last_byte(90);
        let next = build(parent, canonical, None, 999).unwrap();
        assert_eq!(next.block_number, 10);
        assert_eq!(next.block_hashes.0[254], U256::from(8));
        assert_eq!(next.block_hashes.0[255], U256::from_be_bytes(canonical.0));
        assert_ne!(
            next.block_hashes.0[255],
            U256::from_be_bytes(replay_fingerprint.0)
        );
    }

    #[test]
    fn same_height_context_with_old_parent_does_not_survive_reorg() {
        let parent = BlockContext {
            chain_id: 5757,
            block_number: 9,
            ..Default::default()
        };
        let old = build(parent, B256::with_last_byte(1), None, 101).unwrap();
        let head = B256::with_last_byte(2);
        let next = build(parent, head, Some(old), 102).unwrap();
        assert_eq!(next.timestamp, 102);
        assert_eq!(next.block_hashes.0[255], U256::from_be_bytes(head.0));
        let ready = BlockContext {
            timestamp: 104,
            ..next
        };
        assert_eq!(build(parent, head, Some(ready), 105), Some(ready));
        let wrong_chain = BlockContext {
            chain_id: 31337,
            ..ready
        };
        assert_eq!(
            build(parent, head, Some(wrong_chain), 105)
                .unwrap()
                .timestamp,
            105
        );
        let wrong_height = BlockContext {
            block_number: 20,
            ..ready
        };
        assert_eq!(
            build(parent, head, Some(wrong_height), 106)
                .unwrap()
                .timestamp,
            106
        );
    }
}
