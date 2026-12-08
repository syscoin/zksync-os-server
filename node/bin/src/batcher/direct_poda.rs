use crate::config::DirectPodaRehearsalConfig;
use crate::prover_block::ProverBlock;
use alloy::{hex, primitives::B256};
use anyhow::Context;
use bitcoin_da_client::{BlobFinalityState, RealRpcClient, RpcClient, SyscoinClient};
use secrecy::ExposeSecret;
use serde_json::{Value, json};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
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
) -> anyhow::Result<(PendingBatchInfo, SyscoinPodaBlobs, B256, Vec<u32>)> {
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
                tree_data: Some(
                    block
                        .tree_data
                        .as_ref()
                        .context("direct batch requires per-block tree data")?,
                ),
            })
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    let run = generate_syscoin_poda_batch_run(&native_blocks, read_state, tree)?;
    let (batch, blobs) = run.seal_syscoin_poda_batch(
        previous,
        batch_number,
        first.output.header.number..=last.output.header.number,
        &first.record.protocol_version,
        chain_id,
        sl_chain_id,
    )?;
    Ok((batch, blobs, run.batch_public_input_hash, run.prover_input))
}

fn core_hash(value: &str) -> anyhow::Result<B256> {
    value.parse().context("invalid 32-byte Core hash")
}

struct Core {
    rpc: RealRpcClient,
    wallet: SyscoinClient,
    journal: PathBuf,
    genesis: B256,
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
        let journal = tokio::fs::canonicalize(&config.publication_journal)
            .await
            .context("open persistent Core publication journal")?;
        anyhow::ensure!(
            journal == config.publication_journal && journal.is_dir(),
            "Core publication journal must be an existing absolute directory without symlinks"
        );
        Ok(Self {
            rpc,
            wallet,
            journal,
            genesis: config.core_genesis_hash,
        })
    }
}

#[async_trait::async_trait]
trait CorePublication {
    async fn state(&self, id: B256) -> anyhow::Result<BlobFinalityState>;
    async fn submit(&self, id: B256, data: &[u8]) -> anyhow::Result<Option<B256>>;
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

    async fn submit(&self, id: B256, data: &[u8]) -> anyhow::Result<Option<B256>> {
        if !claim_publication(&self.journal, self.genesis, id).await? {
            return Ok(None);
        }
        let hash = self
            .wallet
            .create_blob(data)
            .await
            .map_err(anyhow::Error::from_boxed)?;
        core_hash(&hash).map(Some)
    }
}

