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

// Ordinary DA journals retain their original 32-byte identity. A native receipt
// binds a statement, so the journal also pins the exact proof used for retry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
enum PublicationId {
    Data(B256),
    Native { receipt: B256, content: B256 },
}

impl PublicationId {
    fn wire(self) -> String {
        match self {
            Self::Data(hash) => hex::encode(hash),
            Self::Native { receipt, .. } => format!("02{}", hex::encode(receipt)),
        }
    }

    fn content(self) -> B256 {
        match self {
            Self::Data(hash) | Self::Native { content: hash, .. } => hash,
        }
    }

    fn matches(self, value: &str) -> bool {
        match self {
            Self::Data(hash) => core_hash(value).is_ok_and(|observed| hash == observed),
            Self::Native { .. } => value == self.wire(),
        }
    }
}

struct Core {
    native_receipt: Option<B256>,
    rpc: RealRpcClient,
    journal: PathBuf,
    genesis: B256,
}

impl Core {
    fn identity(&self, content: B256) -> PublicationId {
        match self.native_receipt {
            Some(receipt) => PublicationId::Native { receipt, content },
            None => PublicationId::Data(content),
        }
    }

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
            native_receipt: None,
            rpc,
            journal,
            genesis: config.core_genesis_hash,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PublicationAction {
    FundOrRecover,
    RelaySaved,
    WaitForPublisher(B256),
    Wait,
    Complete,
}

fn is_core_error(error: &str, code: i64, message: &str) -> bool {
    let payload = error.strip_prefix("RPC error: ").or_else(|| {
        error
            .strip_prefix("HTTP error: ")?
            .split_once(" returned body: ")
            .map(|(_, body)| body)
    });
    let Some(reply) = payload.and_then(|json| serde_json::from_str::<Value>(json).ok()) else {
        return false;
    };
    let error = reply.get("error").unwrap_or(&reply);
    error["code"].as_i64() == Some(code) && error["message"].as_str() == Some(message)
}

#[async_trait::async_trait]
trait CorePublication {
    async fn state(&self, id: B256) -> anyhow::Result<PublicationAction>;
    async fn submit(&self, id: B256, data: &[u8]) -> anyhow::Result<Option<B256>>;
}

#[async_trait::async_trait]
impl CorePublication for Core {
    async fn state(&self, id: B256) -> anyhow::Result<PublicationAction> {
        self.lookup(self.identity(id)).await
    }

    async fn submit(&self, id: B256, data: &[u8]) -> anyhow::Result<Option<B256>> {
        self.submit_journaled(self.identity(id), data).await
    }
}

impl Core {
    async fn lookup(&self, id: PublicationId) -> anyhow::Result<PublicationAction> {
        let id_hex = id.wire();
        let response = match self.rpc.call("getnevmblobdata", &[json!(id_hex)]).await {
            Ok(response) => response,
            Err(error)
                if is_core_error(
                    &error.to_string(),
                    -32602,
                    &format!("Could not find blob information for versionhash {id_hex}"),
                ) =>
            {
                return Ok(PublicationAction::FundOrRecover);
            }
            Err(error) => return Err(anyhow::Error::from_boxed(error)),
        };
        match receipt_state(&response, id)? {
            BlobFinalityState::Finalized => return Ok(PublicationAction::Complete),
            BlobFinalityState::Confirmed { .. } => return Ok(PublicationAction::Wait),
            BlobFinalityState::Unconfirmed => {}
            _ => anyhow::bail!("unexpected Core receipt state for {id_hex}"),
        }

        // SYSCOIN: Core retains the first writer's txid even after eviction. A
        // different publisher can also have a live transaction for the same bytes.
        let observed = core_hash(
            response["txid"]
                .as_str()
                .context("unmined PoDA receipt lacks txid")?,
        )?;
        anyhow::ensure!(observed != B256::ZERO, "unmined PoDA receipt has zero txid");
        if self.in_mempool(observed).await? {
            return Ok(PublicationAction::Wait);
        }
        let bytes = match std::fs::read(self.signed_path(id)) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                return Ok(PublicationAction::WaitForPublisher(observed));
            }
            Err(e) => return Err(e.into()),
        };
        if !bytes.is_empty() {
            let signed = self.read_signed(id, &bytes)?;
            if signed.txid != observed && self.in_mempool(signed.txid).await? {
                return Ok(PublicationAction::Wait);
            }
        }
        Ok(PublicationAction::RelaySaved)
    }
}

#[derive(Serialize, Deserialize)]
struct PendingPublication {
    genesis: B256,
    wallet: String,
    id: PublicationId,
    data: String,
}

#[derive(Serialize, Deserialize)]
struct SignedPublication {
    genesis: B256,
    wallet: String,
    id: PublicationId,
    txid: B256,
    hex: String,
}

