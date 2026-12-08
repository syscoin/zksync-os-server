use crate::config::DirectPodaRehearsalConfig;
use crate::prover_block::ProverBlock;
use alloy::{hex, primitives::B256};
use anyhow::Context;
use bitcoin_da_client::{BlobFinalityState, RealRpcClient, RpcClient};
use blake2::{Blake2s256, Digest};
use secrecy::ExposeSecret;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io::{ErrorKind, Write};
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
        let journal = tokio::fs::canonicalize(&config.publication_journal)
            .await
            .context("open persistent Core publication journal")?;
        anyhow::ensure!(
            journal == config.publication_journal && journal.is_dir(),
            "Core publication journal must be an existing absolute directory without symlinks"
        );
        Ok(Self {
            rpc,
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
        self.submit_journaled(id, data).await?;
        Ok(Some(id))
    }
}

#[derive(Serialize, Deserialize)]
struct PendingPublication {
    genesis: B256,
    wallet: String,
    id: B256,
    data: String,
}

#[derive(Serialize, Deserialize)]
struct SignedPublication {
    genesis: B256,
    wallet: String,
    id: B256,
    txid: B256,
    hex: String,
}

fn persist(path: &Path, bytes: &[u8], replace: bool) -> anyhow::Result<()> {
    let journal = path.parent().context("publication journal path")?;
    let mut staged = tempfile::NamedTempFile::new_in(journal)?;
    staged.write_all(bytes)?;
    staged.as_file().sync_all()?;
    if replace {
        staged.persist(path)?;
    } else {
        staged.persist_noclobber(path)?;
    }
    std::fs::File::open(journal)?.sync_all()?;
    Ok(())
}

