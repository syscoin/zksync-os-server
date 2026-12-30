// SYSCOIN: bound proof construction before blocking-worker or tree admission.
use crate::zks_impl::{ZksError, ZksResult};
use alloy::primitives::{Address, B256};
use ruint::aliases::B160;
use std::{collections::HashMap, sync::Arc};
use tokio::sync::Semaphore;
use zk_ee::common_structs::derive_flat_storage_key;
use zksync_os_merkle_tree_api::flat::StorageSlotProof;
use zksync_os_rpc_api::types::AddressScopedKey;

// Count repeated keys too: each retained response entry owns up to two paths.
// At the maximum 64 tree levels, expanded sibling vectors are at most 1 MiB
// per request. Transport serialization is bounded separately by the RPC server.
pub(crate) const MAX_STORAGE_PROOF_KEYS: usize = 256;
const MAX_CONCURRENT_STORAGE_PROOFS: usize = 2;

fn check_key_count(count: usize) -> ZksResult<()> {
    if count > MAX_STORAGE_PROOF_KEYS {
        return Err(ZksError::ProofKeysLimit {
            requested: count,
            limit: MAX_STORAGE_PROOF_KEYS,
        });
    }
    Ok(())
}

#[derive(Clone)]
pub(crate) struct StorageProofLimiter {
    slots: Arc<Semaphore>,
}

impl Default for StorageProofLimiter {
    fn default() -> Self {
        Self {
            slots: Arc::new(Semaphore::new(MAX_CONCURRENT_STORAGE_PROOFS)),
        }
    }
}

impl StorageProofLimiter {
    pub(crate) async fn run<T: Send + 'static>(
        &self,
        key_count: usize,
        work: impl FnOnce() -> ZksResult<T> + Send + 'static,
    ) -> ZksResult<T> {
        check_key_count(key_count)?;
        let permit = self
            .slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| ZksError::ProofBusy)?;
        // Admission belongs to the worker until it actually finishes, even if
        // the client disconnects or drops the future awaiting its result.
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            work()
        })
        .await
        .map_err(|error| anyhow::anyhow!("storage proof worker failed: {error}"))?
    }
}

pub(crate) struct StorageProofKeys {
    keys: Vec<B256>,
    positions: Vec<usize>,
}

impl StorageProofKeys {
    pub(crate) fn new(keys: &[B256]) -> ZksResult<Self> {
        check_key_count(keys.len())?;
        let mut unique = Vec::new();
        let mut indices = HashMap::new();
        let positions = keys
            .iter()
            .map(|&key| {
                *indices.entry(key).or_insert_with(|| {
                    let index = unique.len();
                    unique.push(key);
                    index
                })
            })
            .collect();
        Ok(Self {
            keys: unique,
            positions,
        })
    }

    pub(crate) fn flat_keys(&self, address: Address) -> Vec<B256> {
        let address = B160::from_be_bytes(address.into_array());
        self.keys
            .iter()
            .map(|key| B256::new(derive_flat_storage_key(&address, &key.0.into()).as_u8_array()))
            .collect()
    }

