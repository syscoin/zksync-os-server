use crate::config::DirectPodaRehearsalConfig;
use crate::prover_block::ProverBlock;
use alloy::{hex, primitives::B256};
use anyhow::Context;
use bitcoin_da_client::{BlobFinalityState, RealRpcClient, RpcClient, SyscoinClient};
use secrecy::ExposeSecret;
use serde_json::{Value, json};
use std::time::Duration;
use zksync_os_batch_types::{PendingBatchInfo, SyscoinPodaBlobs};
use zksync_os_contract_interface::models::StoredBatchInfo;
use zksync_os_merkle_tree::{MerkleTree, RocksDBWrapper};
use zksync_os_native_pig::{NativeBatchBlock, generate_syscoin_poda_batch_run};
use zksync_os_storage_api::ReadStateHistory;

pub(super) fn seal(
    blocks: &[ProverBlock],
    previous: &StoredBatchInfo,
    batch_number: u64,
    chain_id: u64,
    sl_chain_id: u64,
    read_state: &impl ReadStateHistory,
    tree: MerkleTree<RocksDBWrapper>,
) -> anyhow::Result<(PendingBatchInfo, SyscoinPodaBlobs)> {
    let first = blocks.first().context("empty direct batch")?;
    let last = blocks.last().context("empty direct batch")?;
    let native_blocks = blocks
        .iter()
        .map(|block| {
            anyhow::ensure!(
                block.record.block_context.block_number == block.output.header.number,
                "block output height differs from replay record"
            );
            Ok(NativeBatchBlock {
                replay_record: &block.record,
                tree_data: block
                    .tree_data
                    .as_ref()
                    .context("direct batch requires per-block tree data")?,
            })
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    let run = generate_syscoin_poda_batch_run(&native_blocks, read_state, tree)?;
    run.seal_syscoin_poda_batch(
        previous,
        batch_number,
        first.output.header.number..=last.output.header.number,
        &first.record.protocol_version,
        chain_id,
        sl_chain_id,
    )
}

fn core_hash(value: &str) -> anyhow::Result<B256> {
    value.parse().context("invalid 32-byte Core hash")
}

struct Core {
    rpc: RealRpcClient,
    wallet: SyscoinClient,
}

impl Core {
    async fn connect(config: &DirectPodaRehearsalConfig) -> anyhow::Result<Self> {
        anyhow::ensure!(
            !config.wallet_name.trim().is_empty(),
            "a dedicated Core wallet is required"
        );
        anyhow::ensure!(
            !config.poll_interval.is_zero() && config.poll_interval <= config.finality_timeout,
            "invalid Core finality polling interval or timeout"
        );
        let user = config.rpc_user.expose_secret();
        let password = config.rpc_password.expose_secret();
        let timeout = Some(Duration::from_secs(30));
        let rpc = RealRpcClient::new(
            &config.rpc_url,
            user,
            password,
            timeout,
            &config.wallet_name,
        )
        .map_err(anyhow::Error::from_boxed)?;
        let genesis = rpc
            .call("getblockhash", &[json!(0)])
            .await
            .map_err(anyhow::Error::from_boxed)?;
        anyhow::ensure!(
            core_hash(genesis.as_str().context("missing Core genesis")?)?
                == config.core_genesis_hash,
            "unexpected Core genesis"
        );
        // This path only uses the Core wallet and metadata RPC. Archive availability cannot
        // establish local ChainLock finality.
        let wallet = SyscoinClient::new(
            &config.rpc_url,
            user,
            password,
            "",
            timeout,
            &config.wallet_name,
        )
        .map_err(anyhow::Error::from_boxed)?;
        Ok(Self { rpc, wallet })
    }
}

#[async_trait::async_trait]
trait CorePublication {
    async fn state(&self, id: B256) -> anyhow::Result<BlobFinalityState>;
    async fn submit(&self, data: &[u8]) -> anyhow::Result<B256>;
}

#[async_trait::async_trait]
impl CorePublication for Core {
    async fn state(&self, id: B256) -> anyhow::Result<BlobFinalityState> {
        let id_hex = hex::encode(id);
        let response = match self.rpc.call("getnevmblobdata", &[json!(id_hex)]).await {
            Ok(response) => response,
            Err(error)
                if error.to_string().contains(&format!(
                    "Could not find blob information for versionhash {id_hex}"
                )) =>
            {
                return Ok(BlobFinalityState::Missing);
            }
            Err(error) => return Err(anyhow::Error::from_boxed(error)),
        };
        receipt_state(&response, id)
    }

    async fn submit(&self, data: &[u8]) -> anyhow::Result<B256> {
        let hash = self
            .wallet
            .create_blob(data)
            .await
            .map_err(anyhow::Error::from_boxed)?;
        core_hash(&hash)
    }
}

fn receipt_state(receipt: &Value, id: B256) -> anyhow::Result<BlobFinalityState> {
    // Core accepts both txids and data IDs at this endpoint.
    let observed = core_hash(
        receipt["versionhash"]
            .as_str()
            .context("missing Core blob versionhash")?,
    )?;
    anyhow::ensure!(observed == id, "Core receipt identifies a different blob");
    if receipt["chainlock"].as_bool() == Some(true) {
        anyhow::ensure!(
            receipt["height"].as_u64().is_some()
                && receipt["blockhash"]
                    .as_str()
                    .is_some_and(|s| core_hash(s).is_ok_and(|hash| hash != B256::ZERO)),
            "ChainLocked Core receipt lacks a mined block"
        );
        Ok(BlobFinalityState::Finalized)
    } else if receipt["height"].as_u64().is_some() {
        Ok(BlobFinalityState::Confirmed {
            confirmations: None,
        })
    } else {
        Ok(BlobFinalityState::Unconfirmed)
    }
}

pub(super) async fn publish(
    config: &DirectPodaRehearsalConfig,
    opening: &[u8],
    blobs: &SyscoinPodaBlobs,
) -> anyhow::Result<()> {
    let core = Core::connect(config).await?;
    tokio::time::timeout(
        config.finality_timeout,
        publish_and_wait(&core, opening, blobs, config.poll_interval),
    )
    .await
    .context("timed out waiting for ChainLocked Core PoDA")?
}

async fn publish_and_wait(
    core: &impl CorePublication,
    opening: &[u8],
    blobs: &SyscoinPodaBlobs,
    interval: Duration,
) -> anyhow::Result<()> {
    use blake2::{Blake2s256, Digest};
    let ids = blobs
        .chunks()
        .map(|chunk| B256::from_slice(&Blake2s256::digest(chunk)))
        .collect::<Vec<_>>();
    anyhow::ensure!(
        opening.len() == ids.len() * 32
            && opening
                .chunks_exact(32)
                .zip(&ids)
                .all(|(chunk, id)| chunk == id.as_slice()),
        "ordered PoDA IDs differ from the guest opening"
    );
    let mut submitted = vec![false; ids.len()];
    loop {
        let mut all_final = true;
        for ((id, chunk), submitted) in ids.iter().zip(blobs.chunks()).zip(&mut submitted) {
            match core.state(*id).await? {
                BlobFinalityState::Finalized => continue,
                BlobFinalityState::Missing if !*submitted => {
                    anyhow::ensure!(
                        core.submit(chunk).await? == *id,
                        "Core returned a different PoDA version hash"
                    );
                    *submitted = true;
                }
                _ => {}
            }
            all_final = false;
        }
        if all_final {
            return Ok(());
        }
        tokio::time::sleep(interval).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use blake2::{Blake2s256, Digest};
    use std::{collections::VecDeque, sync::Mutex};

    struct FakeCore {
        observations: Mutex<VecDeque<(B256, BlobFinalityState)>>,
        submissions: Mutex<Vec<B256>>,
        wrong_response: bool,
    }

    #[async_trait::async_trait]
    impl CorePublication for FakeCore {
        async fn state(&self, id: B256) -> anyhow::Result<BlobFinalityState> {
            let (expected, state) = self
                .observations
                .lock()
                .unwrap()
                .pop_front()
                .expect("unexpected extra Core lookup");
            assert_eq!(id, expected);
            Ok(state)
        }
        async fn submit(&self, data: &[u8]) -> anyhow::Result<B256> {
            let id = B256::from_slice(&Blake2s256::digest(data));
            self.submissions.lock().unwrap().push(id);
            Ok(if self.wrong_response { !id } else { id })
        }
    }

    fn two_chunks() -> (SyscoinPodaBlobs, [B256; 2], Vec<u8>) {
        let mut data = vec![0x63; 2 * 1024 * 1024];
        data[..2].copy_from_slice(&[3, 0]);
        let blobs = SyscoinPodaBlobs::from_pubdata(data).unwrap();
        let ids: [B256; 2] = blobs
            .chunks()
            .map(|chunk| B256::from_slice(&Blake2s256::digest(chunk)))
            .collect::<Vec<_>>()
            .try_into()
            .unwrap();
        let opening = [ids[0].0, ids[1].0].concat();
        (blobs, ids, opening)
    }

    #[tokio::test]
    async fn resumes_in_order_and_waits_for_both_chainlocks() {
        use BlobFinalityState::{Finalized, Missing, Unconfirmed};
        let (blobs, [first, second], opening) = two_chunks();
        let core = FakeCore {
            observations: Mutex::new(
                [
                    (first, Unconfirmed),
                    (second, Missing),
                    (first, Finalized),
                    (second, Missing),
                    (first, Finalized),
                    (second, Finalized),
                ]
                .into(),
            ),
            submissions: Mutex::default(),
            wrong_response: false,
        };
        publish_and_wait(&core, &opening, &blobs, Duration::ZERO)
            .await
            .unwrap();
        assert_eq!(*core.submissions.lock().unwrap(), vec![second]);
        assert!(core.observations.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn rejects_reordered_opening_before_wallet_use_and_wrong_wallet_receipt() {
        let (blobs, [first, second], opening) = two_chunks();
        let core = FakeCore {
            observations: Mutex::new([(first, BlobFinalityState::Missing)].into()),
            submissions: Mutex::default(),
            wrong_response: true,
        };
        assert!(
            publish_and_wait(&core, &[second.0, first.0].concat(), &blobs, Duration::ZERO)
                .await
                .is_err()
        );
        assert!(core.submissions.lock().unwrap().is_empty());
        assert!(
            publish_and_wait(&core, &opening, &blobs, Duration::ZERO)
                .await
                .is_err()
        );
        assert_eq!(*core.submissions.lock().unwrap(), vec![first]);
    }

    #[test]
    fn chainlock_receipt_must_name_the_expected_id_and_mined_block() {
        let id = B256::repeat_byte(7);
        let mut receipt = json!({"versionhash":hex::encode(id),"height":18,"blockhash":hex::encode(!id),"chainlock":true});
        assert_eq!(
            receipt_state(&receipt, id).unwrap(),
            BlobFinalityState::Finalized
        );
        assert!(receipt_state(&receipt, !id).is_err());
        receipt["blockhash"] = Value::Null;
        assert!(receipt_state(&receipt, id).is_err());
        receipt["chainlock"] = json!(false);
        assert!(!receipt_state(&receipt, id).unwrap().is_final());
    }
}