pub(super) fn persist(path: &Path, bytes: &[u8], replace: bool) -> anyhow::Result<()> {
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
    fn signed_path(&self, id: PublicationId) -> PathBuf {
        self.journal
            .join(format!("{}-{}", hex::encode(self.genesis), id.wire()))
    }

    fn read_signed(&self, id: PublicationId, bytes: &[u8]) -> anyhow::Result<SignedPublication> {
        let signed: SignedPublication = serde_json::from_slice(bytes)?;
        anyhow::ensure!(
            signed.genesis == self.genesis
                && signed.wallet == self.rpc.wallet_name()
                && signed.id == id
                && signed.txid != B256::ZERO
                && !hex::decode(&signed.hex)?.is_empty(),
            "signed PoDA journal identity mismatch"
        );
        Ok(signed)
    }

    async fn in_mempool(&self, txid: B256) -> anyhow::Result<bool> {
        match self
            .rpc
            .call("getmempoolentry", &[json!(hex::encode(txid))])
            .await
        {
            Ok(entry) => {
                anyhow::ensure!(
                    entry["vsize"].as_u64().is_some_and(|v| v > 0),
                    "invalid mempool entry for {txid}"
                );
                Ok(true)
            }
            Err(e) if is_core_error(&e.to_string(), -5, "Transaction not in mempool") => Ok(false),
            Err(e) => Err(anyhow::Error::from_boxed(e))
                .with_context(|| format!("check PoDA mempool txid {txid}")),
        }
    }

    async fn saved_data_mined(&self, txid: B256) -> anyhow::Result<bool> {
        let tx = match self
            .rpc
            .call_wallet("gettransaction", &[json!(hex::encode(txid))])
            .await
        {
            Ok(tx) => tx,
            // A crash after signing but before relay leaves no wallet transaction.
            // Only the exact saved transaction may be retried in this state.
            Err(e) if is_core_error(&e.to_string(), -5, "Invalid or non-wallet transaction id") => {
                return Ok(false);
            }
            Err(e) => return Err(anyhow::Error::from_boxed(e)),
        };
        anyhow::ensure!(
            tx["txid"].as_str().and_then(|s| core_hash(s).ok()) == Some(txid),
            "unexpected PoDA wallet transaction for {txid}"
        );
        let confirmations = tx["confirmations"]
            .as_i64()
            .context("missing PoDA wallet confirmations")?;
        anyhow::ensure!(
            confirmations >= 0,
            "saved PoDA transaction {txid} is conflicted"
        );
        Ok(confirmations > 0)
    }

    async fn submit_journaled(
        &self,
        id: PublicationId,
        data: &[u8],
    ) -> anyhow::Result<Option<B256>> {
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
        loop {
            let pending = match std::fs::read(&pending_path) {
                Ok(bytes) => serde_json::from_slice(&bytes)?,
                Err(error) if error.kind() == ErrorKind::NotFound => {
                    let pending = PendingPublication {
                        genesis: self.genesis,
                        wallet: self.rpc.wallet_name().to_owned(),
                        id,
                        data: hex::encode(data),
                    };
                    persist(&pending_path, &serde_json::to_vec(&pending)?, false)?;
                    pending
                }
                Err(error) => return Err(error.into()),
            };
            if !self.finish_pending(&pending).await? {
                return Ok(None);
            }
            std::fs::remove_file(&pending_path)?;
            std::fs::File::open(&self.journal)?.sync_all()?;
            if pending.id == id {
                return Ok(Some(id.content()));
            }
        }
    }

    async fn finish_pending(&self, pending: &PendingPublication) -> anyhow::Result<bool> {
        let data = hex::decode(&pending.data)?;
        let id = pending.id;
        anyhow::ensure!(
            pending.genesis == self.genesis
                && pending.wallet == self.rpc.wallet_name()
                && id.content() == B256::from_slice(&Blake2s256::digest(&data)),
            "pending PoDA publication identity mismatch"
        );
        let action = self.lookup(id).await?;
        let path = self.signed_path(id);
        match action {
            PublicationAction::Complete | PublicationAction::WaitForPublisher(_) => {
                return Ok(true);
            }
            PublicationAction::Wait => {
                // A foreign transaction for these bytes can disappear before ChainLock.
                // Keep the fence unless our own transaction reserves the saved inputs.
                return match std::fs::read(&path) {
                    Ok(bytes) if bytes.is_empty() => Ok(false),
                    Ok(bytes) => self.in_mempool(self.read_signed(id, &bytes)?.txid).await,
                    Err(error) if error.kind() == ErrorKind::NotFound => Ok(true),
                    Err(error) => Err(error.into()),
                };
            }
            PublicationAction::FundOrRecover | PublicationAction::RelaySaved => {}
        }
        let (signed, recovered) = loop {
            let legacy = match std::fs::read(&path) {
                Ok(bytes) if bytes.is_empty() => true,
                Ok(bytes) => break (self.read_signed(id, &bytes)?, true),
                Err(error)
                    if error.kind() == ErrorKind::NotFound
                        && action == PublicationAction::FundOrRecover =>
                {
                    false
                }
                Err(error) => return Err(error.into()),
            };
            // SYSCOIN: An empty legacy claim cannot identify the paying wallet. Core must
            // recover its signed output; only an unclaimed publication may be newly funded.
            let mut params = vec![json!(pending.data), json!(legacy)];
            if matches!(id, PublicationId::Native { .. }) {
                params.push(json!(id.wire()));
            }
            let reply = self
                .rpc
                .call_wallet("syscoinpreparenevmblob", &params)
                .await
                .map_err(anyhow::Error::from_boxed)?;
            let txid = core_hash(reply["txid"].as_str().context("missing prepared txid")?)?;
            let signed = SignedPublication {
                genesis: self.genesis,
                wallet: self.rpc.wallet_name().to_owned(),
                id,
                txid,
                hex: reply["hex"]
                    .as_str()
                    .context("missing signed transaction")?
                    .into(),
            };
            anyhow::ensure!(
                id.matches(
                    reply["versionhash"]
                        .as_str()
                        .context("missing prepared blob id")?
                ) && signed.txid != B256::ZERO
                    && !hex::decode(&signed.hex)?.is_empty(),
                "invalid prepared PoDA publication"
            );
            match persist(&path, &serde_json::to_vec(&signed)?, legacy) {
                Ok(()) => {
                    // Recover-only may return our wallet's live txid while Core reports a
                    // different first writer. Recheck it before replaying the legacy claim.
                    if legacy
                        && action == PublicationAction::RelaySaved
                        && self.in_mempool(signed.txid).await?
                    {
                        return Ok(true);
                    }
                    break (signed, legacy);
                }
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
        let missing_data = recovered
            && matches!(id, PublicationId::Data(_))
            && action == PublicationAction::FundOrRecover;
        if missing_data {
            let txid = signed.txid;
            let mined = self.saved_data_mined(txid).await.with_context(|| {
                format!("cannot reconcile saved PoDA {} transaction {txid}, preserve the journal and check Core wallet history", id.wire())
            })?;
            if mined {
                // Wallet sync can observe a new block after the first lookup. Only
                // a matching ChainLocked blob receipt can release this batch.
                return match self.lookup(id).await? {
                    PublicationAction::Complete => Ok(true),
                    PublicationAction::Wait => Ok(false),
                    _ => anyhow::bail!(
                        "PoDA transaction {txid} already mined but Core lacks a mined receipt for {}. Preserve the journal and reconcile finalized NEVM DA membership (0x63) and batch settlement before republication",
                        id.wire()
                    ),
                };
            }
        }
        // SYSCOIN: Core checks the stored txid and the signed output against the exact
        // sidecar before relay. Every retry uses the same signed inputs and fee.
        std::fs::File::open(&self.journal)?.sync_all()?;
        let relay = self
            .rpc
            .call_wallet(
                "syscoinrelaynevmblob",
                &[
                    json!(signed.hex),
                    json!(hex::encode(signed.txid)),
                    json!(pending.data),
                ],
            )
            .await;
        let result = match relay {
            Ok(result) => result,
            Err(error) => {
                // SYSCOIN: Mining can race the mempool lookup. Core wraps several relay
                // errors alike, so only an independently mined receipt resolves the race.
                let error = anyhow::Error::from_boxed(error);
                let receipt = self.rpc.call("getnevmblobdata", &[json!(id.wire())]).await;
                match receipt {
                    Ok(receipt) => match receipt_state(&receipt, id)
                        .with_context(|| format!("after PoDA relay failed: {error}"))?
                    {
                        BlobFinalityState::Finalized => return Ok(true),
                        BlobFinalityState::Confirmed { .. } => {
                            return Ok(receipt["txid"].as_str().and_then(|tx| core_hash(tx).ok())
                                == Some(signed.txid));
                        }
                        _ => return Err(error),
                    },
                    Err(lookup) => {
                        return Err(error).context(format!(
                            "PoDA relay failed, subsequent receipt lookup: {lookup}"
                        ));
                    }
                }
            }
        };
        anyhow::ensure!(
            core_hash(result.as_str().context("missing relayed txid")?)? == signed.txid,
            "Core relayed a different transaction"
        );
        if missing_data {
            // Core also acknowledges an already mined txid, even if its metadata
            // was pruned. A successful relay alone cannot resolve that ambiguity.
            let receipt = self.rpc.call("getnevmblobdata", &[json!(id.wire())])
                .await.map_err(anyhow::Error::from_boxed)
                .with_context(|| format!(
                    "missing Core PoDA {} receipt after relay of {}. Preserve the journal and reconcile Core and settlement before retrying",
                    id.wire(), signed.txid
                ))?;
            receipt_state(&receipt, id)?;
        }
        Ok(true)
    }
}

fn receipt_state(receipt: &Value, id: PublicationId) -> anyhow::Result<BlobFinalityState> {
    // Core accepts both txids and data IDs at this endpoint.
    let observed = receipt["versionhash"]
        .as_str()
        .context("missing Core blob versionhash")?;
    anyhow::ensure!(
        id.matches(observed),
        "Core receipt identifies a different blob"
    );
    let locked = receipt
        .get("chainlock")
        .map(|v| v.as_bool().context("invalid Core chainlock flag"))
        .transpose()?
        .unwrap_or(false);
    if !locked && receipt.get("blockhash").is_none() && receipt.get("height").is_none() {
        return Ok(BlobFinalityState::Unconfirmed);
    }
    anyhow::ensure!(
        receipt["height"].as_u64().is_some()
            && receipt["blockhash"]
                .as_str()
                .is_some_and(|s| core_hash(s).is_ok_and(|hash| hash != B256::ZERO)),
        "Core receipt lacks a valid mined block"
    );
    if locked {
        Ok(BlobFinalityState::Finalized)
    } else {
        Ok(BlobFinalityState::Confirmed {
            confirmations: None,
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkerReceipt {
    batch_number: u64,
    public_input: B256,
    recursion_hash: B256,
    manifest_sha256: String,
    qualification_sha256: String,
    proof_sha256: String,
}

fn read_result(path: &Path, limit: usize) -> anyhow::Result<Vec<u8>> {
    use std::io::Read;
    anyhow::ensure!(
        std::fs::symlink_metadata(path)?.is_file(),
        "invalid worker result file"
    );
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)?;
    anyhow::ensure!(
        !bytes.is_empty() && bytes.len() <= limit,
        "invalid worker result length"
    );
    Ok(bytes)
}

fn read_native_sidecar(result: &Path) -> anyhow::Result<Vec<u8>> {
    const LIMIT: usize = 2 * 1024 * 1024;
    let proof = read_result(&result.join("proof.nc4"), LIMIT)?;
    anyhow::ensure!(
        proof.len() >= 9 && proof.starts_with(b"NC\x0c\x04"),
        "invalid native NC4 header"
    );
    // Only the decoded word stream is aligned. Publish and journal the exact NC4 bytes.
    let packed = u32::from_le_bytes(proof[4..8].try_into()?) as usize;
    anyhow::ensure!(
        (4..=LIMIT).contains(&packed) && packed.is_multiple_of(4),
        "invalid native NC4 packed length"
    );
    Ok(proof)
}

pub(crate) async fn publish_result(
    config: &DirectPodaRehearsalConfig,
    manifest: B256,
    batch: u64,
    statement: B256,
) -> anyhow::Result<()> {
    use alloy::primitives::keccak256;
    let worker = config
        .gkr_worker
        .as_ref()
        .context("missing direct worker")?;
    let qualification = hex::encode(worker.qualification_sha256);
    let manifest = hex::encode(manifest);
    let result = worker
        .result_directory
        .join(format!("{qualification}-{manifest}"));
    let recursion = worker.recursion_hash;
    let mut precompile = B256::ZERO;
    precompile[31] = 0x67;
    anyhow::ensure!(
        worker.qualification_sha256 != B256::ZERO
            && recursion != B256::ZERO
            && keccak256([precompile.0, recursion.0].concat()) == worker.verification_key_hash
            && worker.result_directory.is_absolute()
            && worker.result_directory.canonicalize()? == worker.result_directory
            && worker.result_directory.is_dir(),
        "native publication requires a pinned adapter, qualification and result directory"
    );
    loop {
        match tokio::fs::symlink_metadata(&result).await {
            Err(err) if err.kind() == ErrorKind::NotFound => {
                tokio::time::sleep(config.poll_interval).await
            }
            Ok(meta) if meta.is_dir() => break,
            Ok(_) => anyhow::bail!("invalid worker result directory"),
            Err(err) => return Err(err.into()),
        }
    }
    let proof = tokio::task::spawn_blocking(move || {
        let r: WorkerReceipt =
            serde_json::from_slice(&read_result(&result.join("receipt.json"), 4096)?)?;
        anyhow::ensure!(
            r.batch_number == batch
                && r.public_input == statement
                && r.recursion_hash == recursion
                && r.qualification_sha256 == qualification
                && r.manifest_sha256 == manifest,
            "native result differs from the sealed assignment"
        );
        let proof = read_native_sidecar(&result)?;
        anyhow::ensure!(
            hex::encode(sha2::Sha256::digest(&proof)) == r.proof_sha256,
            "native proof digest mismatch"
        );
        anyhow::Ok(proof)
    })
    .await??;
    // Core decodes and verifies independently. Local metadata never supplies the lookup key.
    publish_native(
        config,
        keccak256([recursion.0, statement.0].concat()),
        &proof,
    )
    .await
}

async fn publish_native(
    config: &DirectPodaRehearsalConfig,
    receipt: B256,
    proof: &[u8],
) -> anyhow::Result<()> {
    let mut core = Core::connect(config).await?;
    core.native_receipt = Some(receipt);
    let content = B256::from_slice(&Blake2s256::digest(proof));
    // The certified receipt waiter owns this job until finality. Keep watching
    // for eviction or reorg without applying the DA rehearsal deadline.
    publish_chunks(&core, &[(content, proof)], config.poll_interval, &mut None).await
}

pub(super) async fn publish(
    config: &DirectPodaRehearsalConfig,
    opening: &[u8],
    blobs: &SyscoinPodaBlobs,
) -> anyhow::Result<()> {
    let core = Core::connect(config).await?;
    let mut foreign = None;
    tokio::time::timeout(
        config.finality_timeout,
        publish_and_wait(&core, opening, blobs, config.poll_interval, &mut foreign),
    ).await.with_context(|| match foreign {
        Some((id,txid)) => format!("timed out waiting for ChainLocked Core PoDA {id}: recorded txid {txid} left the mempool and no local signed claim was available"),
        None => "timed out waiting for ChainLocked Core PoDA".to_owned(),
    })?
}

async fn publish_and_wait(
    core: &impl CorePublication,
    opening: &[u8],
    blobs: &SyscoinPodaBlobs,
    interval: Duration,
    foreign: &mut Option<(B256, B256)>,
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
    let chunks: Vec<_> = ids.into_iter().zip(blobs.chunks()).collect();
    publish_chunks(core, &chunks, interval, foreign).await
}

async fn publish_chunks(
    core: &impl CorePublication,
    chunks: &[(B256, &[u8])],
    interval: Duration,
    foreign: &mut Option<(B256, B256)>,
) -> anyhow::Result<()> {
    let mut retries = vec![(tokio::time::Instant::now(), interval); chunks.len()];
    loop {
        let mut all_final = true;
        for ((id, chunk), (next_attempt, delay)) in chunks.iter().zip(&mut retries) {
            let action = core.state(*id).await?;
            if let PublicationAction::WaitForPublisher(txid) = action {
                *foreign = Some((*id, txid));
            } else if foreign.is_some_and(|(waiting, _)| waiting == *id) {
                *foreign = None;
            }
            match action {
                PublicationAction::Complete => continue,
                PublicationAction::FundOrRecover | PublicationAction::RelaySaved
                    if tokio::time::Instant::now() >= *next_attempt =>
                {
                    if let Some(observed) = core.submit(*id, chunk).await? {
                        anyhow::ensure!(
                            observed == *id,
                            "Core returned a different PoDA version hash"
                        );
                    }
                    *next_attempt = tokio::time::Instant::now() + *delay;
                    *delay = delay
                        .saturating_mul(2)
                        .min(interval.max(Duration::from_secs(30)));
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
        observations: Mutex<VecDeque<(B256, PublicationAction)>>,
        submissions: Mutex<Vec<B256>>,
        wrong_response: bool,
    }

    #[async_trait::async_trait]
    impl CorePublication for FakeCore {
        async fn state(&self, id: B256) -> anyhow::Result<PublicationAction> {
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
        use PublicationAction::{
            Complete as Finalized, FundOrRecover as Missing, Wait as Unconfirmed,
        };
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
        publish_and_wait(&core, &opening, &blobs, Duration::ZERO, &mut None)
            .await
            .unwrap();
        assert_eq!(*core.submissions.lock().unwrap(), vec![second, second]);
        assert!(core.observations.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn rejects_reordered_opening_before_wallet_use_and_wrong_wallet_receipt() {
        let (blobs, [first, second], opening) = two_chunks();
        let core = FakeCore {
            observations: Mutex::new([(first, PublicationAction::FundOrRecover)].into()),
            submissions: Mutex::default(),
            wrong_response: true,
        };
        assert!(
            publish_and_wait(
                &core,
                &[second.0, first.0].concat(),
                &blobs,
                Duration::ZERO,
                &mut None
            )
            .await
            .is_err()
        );
        assert!(core.submissions.lock().unwrap().is_empty());
        assert!(
            publish_and_wait(&core, &opening, &blobs, Duration::ZERO, &mut None)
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
                    "gettransaction" => {
                        assert_eq!(request["params"], json!([txid]));
                        return Json(
                            json!({"id":1,"result":null,"error":{"code":-5,"message":"Invalid or non-wallet transaction id"}}),
                        );
                    }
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
        let first = B256::from_slice(&Blake2s256::digest([1]));
        let wallet = move |Json(req): Json<Value>| {
            let events = recorded.clone();
            async move {
                let method = req["method"].as_str().unwrap();
                let params = req["params"].as_array().unwrap();
                if method == "gettransaction" {
                    assert_eq!(params, &[json!(hex::encode(!first))]);
                    return Json(
                        json!({"id":1,"result":{"txid":!first,"confirmations":0},"error":null}),
                    );
                }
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
        let observed = events.clone();
        let read = move |Json(req): Json<Value>| {
            let relayed = observed.lock().unwrap().len() >= 3;
            async move {
                let id = req["params"][0].as_str().unwrap();
                if relayed && id == hex::encode(first) {
                    return Json(
                        json!({"id":1,"result":{"versionhash":id,"txid":!first},"error":null}),
                    );
                }
                Json(
                    json!({"id":1,"result":null,"error":{"code":-32602,"message":format!("Could not find blob information for versionhash {id}")}}),
                )
            }
        };
        let app = Router::new()
            .route("/", post(read))
            .route("/wallet/test", post(wallet));
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", socket.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(socket, app).await.unwrap() });
        let dir = tempfile::tempdir().unwrap();
        let core = |name| Core {
            native_receipt: None,
            rpc: RealRpcClient::new(&url, "test", "test", Some(Duration::from_secs(3)), name)
                .unwrap(),
            journal: dir.path().to_owned(),
            genesis: B256::repeat_byte(3),
        };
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
                    "gettransaction" => {
                        assert_eq!(request["params"], json!([hex::encode(txid)]));
                        json!({"txid":txid,"confirmations":0})
                    }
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
        let seen = attempts.clone();
        let read = move || {
            let recovered = seen.load(Ordering::SeqCst) == 2;
            async move {
                if recovered {
                    return Json(
                        json!({"id":1,"result":{"versionhash":id,"txid":txid},"error":null}),
                    );
                }
                Json(
                    json!({"id":1,"result":null,"error":{"code":-32602,"message":format!("Could not find blob information for versionhash {}",hex::encode(id))}}),
                )
            }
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
            native_receipt: None,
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

    #[tokio::test]
    async fn repeated_evictions_back_off_per_blob() {
        struct Evicted(Mutex<Vec<tokio::time::Instant>>);
        #[async_trait::async_trait]
        impl CorePublication for Evicted {
            async fn state(&self, _: B256) -> anyhow::Result<PublicationAction> {
                Ok(if self.0.lock().unwrap().len() < 4 {
                    PublicationAction::RelaySaved
                } else {
                    PublicationAction::Complete
                })
            }
            async fn submit(&self, id: B256, _: &[u8]) -> anyhow::Result<Option<B256>> {
                self.0.lock().unwrap().push(tokio::time::Instant::now());
                Ok(Some(id))
            }
        }
        let blobs = SyscoinPodaBlobs::from_pubdata(vec![3, 0, 7]).unwrap();
        let opening = Blake2s256::digest(blobs.chunks().next().unwrap());
        let interval = Duration::from_millis(3);
        let core = Evicted(Mutex::new(Vec::new()));
        publish_and_wait(&core, &opening, &blobs, interval, &mut None)
            .await
            .unwrap();
        let sent = core.0.into_inner().unwrap();
        for (i, pair) in sent.windows(2).enumerate() {
            assert!(pair[1] - pair[0] >= interval * (1 << i));
        }
    }

    struct RpcStep(&'static str, Value, Result<Value, (i64, String)>);

    async fn scripted_core(
        steps: Vec<RpcStep>,
        dir: &Path,
        genesis: B256,
    ) -> (
        DirectPodaRehearsalConfig,
        std::sync::Arc<Mutex<VecDeque<RpcStep>>>,
        tokio::task::JoinHandle<()>,
    ) {
        use axum::{Json, Router, http::StatusCode, routing::post};
        use std::sync::Arc;
        let steps = Arc::new(Mutex::new(VecDeque::from(steps)));
        let remaining = steps.clone();
        let handler = move |Json(req): Json<Value>| {
            let remaining = remaining.clone();
            async move {
                let RpcStep(method, params, reply) = remaining
                    .lock()
                    .unwrap()
                    .pop_front()
                    .expect("unexpected Core call");
                assert_eq!(req["method"], method);
                assert_eq!(req["params"], params);
                match reply {
                    Ok(value) => (
                        StatusCode::OK,
                        Json(json!({"id":1,"result":value,"error":null})),
                    ),
                    Err((code, message)) => (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({"id":1,"result":null,"error":{"code":code,"message":message}})),
                    ),
                }
            }
        };
        let app = Router::new()
            .route("/", post(handler.clone()))
            .route("/wallet/test", post(handler));
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = DirectPodaRehearsalConfig {
            gkr_worker: None,
            rpc_url: format!("http://{}", socket.local_addr().unwrap()),
            rpc_user: "test".into(),
            rpc_password: "test".into(),
            wallet_name: "test".into(),
            publication_journal: dir.canonicalize().unwrap(),
            core_genesis_hash: genesis,
            settlement_chain_id: 31337,
            finality_timeout: Duration::from_secs(3),
            poll_interval: Duration::from_millis(1),
        };
        (
            config,
            steps,
            tokio::spawn(async move { axum::serve(socket, app).await.unwrap() }),
        )
    }

    const NC4_PROOF: &str = "4e430c048000000003";

    #[test]
    fn native_sidecar_bounds_wire_and_packed_lengths_independently() {
        let dir = tempfile::tempdir().unwrap();
        let read = |bytes: &[u8]| {
            std::fs::write(dir.path().join("proof.nc4"), bytes).unwrap();
            read_native_sidecar(dir.path())
        };
        let mut proof = hex::decode(NC4_PROOF).unwrap();
        assert!(read(&proof[..8]).is_err());
        proof[3] = 3;
        assert!(read(&proof).is_err());
        proof[3] = 4;
        let limit = 2 * 1024 * 1024;
        for (packed, valid) in [
            (0u32, false),
            (4, true),
            (5, false),
            (limit, true),
            (limit + 4, false),
        ] {
            proof[4..8].copy_from_slice(&packed.to_le_bytes());
            assert_eq!(read(&proof).is_ok(), valid, "packed length {packed}");
        }
        proof[4..8].copy_from_slice(&limit.to_le_bytes());
        proof.resize(limit as usize, 0);
        assert_eq!(read(&proof).unwrap(), proof);
        proof.push(0);
        assert!(read(&proof).is_err());
    }

    #[tokio::test]
    async fn native_result_binds_the_job_and_replays_the_exact_signed_proof() {
        use alloy::primitives::{Address, keccak256};

        let genesis = B256::repeat_byte(11);
        let recursion = B256::repeat_byte(12);
        let statement = B256::repeat_byte(13);
        let qualification = B256::repeat_byte(14);
        let manifest = B256::repeat_byte(15);
        let txid = B256::repeat_byte(16);
        let wire = format!(
            "02{}",
            hex::encode(keccak256([recursion.0, statement.0].concat()))
        );
        let proof = hex::decode(NC4_PROOF).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let results = dir.path().canonicalize().unwrap().join("results");
        let output = results.join(format!(
            "{}-{}",
            hex::encode(qualification),
            hex::encode(manifest)
        ));
        std::fs::create_dir_all(&output).unwrap();
        let receipt = json!({
            "batch_number": 7, "public_input": statement, "recursion_hash": recursion,
            "qualification_sha256": hex::encode(qualification), "manifest_sha256": hex::encode(manifest),
            "proof_sha256": hex::encode(sha2::Sha256::digest(&proof)),
        });
        std::fs::write(output.join("receipt.json"), receipt.to_string()).unwrap();
        let connect = || RpcStep("getblockhash", json!([0]), Ok(json!(hex::encode(genesis))));
        let missing = || {
            RpcStep(
                "getnevmblobdata",
                json!([wire]),
                Err((
                    -32602,
                    format!("Could not find blob information for versionhash {wire}"),
                )),
            )
        };
        let relay = || json!(["abcd", hex::encode(txid), NC4_PROOF]);
        let mined = |locked: bool| {
            RpcStep(
                "getnevmblobdata",
                json!([wire]),
                Ok(
                    json!({"versionhash":wire,"txid":txid,"height":9,"blockhash":!txid,"chainlock":locked}),
                ),
            )
        };
        let steps = vec![
            connect(),
            missing(),
            missing(),
            RpcStep(
                "syscoinpreparenevmblob",
                json!([NC4_PROOF, false, wire]),
                Ok(json!({"versionhash": wire, "txid": txid, "hex":"abcd"})),
            ),
            RpcStep(
                "syscoinrelaynevmblob",
                relay(),
                Err((-1, "lost reply".into())),
            ),
            missing(),
            connect(),
            missing(),
            missing(),
            RpcStep("syscoinrelaynevmblob", relay(), Ok(json!(txid))),
            mined(false),
            mined(false),
            mined(true),
        ];
        let (mut config, remaining, server) = scripted_core(steps, dir.path(), genesis).await;
        config.gkr_worker = Some(crate::config::DirectGkrWorkerConfig {
            job_directory: Default::default(),
            result_directory: results,
            guest_sha256: !manifest,
            adapter: Address::repeat_byte(7),
            adapter_code_hash: !qualification,
            qualification_sha256: qualification,
            recursion_hash: recursion,
            verification_key_hash: keccak256(
                [
                    B256::from(alloy::primitives::U256::from(0x67)).0,
                    recursion.0,
                ]
                .concat(),
            ),
        });
        let mut corrupt = proof.clone();
        corrupt[8] ^= 1;
        std::fs::write(output.join("proof.nc4"), corrupt).unwrap();
        assert!(
            publish_result(&config, manifest, 7, statement)
                .await
                .unwrap_err()
                .to_string()
                .contains("digest")
        );
        std::fs::write(output.join("proof.nc4"), proof).unwrap();
        assert!(
            publish_result(&config, manifest, 7, !statement)
                .await
                .unwrap_err()
                .to_string()
                .contains("assignment")
        );
        assert!(
            format!(
                "{:#}",
                publish_result(&config, manifest, 7, statement)
                    .await
                    .unwrap_err()
            )
            .contains("lost reply")
        );
        // A mined proof outlives the DA deadline. Wait for the late ChainLock
        // without replacing the signed transaction or retiring the job early.
        config.finality_timeout = config.poll_interval;
        publish_result(&config, manifest, 7, statement)
            .await
            .unwrap();
        assert!(remaining.lock().unwrap().is_empty());
        server.abort();
    }

    fn blob_step(id: B256, txid: B256, height: Option<u64>, locked: bool) -> RpcStep {
        let mut receipt = json!({"versionhash":hex::encode(id),"txid":hex::encode(txid)});
        if let Some(height) = height {
            receipt["height"] = json!(height);
            receipt["blockhash"] = json!(hex::encode(!txid));
            receipt["chainlock"] = json!(locked);
        }
        RpcStep("getnevmblobdata", json!([hex::encode(id)]), Ok(receipt))
    }

    fn pool_step(txid: B256, live: bool) -> RpcStep {
        RpcStep(
            "getmempoolentry",
            json!([hex::encode(txid)]),
            if live {
                Ok(json!({"vsize":100}))
            } else {
                Err((-5, "Transaction not in mempool".into()))
            },
        )
    }

    #[tokio::test]
    async fn missing_data_after_mining_requires_reconciliation_without_relay_or_funding() {
        let blobs = SyscoinPodaBlobs::from_pubdata(vec![3, 0, 42]).unwrap();
        let chunk = blobs.chunks().next().unwrap();
        let id = B256::from_slice(&Blake2s256::digest(chunk));
        let txid = !id;
        let genesis = B256::repeat_byte(42);
        let signed = SignedPublication {
            genesis,
            wallet: "test".into(),
            id: PublicationId::Data(id),
            txid,
            hex: "abcd".into(),
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir
            .path()
            .join(format!("{}-{}", hex::encode(genesis), hex::encode(id)));
        let bytes = serde_json::to_vec(&signed).unwrap();
        persist(&path, &bytes, false).unwrap();
        let connect = || RpcStep("getblockhash", json!([0]), Ok(json!(genesis)));
        let missing = || {
            RpcStep(
                "getnevmblobdata",
                json!([hex::encode(id)]),
                Err((
                    -32602,
                    format!(
                        "Could not find blob information for versionhash {}",
                        hex::encode(id)
                    ),
                )),
            )
        };
        let wallet = |value| RpcStep("gettransaction", json!([hex::encode(txid)]), Ok(value));
        let mined =
            || wallet(json!({"txid":txid,"confirmations":5,"blockhash":genesis,"blockheight":12}));
        let relay = || {
            RpcStep(
                "syscoinrelaynevmblob",
                json!(["abcd", hex::encode(txid), hex::encode(chunk)]),
                Ok(json!(hex::encode(txid))),
            )
        };
        let steps = vec![
            // Retained metadata still wins without consulting the wallet.
            connect(),
            blob_step(id, txid, Some(12), true),
            connect(),
            missing(),
            missing(),
            mined(),
            missing(),
            connect(),
            missing(),
            missing(),
            wallet(json!({"txid":id,"confirmations":0})),
            connect(),
            missing(),
            missing(),
            wallet(json!({"txid":txid,"confirmations":-1})),
            // A crash can leave a signed journal before the wallet has seen a relay.
            connect(),
            missing(),
            missing(),
            RpcStep(
                "gettransaction",
                json!([hex::encode(txid)]),
                Err((-5, "Invalid or non-wallet transaction id".into())),
            ),
            relay(),
            missing(),
            // Eviction permits only the original transaction and still requires a ChainLock.
            connect(),
            missing(),
            missing(),
            wallet(json!({"txid":txid,"confirmations":0})),
            relay(),
            blob_step(id, txid, None, false),
            blob_step(id, txid, Some(12), false),
            blob_step(id, txid, Some(12), true),
            // A concurrent block can restore the receipt between lookup and wallet sync.
            connect(),
            missing(),
            missing(),
            mined(),
            blob_step(id, txid, Some(12), true),
            blob_step(id, txid, Some(12), true),
        ];
        let (config, remaining, server) = scripted_core(steps, dir.path(), genesis).await;
        publish(&config, id.as_slice(), &blobs).await.unwrap();
        for reason in [
            "already mined",
            "wallet transaction",
            "conflicted",
            "after relay",
        ] {
            let err = publish(&config, id.as_slice(), &blobs).await.unwrap_err();
            assert!(format!("{err:#}").contains(reason), "{err:#}");
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
        }
        publish(&config, id.as_slice(), &blobs).await.unwrap();
        publish(&config, id.as_slice(), &blobs).await.unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert!(remaining.lock().unwrap().is_empty());
        server.abort();
    }

    #[tokio::test]
    async fn reconciles_stale_metadata_and_pending_journal_through_chainlock() {
        let blobs = SyscoinPodaBlobs::from_pubdata(vec![3, 0, 42]).unwrap();
        let chunk = blobs.chunks().next().unwrap();
        let id = B256::from_slice(&Blake2s256::digest(chunk));
        let genesis = B256::repeat_byte(42);
        let signed_tx = !id;
        let other_tx = B256::repeat_byte(21);
        let dir = tempfile::tempdir().unwrap();
        let pending = PendingPublication {
            genesis,
            wallet: "test".into(),
            id: PublicationId::Data(id),
            data: hex::encode(chunk),
        };
        let signed = SignedPublication {
            genesis,
            wallet: "test".into(),
            id: PublicationId::Data(id),
            txid: signed_tx,
            hex: "abcd".into(),
        };
        let signed_path = dir
            .path()
            .join(format!("{}-{}", hex::encode(genesis), hex::encode(id)));
        let pending_path = dir
            .path()
            .join(format!("{}-pending.json", hex::encode(genesis)));
        persist(&signed_path, &serde_json::to_vec(&signed).unwrap(), false).unwrap();
        persist(&pending_path, &serde_json::to_vec(&pending).unwrap(), false).unwrap();

        let competing = vec![
            RpcStep("getblockhash", json!([0]), Ok(json!(hex::encode(genesis)))),
            blob_step(id, other_tx, None, false),
            pool_step(other_tx, true),
            pool_step(signed_tx, false),
            blob_step(id, other_tx, Some(12), false),
            pool_step(signed_tx, false),
            blob_step(id, other_tx, None, false),
            pool_step(other_tx, false),
            pool_step(signed_tx, false),
            RpcStep(
                "syscoinrelaynevmblob",
                json!(["abcd", hex::encode(signed_tx), hex::encode(chunk)]),
                Err((-25, "relay raced mining".into())),
            ),
            blob_step(id, other_tx, Some(13), false),
            blob_step(id, other_tx, Some(13), true),
        ];
        let (config, remaining, server) = scripted_core(competing, dir.path(), genesis).await;
        let core = Core::connect(&config).await.unwrap();
        let next = B256::from_slice(&Blake2s256::digest([2]));
        for _ in 0..3 {
            assert_eq!(core.submit(next, &[2]).await.unwrap(), None);
            assert_eq!(
                std::fs::read(&pending_path).unwrap(),
                serde_json::to_vec(&pending).unwrap()
            );
        }
        assert_eq!(core.submit(id, chunk).await.unwrap(), Some(id));
        assert!(!pending_path.exists());
        assert!(remaining.lock().unwrap().is_empty());
        server.abort();

        persist(&pending_path, &serde_json::to_vec(&pending).unwrap(), false).unwrap();
        let steps = vec![
            RpcStep("getblockhash", json!([0]), Ok(json!(hex::encode(genesis)))),
            blob_step(id, other_tx, None, false),
            pool_step(other_tx, false),
            pool_step(signed_tx, false),
            blob_step(id, other_tx, None, false),
            pool_step(other_tx, false),
            pool_step(signed_tx, false),
            RpcStep(
                "syscoinrelaynevmblob",
                json!(["abcd", hex::encode(signed_tx), hex::encode(chunk)]),
                Ok(json!(hex::encode(signed_tx))),
            ),
            blob_step(id, other_tx, None, false),
            pool_step(other_tx, false),
            pool_step(signed_tx, true),
            blob_step(id, signed_tx, None, false),
            pool_step(signed_tx, true),
            blob_step(id, signed_tx, Some(13), false),
            blob_step(id, signed_tx, Some(13), true),
            RpcStep("getblockhash", json!([0]), Ok(json!(hex::encode(genesis)))),
            blob_step(id, signed_tx, None, false),
            pool_step(signed_tx, false),
            blob_step(id, signed_tx, None, false),
            pool_step(signed_tx, false),
            RpcStep(
                "syscoinrelaynevmblob",
                json!(["abcd", hex::encode(signed_tx), hex::encode(chunk)]),
                Err((
                    -25,
                    format!("Cannot relay PoDA transaction {}: ", hex::encode(signed_tx)),
                )),
            ),
            blob_step(id, signed_tx, Some(15), false),
            blob_step(id, signed_tx, Some(15), true),
            RpcStep("getblockhash", json!([0]), Ok(json!(hex::encode(genesis)))),
            blob_step(id, signed_tx, None, false),
            pool_step(signed_tx, false),
            blob_step(id, signed_tx, None, false),
            pool_step(signed_tx, false),
            RpcStep(
                "syscoinrelaynevmblob",
                json!(["abcd", hex::encode(signed_tx), hex::encode(chunk)]),
                Err((-25, "txn-mempool-conflict".into())),
            ),
            blob_step(id, signed_tx, None, false),
        ];
        let (config, remaining, server) = scripted_core(steps, dir.path(), genesis).await;
        publish(&config, id.as_slice(), &blobs).await.unwrap();
        assert!(!pending_path.exists());
        publish(&config, id.as_slice(), &blobs).await.unwrap();
        assert!(!pending_path.exists());
        let error = publish(&config, id.as_slice(), &blobs).await.unwrap_err();
        assert!(error.to_string().contains("txn-mempool-conflict"));
        assert!(pending_path.exists());
        assert!(remaining.lock().unwrap().is_empty());
        assert_eq!(
            std::fs::read(&signed_path).unwrap(),
            serde_json::to_vec(&signed).unwrap()
        );
        server.abort();
    }

    #[tokio::test]
    async fn foreign_publication_waits_or_fails_explicitly_without_funding() {
        let blobs = SyscoinPodaBlobs::from_pubdata(vec![3, 0, 21]).unwrap();
        let id = B256::from_slice(&Blake2s256::digest(blobs.chunks().next().unwrap()));
        let genesis = B256::repeat_byte(42);
        let foreign = !id;
        let genesis_step = || RpcStep("getblockhash", json!([0]), Ok(json!(hex::encode(genesis))));
        let steps = vec![
            genesis_step(),
            blob_step(id, foreign, None, false),
            pool_step(foreign, true),
            blob_step(id, foreign, Some(11), false),
            blob_step(id, foreign, Some(11), true),
            genesis_step(),
            blob_step(id, foreign, None, false),
            pool_step(foreign, false),
            blob_step(id, foreign, Some(12), true),
            genesis_step(),
            blob_step(id, foreign, None, false),
            RpcStep(
                "getmempoolentry",
                json!([hex::encode(foreign)]),
                Err((-28, "Loading mempool".into())),
            ),
            genesis_step(),
            RpcStep(
                "getnevmblobdata",
                json!([hex::encode(id)]),
                Err((
                    -1,
                    format!(
                        "Could not find blob information for versionhash {}",
                        hex::encode(id)
                    ),
                )),
            ),
        ];
        let dir = tempfile::tempdir().unwrap();
        let (config, remaining, server) = scripted_core(steps, dir.path(), genesis).await;
        publish(&config, id.as_slice(), &blobs).await.unwrap();
        publish(&config, id.as_slice(), &blobs).await.unwrap();
        let err = publish(&config, id.as_slice(), &blobs).await.unwrap_err();
        assert!(format!("{err:#}").contains("Loading mempool"));
        let err = publish(&config, id.as_slice(), &blobs).await.unwrap_err();
        assert!(err.to_string().contains("Could not find blob"));
        assert!(remaining.lock().unwrap().is_empty());
        assert_eq!(dir.path().read_dir().unwrap().count(), 0);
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
            receipt_state(&receipt, PublicationId::Data(id)).unwrap(),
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
            receipt_state(&receipt, PublicationId::Data(id)).unwrap(),
            BlobFinalityState::Finalized
        );
        assert!(receipt_state(&receipt, PublicationId::Data(!id)).is_err());
        receipt["blockhash"] = Value::Null;
        assert!(receipt_state(&receipt, PublicationId::Data(id)).is_err());
        receipt["chainlock"] = json!(false);
        assert!(receipt_state(&receipt, PublicationId::Data(id)).is_err());
    }
}