impl Core {
    async fn submit_journaled(&self, id: B256, data: &[u8]) -> anyhow::Result<()> {
        let lease = std::fs::File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(
                self.journal
                    .join(format!("{}-publisher.lock", hex::encode(self.genesis))),
            )?;
        loop {
            match lease.try_lock() {
                Ok(()) => break,
                Err(std::fs::TryLockError::WouldBlock) => {
                    tokio::time::sleep(Duration::from_millis(50)).await
                }
                Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
            }
        }
        // SYSCOIN: A crash between signing and relay must not let a second chunk select the
        // same wallet inputs. Finish the outstanding publication before preparing another.
        let pending_path = self
            .journal
            .join(format!("{}-pending.json", hex::encode(self.genesis)));
        match std::fs::read(&pending_path) {
            Ok(bytes) => {
                let pending: PendingPublication = serde_json::from_slice(&bytes)?;
                self.finish_pending(&pending).await?;
                std::fs::remove_file(&pending_path)?;
                std::fs::File::open(&self.journal)?.sync_all()?;
                if pending.id == id {
                    return Ok(());
                }
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let pending = PendingPublication {
            genesis: self.genesis,
            wallet: self.rpc.wallet_name().to_owned(),
            id,
            data: hex::encode(data),
        };
        persist(&pending_path, &serde_json::to_vec(&pending)?, false)?;
        self.finish_pending(&pending).await?;
        std::fs::remove_file(&pending_path)?;
        std::fs::File::open(&self.journal)?.sync_all()?;
        Ok(())
    }

    async fn finish_pending(&self, pending: &PendingPublication) -> anyhow::Result<()> {
        let data = hex::decode(&pending.data)?;
        let id = B256::from_slice(&Blake2s256::digest(&data));
        anyhow::ensure!(
            pending.genesis == self.genesis
                && pending.wallet == self.rpc.wallet_name()
                && pending.id == id,
            "pending PoDA publication identity mismatch"
        );
        if self.state(id).await? != BlobFinalityState::Missing {
            return Ok(());
        }
        let path = self
            .journal
            .join(format!("{}-{}", hex::encode(self.genesis), hex::encode(id)));
        let signed = loop {
            let legacy = match std::fs::read(&path) {
                Ok(bytes) if bytes.is_empty() => true,
                Ok(bytes) => break serde_json::from_slice::<SignedPublication>(&bytes)?,
                Err(error) if error.kind() == ErrorKind::NotFound => false,
                Err(error) => return Err(error.into()),
            };
            // SYSCOIN: An empty legacy claim cannot identify the paying wallet. Core must
            // recover its signed output; only an unclaimed publication may be newly funded.
            let reply = self
                .rpc
                .call_wallet(
                    "syscoinpreparenevmblob",
                    &[json!(pending.data), json!(legacy)],
                )
                .await
                .map_err(anyhow::Error::from_boxed)?;
            let txid = core_hash(reply["txid"].as_str().context("missing prepared txid")?)?;
            let signed = SignedPublication {
                genesis: self.genesis,
                wallet: self.rpc.wallet_name().to_owned(),
                id: core_hash(
                    reply["versionhash"]
                        .as_str()
                        .context("missing prepared blob id")?,
                )?,
                txid,
                hex: reply["hex"]
                    .as_str()
                    .context("missing signed transaction")?
                    .into(),
            };
            anyhow::ensure!(
                signed.id == id && !hex::decode(&signed.hex)?.is_empty(),
                "invalid prepared PoDA publication"
            );
            match persist(&path, &serde_json::to_vec(&signed)?, legacy) {
                Ok(()) => break signed,
                Err(error)
                    if !legacy
                        && error
                            .downcast_ref::<tempfile::PersistError>()
                            .is_some_and(|e| e.error.kind() == ErrorKind::AlreadyExists) =>
                {
                    continue;
                }
                Err(error) => return Err(error),
            }
        };
        anyhow::ensure!(
            signed.genesis == self.genesis
                && signed.wallet == self.rpc.wallet_name()
                && signed.id == id,
            "signed PoDA journal identity mismatch"
        );
        // SYSCOIN: Core checks the stored txid and the signed output against the exact
        // sidecar before relay. Every retry uses the same signed inputs and fee.
        std::fs::File::open(&self.journal)?.sync_all()?;
        let result = self
            .rpc
            .call_wallet(
                "syscoinrelaynevmblob",
                &[
                    json!(signed.hex),
                    json!(hex::encode(signed.txid)),
                    json!(pending.data),
                ],
            )
            .await
            .map_err(anyhow::Error::from_boxed)?;
        anyhow::ensure!(
            core_hash(result.as_str().context("missing relayed txid")?)? == signed.txid,
            "Core relayed a different transaction"
        );
        Ok(())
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
    loop {
        let mut all_final = true;
        for (id, chunk) in ids.iter().zip(blobs.chunks()) {
            match core.state(*id).await? {
                BlobFinalityState::Finalized => continue,
                BlobFinalityState::Missing => {
                    if let Some(observed) = core.submit(*id, chunk).await? {
                        anyhow::ensure!(
                            observed == *id,
                            "Core returned a different PoDA version hash"
                        );
                    }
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
        assert_eq!(*core.submissions.lock().unwrap(), vec![second, second]);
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
    async fn core_rpc_recovers_after_failed_prepare_and_lost_relay_reply() {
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
                        if count.load(Ordering::SeqCst) < 2 {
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
        let prepares = Arc::new(AtomicUsize::new(0));
        let prepare_count = prepares.clone();
        let count = sends.clone();
        let wallet = move |Json(request): Json<Value>| {
            let count = count.clone();
            let prepares = prepare_count.clone();
            let expected = chunk.clone();
            async move {
                let txid = hex::encode(!id);
                let result = match request["method"].as_str().unwrap() {
                    "syscoinpreparenevmblob" => {
                        assert_eq!(request["params"], json!([hex::encode(expected), false]));
                        if prepares.fetch_add(1, Ordering::SeqCst) == 0 {
                            return Json(
                                json!({"id":1,"result":null,"error":{"code":-13,"message":"wallet locked"}}),
                            );
                        }
                        json!({"txid":txid,"versionhash":hex::encode(id),"hex":"abcd"})
                    }
                    "syscoinrelaynevmblob" => {
                        assert_eq!(
                            request["params"],
                            json!(["abcd", txid, hex::encode(expected)])
                        );
                        if count.fetch_add(1, Ordering::SeqCst) == 0 {
                            return Json(
                                json!({"id":1,"result":null,"error":{"code":-1,"message":"ambiguous relay response"}}),
                            );
                        }
                        json!(txid)
                    }
                    _ => panic!("unexpected Core wallet RPC"),
                };
                Json(json!({"id":1,"result":result,"error":null}))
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
        assert!(publish(&config, id.as_slice(), &blobs).await.is_err());
        assert_eq!(sends.load(Ordering::SeqCst), 0);
        assert!(publish(&config, id.as_slice(), &blobs).await.is_err());
        let (a, b) = tokio::join!(
            publish(&config, id.as_slice(), &blobs),
            publish(&config, id.as_slice(), &blobs)
        );
        a.unwrap();
        b.unwrap();
        assert_eq!(prepares.load(Ordering::SeqCst), 2);
        assert_eq!(sends.load(Ordering::SeqCst), 2);
        server.abort();
    }

    #[tokio::test]
    async fn resumes_outstanding_relay_before_funding_a_different_blob() {
        use axum::{Json, Router, routing::post};
        use std::sync::Arc;

        let events = Arc::new(Mutex::new(Vec::new()));
        let recorded = events.clone();
        let wallet = move |Json(req): Json<Value>| {
            let events = recorded.clone();
            async move {
                let method = req["method"].as_str().unwrap();
                let params = req["params"].as_array().unwrap();
                let prepare = method == "syscoinpreparenevmblob";
                let data = params[if prepare { 0 } else { 2 }].as_str().unwrap();
                let id = B256::from_slice(&Blake2s256::digest(hex::decode(data).unwrap()));
                let txid = hex::encode(!id);
                let mut events = events.lock().unwrap();
                events.push((prepare, data.to_owned()));
                let result = if prepare {
                    assert_eq!(params[1], false);
                    json!({"versionhash":hex::encode(id),"txid":txid,"hex":data})
                } else {
                    assert_eq!(method, "syscoinrelaynevmblob");
                    assert_eq!(params.as_slice(), &[json!(data), json!(txid), json!(data)]);
                    if events.len() == 2 {
                        return Json(
                            json!({"id":1,"result":null,"error":{"code":-1,"message":"lost reply"}}),
                        );
                    }
                    json!(txid)
                };
                Json(json!({"id":1,"result":result,"error":null}))
            }
        };
        let read = |Json(req): Json<Value>| async move {
            let id = req["params"][0].as_str().unwrap();
            Json(
                json!({"id":1,"result":null,"error":{"code":-32602,"message":format!("Could not find blob information for versionhash {id}")}}),
            )
        };
        let app = Router::new()
            .route("/", post(read))
            .route("/wallet/test", post(wallet));
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", socket.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(socket, app).await.unwrap() });
        let dir = tempfile::tempdir().unwrap();
        let core = |name| Core {
            rpc: RealRpcClient::new(&url, "test", "test", Some(Duration::from_secs(3)), name)
                .unwrap(),
            journal: dir.path().to_owned(),
            genesis: B256::repeat_byte(3),
        };
        let first = B256::from_slice(&Blake2s256::digest([1]));
        let second = B256::from_slice(&Blake2s256::digest([2]));
        assert!(core("test").submit(first, &[1]).await.is_err());
        assert!(core("different-wallet").submit(second, &[2]).await.is_err());
        core("test").submit(second, &[2]).await.unwrap();
        assert_eq!(
            *events.lock().unwrap(),
            [
                (true, "01"),
                (false, "01"),
                (false, "01"),
                (true, "02"),
                (false, "02")
            ]
            .map(|(prepare, id)| (prepare, id.to_owned()))
        );
        server.abort();
    }

    #[tokio::test]
    async fn legacy_claim_requires_unique_wallet_history_before_relay() {
        use axum::{Json, Router, routing::post};
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        let genesis = B256::repeat_byte(3);
        let bytes = vec![9];
        let id = B256::from_slice(&Blake2s256::digest(&bytes));
        let txid = !id;
        let attempts = Arc::new(AtomicUsize::new(0));
        let calls = attempts.clone();
        let wallet = move |Json(request): Json<Value>| {
            let calls = calls.clone();
            async move {
                let result = match request["method"].as_str().unwrap() {
                    "syscoinpreparenevmblob" => {
                        assert_eq!(request["params"], json!(["09", true]));
                        if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                            return Json(
                                json!({"id":1,"result":null,"error":{"code":-4,"message":"No matching wallet history"}}),
                            );
                        }
                        json!({"versionhash":hex::encode(id),"txid":hex::encode(txid),"hex":"abcd"})
                    }
                    "syscoinrelaynevmblob" => {
                        assert_eq!(request["params"], json!(["abcd", hex::encode(txid), "09"]));
                        json!(hex::encode(txid))
                    }
                    _ => panic!("unexpected wallet method"),
                };
                Json(json!({"id":1,"result":result,"error":null}))
            }
        };
        let read = move || async move {
            Json(
                json!({"id":1,"result":null,"error":{"code":-32602,"message":format!("Could not find blob information for versionhash {}",hex::encode(id))}}),
            )
        };
        let app = Router::new()
            .route("/", post(read))
            .route("/wallet/test", post(wallet));
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let rpc = RealRpcClient::new(
            &format!("http://{}", socket.local_addr().unwrap()),
            "test",
            "test",
            Some(Duration::from_secs(3)),
            "test",
        )
        .unwrap();
        let server = tokio::spawn(async move { axum::serve(socket, app).await.unwrap() });
        let dir = tempfile::tempdir().unwrap();
        let core = Core {
            rpc,
            journal: dir.path().to_owned(),
            genesis,
        };
        let claim = dir
            .path()
            .join(format!("{}-{}", hex::encode(genesis), hex::encode(id)));
        std::fs::write(&claim, []).unwrap();
        assert!(core.submit(id, &bytes).await.is_err());
        assert!(std::fs::read(&claim).unwrap().is_empty());
        core.submit(id, &bytes).await.unwrap();
        let signed: SignedPublication =
            serde_json::from_slice(&std::fs::read(claim).unwrap()).unwrap();
        assert_eq!(signed.txid, txid);
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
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