    pub(crate) fn expand(
        self,
        proofs: Vec<StorageSlotProof>,
    ) -> ZksResult<Vec<StorageSlotProof<AddressScopedKey>>> {
        if proofs.len() != self.keys.len() {
            return Err(anyhow::anyhow!("storage tree returned an unexpected proof count").into());
        }
        Ok(self
            .positions
            .into_iter()
            .map(|index| StorageSlotProof {
                key: AddressScopedKey(self.keys[index]),
                proof: proofs[index].proof.clone(),
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::result::{RATE_LIMIT_ERROR_CODE, ToRpcResult};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;
    use tokio::sync::oneshot;
    use zksync_os_merkle_tree_api::flat::{
        InnerStorageSlotProof, StorageSlotProofEntry, StorageSlotProofEntryWithKey,
    };

    fn key(value: usize) -> B256 {
        B256::with_last_byte(value as u8)
    }

    fn proof(value: usize) -> StorageSlotProof {
        StorageSlotProof {
            key: key(value),
            proof: InnerStorageSlotProof::Existing(StorageSlotProofEntry {
                index: value as u64,
                value: key(value),
                next_index: value as u64 + 1,
                siblings: vec![key(value + 1); 4],
            }),
        }
    }

    #[tokio::test]
    async fn excessive_total_keys_fail_before_worker_access() {
        let limiter = StorageProofLimiter::default();
        let calls = Arc::new(AtomicUsize::new(0));
        let worker_calls = calls.clone();
        let error = limiter
            .run(MAX_STORAGE_PROOF_KEYS + 1, move || {
                worker_calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
            .await
            .to_rpc_result()
            .unwrap_err();
        assert_eq!(error.code(), -32602);
        assert!(error.message().contains("maximum is 256"));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            limiter.slots.available_permits(),
            MAX_CONCURRENT_STORAGE_PROOFS
        );
    }

    #[tokio::test]
    async fn exact_limit_empty_result_and_worker_error_release_capacity() {
        let limiter = StorageProofLimiter::default();
        assert_eq!(
            limiter
                .run(MAX_STORAGE_PROOF_KEYS, || Ok(256))
                .await
                .unwrap(),
            256
        );
        assert_eq!(limiter.run(0, || Ok(None::<()>)).await.unwrap(), None);
        assert!(
            limiter
                .run(1, || Err::<(), _>(
                    anyhow::anyhow!("backend unavailable").into()
                ))
                .await
                .is_err()
        );
        assert_eq!(
            limiter.slots.available_permits(),
            MAX_CONCURRENT_STORAGE_PROOFS
        );
        assert_eq!(limiter.run(1, || Ok(7)).await.unwrap(), 7);
    }

    async fn start_blocked_worker(
        limiter: StorageProofLimiter,
    ) -> (
        tokio::task::JoinHandle<ZksResult<()>>,
        std::sync::mpsc::Sender<()>,
    ) {
        let (started_tx, started_rx) = oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let task = tokio::spawn(async move {
            limiter
                .run(1, move || {
                    started_tx.send(()).unwrap();
                    release_rx.recv_timeout(Duration::from_secs(10)).unwrap();
                    Ok(())
                })
                .await
        });
        tokio::time::timeout(Duration::from_secs(5), started_rx)
            .await
            .unwrap()
            .unwrap();
        (task, release_tx)
    }

    #[tokio::test]
    async fn clones_reject_busy_work_and_cancelled_awaiter_retains_worker_permit() {
        let limiter = StorageProofLimiter::default();
        let (first, release_first) = start_blocked_worker(limiter.clone()).await;
        let (second, release_second) = start_blocked_worker(limiter.clone()).await;
        let rejected_calls = Arc::new(AtomicUsize::new(0));
        for _ in 0..2 {
            let calls = rejected_calls.clone();
            let error = limiter
                .clone()
                .run(1, move || {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                })
                .await
                .to_rpc_result()
                .unwrap_err();
            assert_eq!(error.code(), RATE_LIMIT_ERROR_CODE);
        }
        first.abort();
        assert!(first.await.unwrap_err().is_cancelled());
        assert_eq!(limiter.slots.available_permits(), 0);
        assert!(matches!(
            limiter.run(1, || Ok(())).await,
            Err(ZksError::ProofBusy)
        ));
        assert_eq!(rejected_calls.load(Ordering::SeqCst), 0);

        release_first.send(()).unwrap();
        let released = tokio::time::timeout(Duration::from_secs(5), limiter.slots.acquire())
            .await
            .unwrap()
            .unwrap();
        drop(released);
        assert_eq!(limiter.run(1, || Ok(9)).await.unwrap(), 9);
        release_second.send(()).unwrap();
        second.await.unwrap().unwrap();
        assert_eq!(
            limiter.slots.available_permits(),
            MAX_CONCURRENT_STORAGE_PROOFS
        );
    }

    #[test]
    fn mixed_duplicates_preserve_original_order_and_proof_contents() {
        let keys = [key(3), key(1), key(3), key(2), key(1)];
        let planned = StorageProofKeys::new(&keys).unwrap();
        assert_eq!(planned.keys, vec![key(3), key(1), key(2)]);
        let flat = planned.flat_keys(Address::ZERO);
        assert_eq!(flat.len(), 3);
        assert_ne!(flat[0], flat[1]);
        let expanded = planned.expand(vec![proof(3), proof(1), proof(2)]).unwrap();
        let expected: Vec<_> = [3, 1, 3, 2, 1]
            .into_iter()
            .map(|value| StorageSlotProof {
                key: AddressScopedKey(key(value)),
                proof: proof(value).proof,
            })
            .collect();
        assert_eq!(
            serde_json::to_value(expanded).unwrap(),
            serde_json::to_value(expected).unwrap()
        );
    }

    #[test]
    fn duplicate_limit_applies_before_dedup_and_bounds_expanded_paths() {
        let keys = vec![key(1); MAX_STORAGE_PROOF_KEYS];
        let planned = StorageProofKeys::new(&keys).unwrap();
        assert_eq!(planned.flat_keys(Address::ZERO).len(), 1);
        let neighbor = StorageSlotProofEntryWithKey {
            inner: StorageSlotProofEntry {
                index: 1,
                value: key(1),
                next_index: 2,
                siblings: vec![key(2); usize::from(zksync_os_merkle_tree_api::MAX_TREE_DEPTH)],
            },
            leaf_key: key(1),
        };
        let expanded = planned
            .expand(vec![StorageSlotProof {
                key: key(1),
                proof: InnerStorageSlotProof::NonExisting {
                    left_neighbor: neighbor.clone(),
                    right_neighbor: neighbor,
                },
            }])
            .unwrap();
        assert_eq!(expanded.len(), MAX_STORAGE_PROOF_KEYS);
        let path_bytes: usize = expanded
            .iter()
            .map(|entry| match &entry.proof {
                InnerStorageSlotProof::NonExisting {
                    left_neighbor,
                    right_neighbor,
                } => {
                    (left_neighbor.inner.siblings.len() + right_neighbor.inner.siblings.len()) * 32
                }
                _ => unreachable!(),
            })
            .sum();
        assert_eq!(path_bytes, 1024 * 1024);
        assert!(matches!(
            StorageProofKeys::new(&vec![key(1); MAX_STORAGE_PROOF_KEYS + 1]),
            Err(ZksError::ProofKeysLimit { .. })
        ));
    }

    #[test]
    fn empty_and_maximum_unique_keys_preserve_multiplicity() {
        let empty = StorageProofKeys::new(&[]).unwrap();
        assert!(empty.flat_keys(Address::ZERO).is_empty());
        assert!(empty.expand(vec![]).unwrap().is_empty());
        let keys: Vec<_> = (0..MAX_STORAGE_PROOF_KEYS).map(key).collect();
        let planned = StorageProofKeys::new(&keys).unwrap();
        assert_eq!(
            planned.flat_keys(Address::ZERO).len(),
            MAX_STORAGE_PROOF_KEYS
        );
        let expanded = planned
            .expand((0..MAX_STORAGE_PROOF_KEYS).map(proof).collect())
            .unwrap();
        assert_eq!(
            expanded
                .into_iter()
                .map(|entry| entry.key.0)
                .collect::<Vec<_>>(),
            keys
        );
    }

    #[test]
    fn unexpected_backend_proof_counts_fail_without_indexing_or_truncation() {
        for count in [0, 1, 3] {
            let planned = StorageProofKeys::new(&[key(1), key(2), key(1)]).unwrap();
            assert!(planned.expand((0..count).map(proof).collect()).is_err());
        }
    }
}