// Core can accept a wallet transaction before its blob metadata becomes visible. Fence that
// ambiguous interval across crashes and concurrent publishers before sending any wallet request.
async fn claim_publication(journal: &Path, genesis: B256, id: B256) -> anyhow::Result<bool> {
    let path = journal.join(format!("{}-{}", hex::encode(genesis), hex::encode(id)));
    let claim = match tokio::fs::File::create_new(path).await {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::AlreadyExists => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    claim.sync_all().await?;
    tokio::fs::File::open(journal).await?.sync_all().await?;
    Ok(true)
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
                    if let Some(observed) = core.submit(*id, chunk).await? {
                        anyhow::ensure!(
                            observed == *id,
                            "Core returned a different PoDA version hash"
                        );
                    }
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
        async fn submit(&self, expected_id: B256, data: &[u8]) -> anyhow::Result<Option<B256>> {
            let id = B256::from_slice(&Blake2s256::digest(data));
            assert_eq!(id, expected_id);
            self.submissions.lock().unwrap().push(id);
            Ok(Some(if self.wrong_response { !id } else { id }))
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

    #[tokio::test]
    async fn core_rpc_rehearsal_reuses_the_confirmed_blob_on_restart() {
        use axum::{Json, Router, routing::post};
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let blobs = SyscoinPodaBlobs::from_pubdata(vec![3, 0, 42]).unwrap();
        let chunk = blobs.chunks().next().unwrap().to_vec();
        let id = B256::from_slice(&Blake2s256::digest(&chunk));
        let genesis = B256::repeat_byte(42);
        let sends = Arc::new(AtomicUsize::new(0));
        let count = sends.clone();
        let read = move |Json(request): Json<Value>| {
            let count = count.clone();
            async move {
                let result = match request["method"].as_str().unwrap() {
                    "getblockhash" => {
                        assert_eq!(request["params"], json!([0]));
                        json!(hex::encode(genesis))
                    }
                    "getnevmblobdata" => {
                        assert_eq!(request["params"], json!([hex::encode(id)]));
                        if count.load(Ordering::SeqCst) == 0 {
                            return Json(
                                json!({"id":1,"result":null,"error":{"code":-32602,"message":format!("Could not find blob information for versionhash {}", hex::encode(id))}}),
                            );
                        }
                        json!({"versionhash":hex::encode(id),"height":3,"chainlock":true,"blockhash":hex::encode(!id)})
                    }
                    _ => panic!("unexpected Core method"),
                };
                Json(json!({"id":1,"result":result,"error":null}))
            }
        };
        let count = sends.clone();
        let wallet = move |Json(request): Json<Value>| {
            let count = count.clone();
            let expected = chunk.clone();
            async move {
                assert_eq!(request["method"], "syscoincreatenevmblob");
                assert_eq!(
                    request["params"],
                    json!([hex::encode(expected), false, "blake2s"])
                );
                count.fetch_add(1, Ordering::SeqCst);
                Json(json!({"id":1,"result":{"versionhash":hex::encode(id)},"error":null}))
            }
        };
        let app = Router::new()
            .route("/", post(read))
            .route("/wallet/rehearsal", post(wallet));
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let rpc_url = format!("http://{}", socket.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(socket, app).await.unwrap() });
        let journal = tempfile::tempdir().unwrap();
        let mut config = DirectPodaRehearsalConfig {
            gkr_worker: None,
            rpc_url,
            rpc_user: "test".into(),
            rpc_password: "test".into(),
            wallet_name: "rehearsal".into(),
            publication_journal: journal.path().canonicalize().unwrap(),
            core_genesis_hash: !genesis,
            settlement_chain_id: 31337,
            finality_timeout: Duration::from_secs(3),
            poll_interval: Duration::from_millis(1),
        };
        assert!(publish(&config, id.as_slice(), &blobs).await.is_err());
        assert_eq!(sends.load(Ordering::SeqCst), 0);
        config.core_genesis_hash = genesis;
        for _ in 0..2 {
            publish(&config, id.as_slice(), &blobs).await.unwrap();
        }
        assert_eq!(sends.load(Ordering::SeqCst), 1);
        server.abort();
    }

    #[test]
    fn private_nevm_fixture_is_mined_but_has_no_chainlock() {
        let receipt = json!({
            "versionhash":"65071738435adffa932456421e374c86cb54bcc43268e6e255dec7156fdd93dd",
            "txid":"e370fe06ca6e91389dd54c70512c45882160c04d402515f551b9cf9810d6b696",
            "blockhash":"665b3a3a58394b29219a4941582e768f3d054875c91da62b834a0df861f06989",
            "height":102,"datasize":437,"chainlock":false
        });
        let id = core_hash(receipt["versionhash"].as_str().unwrap()).unwrap();
        assert_eq!(
            receipt_state(&receipt, id).unwrap(),
            BlobFinalityState::Confirmed {
                confirmations: None
            }
        );
    }

    #[tokio::test]
    async fn concurrent_wallet_claim_and_reopened_journal_fence_ambiguous_submissions() {
        let dir = tempfile::tempdir().unwrap();
        let genesis = B256::repeat_byte(1);
        let id = B256::repeat_byte(2);
        let (a, b) = tokio::join!(
            claim_publication(dir.path(), genesis, id),
            claim_publication(dir.path(), genesis, id)
        );
        assert_ne!(a.unwrap(), b.unwrap());
        let reopened = std::fs::canonicalize(dir.path()).unwrap();
        assert!(!claim_publication(&reopened, genesis, id).await.unwrap());
        assert!(claim_publication(&reopened, genesis, !id).await.unwrap());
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
