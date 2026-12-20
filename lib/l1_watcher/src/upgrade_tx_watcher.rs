use std::collections::HashMap;
use std::time::Duration;

use crate::watcher::{L1WatcherError, StartResolver, canonical_hash, require_anchor, retryable};
use crate::{EventSink, L1WatcherConfig, ProcessL1Event, util};
use alloy::primitives::{Address, B256, BlockNumber, ChainId, U256, keccak256};
use alloy::providers::Provider;
use alloy::rpc::types::{Filter, Log};
use alloy::sol_types::{SolCall, SolEvent, SolValue};
use blake2::{Blake2s256, Digest};
use zksync_os_contract_interface::IBytecodeSupplier::EVMBytecodePublished;
use zksync_os_contract_interface::IChainTypeManager::{NewProtocolVersion, NewUpgradeCutData};
use zksync_os_contract_interface::ServerNotifier::{
    ServerNotifierInstance, UpgradeTimestampUpdated,
};
use zksync_os_contract_interface::is_method_missing;
use zksync_os_contract_interface::{Bridgehub, IDefaultUpgrade, L2CanonicalTransaction, ZkChain};
use zksync_os_provider::{ANVIL_L1_CHAIN_ID, NodeProvider};
use zksync_os_types::{
    L1UpgradeEnvelope, ProtocolSemanticVersion, ProtocolSemanticVersionError, UpgradeInfo,
    UpgradeMetadata,
};

use zksync_os_contract_interface::IChainTypeManager::IChainTypeManagerInstance;
use zksync_os_contract_interface::ISettlementLayerV31Upgrade::ISettlementLayerV31UpgradeInstance;

/// The constant value is higher than for other watchers, since we're looking for rare/specific events
/// and we don't expect a lot of results.
const UPGRADE_DATA_LOOKBEHIND_BLOCKS: u64 = 2_500_000;
// SYSCOIN: Future upgrades can wait for hours; this bounds reorg detection without per-block RPCs.
const UPGRADE_WAIT_RECHECK_INTERVAL: Duration = Duration::from_secs(30);

fn decode_upgrade_init(calldata: &[u8]) -> anyhow::Result<(U256, Option<L2CanonicalTransaction>)> {
    if calldata.starts_with(&IDefaultUpgrade::upgradeVerifierOnlyCall::SELECTOR) {
        anyhow::ensure!(
            calldata.len() == 36,
            "invalid verifier-only upgrade calldata length"
        );
        let call = IDefaultUpgrade::upgradeVerifierOnlyCall::abi_decode_validate(calldata)?;
        return Ok((call.newProtocolVersion, None));
    }
    let proposed = IDefaultUpgrade::upgradeCall::abi_decode_validate(calldata)?.proposed;
    let tx = proposed.l2ProtocolUpgradeTx;
    // BaseZkSyncUpgrade treats a zero transaction type as a no-op even on a minor upgrade.
    Ok((
        proposed.newProtocolVersion,
        (!tx.txType.is_zero()).then_some(tx),
    ))
}

/// Watches L1 for protocol upgrade scheduling and payload data.
///
/// This component listens for `UpgradeTimestampUpdated` events on L1, fetches the matching upgrade
/// cut data (`NewUpgradeCutData` events from `ChainTypeManager`) and force-deploy preimages
/// (`EVMBytecodePublished` events from the `BytecodesSupplier`), waits until the scheduled
/// timestamp, and then inserts an `UpgradeInfo` item into its sink.
pub struct L1UpgradeTxWatcher {
    l2_chain_id: ChainId,
    provider_l1: NodeProvider,
    server_notifier_l1: Address,
    confirmations: u64,
    bridgehub_l1: Address,
    /// Address of the bytecode supplier contract on L1 (used to scan EVMBytecodePublished events)
    bytecode_supplier_address: Address,
    /// Address of the CTM contract on L1 (used to scan NewUpgradeCutData events and to resolve
    /// the canonical bytecode supplier)
    ctm_l1: Address,
    current_protocol_version: ProtocolSemanticVersion,
    sink: Box<dyn EventSink<UpgradeInfo>>,

    // Needed to process L1 blocks in chunks.
    max_blocks_to_process: u64,
}

impl L1UpgradeTxWatcher {
    pub async fn create_watcher(
        config: L1WatcherConfig,
        l2_chain_id: ChainId,
        bridgehub_l1: Bridgehub<NodeProvider>,
        zk_chain: ZkChain<NodeProvider>,
        bytecode_supplier_address: Address,
        sink: impl EventSink<UpgradeInfo>,
    ) -> anyhow::Result<StartResolver<ProtocolSemanticVersion, Self>> {
        tracing::info!(
            config.max_blocks_to_process,
            ?config.poll_interval,
            zk_chain_address = ?zk_chain.address(),
            "initializing upgrade transaction watcher"
        );

        let server_notifier_l1 = zk_chain.get_server_notifier_address().await?;
        tracing::info!(server_notifier_l1 = ?server_notifier_l1, "resolved server notifier");

        let ctm_l1 = zk_chain.get_chain_type_manager().await?;
        tracing::info!(ctm_l1 = ?ctm_l1, "resolved L1 chain type manager");

        let provider_l1 = zk_chain.provider().clone();

        // The configured bytecode supplier address is used as fallback for pre-v31 CTMs.
        // On v31+ CTMs, `resolve_active_bytecode_supplier` discovers the address dynamically.
        // Sanity check: make sure the fallback address has code deployed.
        anyhow::ensure!(
            !provider_l1
                .get_code_at(bytecode_supplier_address)
                .await?
                .is_empty(),
            "Bytecode supplier contract is not deployed at expected address {bytecode_supplier_address:?}"
        );

        let watcher_provider = provider_l1.clone();
        let bridgehub_l1 = *bridgehub_l1.address();
        let max_blocks_to_process = config.max_blocks_to_process;
        let confirmations = config.confirmations;

        let resolve_start = move |current_protocol_version: ProtocolSemanticVersion| async move {
            let last_l1_block =
                find_l1_block_by_protocol_version(&zk_chain, current_protocol_version.clone())
                    .await?;
            tracing::info!(last_l1_block, "checking block starting from");

            let processor = Self {
                l2_chain_id,
                provider_l1,
                server_notifier_l1,
                confirmations,
                bridgehub_l1,
                bytecode_supplier_address,
                ctm_l1,
                current_protocol_version,
                sink: Box::new(sink),
                max_blocks_to_process,
            };
            Ok((last_l1_block, processor))
        };

        Ok(StartResolver::new(
            config,
            watcher_provider,
            server_notifier_l1.into(),
            None,
            resolve_start,
        ))
    }

    async fn fetch_upgrade_info(
        &self,
        request: &L1UpgradeRequest,
        upgrade_cut_data_log: Log,
    ) -> anyhow::Result<(UpgradeInfo, B256)> {
        let L1UpgradeRequest {
            timestamp,
            old_protocol_version,
            ..
        } = request;

        let raw_diamond_cut: Log<NewUpgradeCutData> = upgrade_cut_data_log.log_decode()?;
        let diamond_cut_data = raw_diamond_cut.inner.data.diamondCutData;
        // SYSCOIN: CTM hashes the exact ABI-encoded cut; retain that identity across the wait.
        let cut_hash = keccak256(diamond_cut_data.abi_encode());
        let (raw_version, upgrade_tx) = decode_upgrade_init(&diamond_cut_data.initCalldata)?;
        let protocol_version = ProtocolSemanticVersion::try_from(raw_version).map_err(|err| {
            anyhow::anyhow!(
                "invalid upgrade target protocol version {raw_version} in CTM cut for {old_protocol_version}: {err}"
            )
        })?;
        anyhow::ensure!(
            protocol_version > old_protocol_version.clone(),
            "upgrade from protocol version {old_protocol_version} points to non-newer version {protocol_version}"
        );

        let (l2_upgrade_tx, force_preimages) = if let Some(mut upgrade_tx) = upgrade_tx {
            anyhow::ensure!(
                protocol_version.minor != self.current_protocol_version.minor,
                "patch-only upgrade cannot contain an L2 upgrade transaction"
            );
            // `NewUpgradeCutData` carries a placeholder `additionalForceDeploymentsData`
            // (`""`) that `upgradeChainFromVersion` rewrites per-chain when the
            // diamond-cut init runs on L1 — see
            // `SettlementLayerV31UpgradeBase.upgrade()` which replaces
            // `l2ProtocolUpgradeTx.data` via `getL2UpgradeTxData(bridgehub, chainId, existingTxData)`.
            // Call that same function off-chain so the tx we inject into the
            // mempool matches what L1 actually wrote into the priority queue.
            //
            // Route through the upgrade facet's deployed address, which is
            // `diamond_cut_data.initAddress`. Only "method missing" reverts (pre-v31
            // init contracts that don't expose this function) fall back to the
            // original tx data; any other error — RPC failure, decode error, or a
            // genuine revert like `UnexpectedZKsyncOSFlag` / `UnexpectedUpgradeSelector`
            // — is propagated, because silently using the placeholder would inject
            // a tx whose hash diverges from what L1 wrote into the priority queue.
            let upgrade_init_address = diamond_cut_data.initAddress;
            let original_tx_data = upgrade_tx.data.clone();
            match ISettlementLayerV31UpgradeInstance::new(
                upgrade_init_address,
                self.provider_l1.clone(),
            )
            .getL2UpgradeTxData(
                self.bridgehub_l1,
                U256::from(self.l2_chain_id),
                true,
                original_tx_data,
            )
            .call()
            .await
            {
                Ok(rewritten) => {
                    tracing::info!(
                        init_address = ?upgrade_init_address,
                        bridgehub = ?self.bridgehub_l1,
                        l2_chain_id = self.l2_chain_id,
                        rewritten_len = rewritten.len(),
                        "rewrote L2 upgrade tx data via getL2UpgradeTxData"
                    );
                    upgrade_tx.data = rewritten;
                }
                Err(e) if is_method_missing(&e) => {
                    tracing::info!(
                        init_address = ?upgrade_init_address,
                        "init contract does not expose getL2UpgradeTxData (pre-v31); using original tx data"
                    );
                }
                Err(e) => {
                    return Err(anyhow::Error::new(e).context(format!(
                        "getL2UpgradeTxData call failed at init address {upgrade_init_address}"
                    )));
                }
            }

            let tx = L1UpgradeEnvelope::try_from(upgrade_tx)?;
            let force_preimages = self.fetch_force_preimages(&tx.inner.factory_deps).await?;

            tracing::info!(
                num_preimages = force_preimages.len(),
                "fetched force deployment preimages from bytecode supplier"
            );
            (Some(tx), force_preimages)
        } else {
            (None, Vec::new())
        };

        let upgrade_tx = UpgradeInfo {
            tx: l2_upgrade_tx,
            metadata: UpgradeMetadata {
                timestamp: *timestamp,
                protocol_version,
                force_preimages,
            },
        };

        Ok((upgrade_tx, cut_hash))
    }

    async fn fetch_confirmed_upgrade_info(
        &self,
        provider: &NodeProvider,
        request: &L1UpgradeRequest,
        anchor: (BlockNumber, B256),
    ) -> Result<(UpgradeInfo, B256), L1WatcherError> {
        let mut delay = Duration::from_millis(200);
        loop {
            require_anchor(provider, anchor).await?;
            let latest = match provider.get_block_number().await {
                Ok(height) => height,
                Err(err) if retryable(&err) => {
                    tokio::time::sleep(delay).await;
                    delay = (delay * 2).min(Duration::from_secs(10));
                    continue;
                }
                Err(err) => return Err(err.into()),
            };
            let confirmed = latest.saturating_sub(self.confirmations);
            if confirmed < anchor.0 {
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_secs(10));
                continue;
            }
            let Some(cap_hash) = canonical_hash(provider, confirmed).await? else {
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_secs(10));
                continue;
            };

            // SYSCOIN: Resolve the cut at a stable confirmed cap. A newer unconfirmed cut
            // must not conflict with schedule_status, which checks confirmed CTM state.
            // SYSCOIN: A cached numeric log range can outlive a fork while the cap hash is fresh.
            let cut_provider = provider.clone().without_logs_cache();
            let fetched = self
                .find_upgrade_cut_log(&cut_provider, request.raw_old_protocol_version, confirmed)
                .await;
            let same_cap = canonical_hash(provider, confirmed).await? == Some(cap_hash);
            let latest_after = match provider.get_block_number().await {
                Ok(height) => height,
                Err(err) if retryable(&err) => {
                    tokio::time::sleep(delay).await;
                    delay = (delay * 2).min(Duration::from_secs(10));
                    continue;
                }
                Err(err) => return Err(err.into()),
            };
            require_anchor(provider, anchor).await?;
            if !same_cap || latest_after.saturating_sub(self.confirmations) != confirmed {
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_secs(10));
                continue;
            }
            let cut_log = fetched.map_err(L1WatcherError::Batch)?;
            return self
                .fetch_upgrade_info(request, cut_log)
                .await
                .map_err(L1WatcherError::Batch);
        }
    }

    /// Finds the `NewUpgradeCutData` event for `raw_protocol_version`.
    ///
    /// Prefers `ChainTypeManagerBase.upgradeCutDataBlock(protocolVersion)` (populated starting
    /// with V31): a non-zero answer pins the cut to a specific L1 block, so we can fetch the
    /// event with a single `eth_getLogs` call. For pre-V31 CTMs the mapping is absent, so we
    /// fall back to the pre-existing backward linear scan.
    async fn find_upgrade_cut_log(
        &self,
        provider: &NodeProvider,
        raw_protocol_version: U256,
        confirmed: BlockNumber,
    ) -> anyhow::Result<Log> {
        let l1_block =
            get_upgrade_cut_data_block(provider, self.ctm_l1, raw_protocol_version, confirmed)
                .await?;

        if let Some(block) = l1_block.filter(|b| *b != 0) {
            anyhow::ensure!(
                block <= confirmed,
                "confirmed CTM cut block {block} exceeds confirmed L1 cap {confirmed}"
            );
            return fetch_upgrade_cut_log_at(provider, self.ctm_l1, raw_protocol_version, block)
                .await;
        }

        // The CTM does not report a cut data block; either we're on a pre-V31 CTM without this
        // mapping, or the upgrade has not yet been registered.
        self.legacy_backward_scan(provider, raw_protocol_version, confirmed)
            .await
    }

    /// Pre-V31 fallback: scan `UPGRADE_DATA_LOOKBEHIND_BLOCKS` worth of `NewUpgradeCutData`
    /// events backward on the L1 CTM.
    ///
    /// Pre-V31 CTMs emit `NewUpgradeCutData` indexed by the new (target) version rather than
    /// the old one. We first resolve old→new via the `NewProtocolVersion` event (emitted in the
    /// same tx as `NewUpgradeCutData`), then filter by that new version.
    async fn legacy_backward_scan(
        &self,
        provider: &NodeProvider,
        raw_old_protocol_version: U256,
        confirmed: BlockNumber,
    ) -> anyhow::Result<Log> {
        let current_block = confirmed;
        let start_block = current_block
            .saturating_sub(UPGRADE_DATA_LOOKBEHIND_BLOCKS)
            .max(1u64);

        // Resolve the new (target) version from the NewProtocolVersion event.
        let new_protocol_version = self
            .find_new_protocol_version(
                provider,
                raw_old_protocol_version,
                start_block,
                current_block,
            )
            .await?;

        // Now scan for NewUpgradeCutData indexed by that new version.
        let mut current_block = current_block;
        let mut upgrade_cut_data_logs = Vec::new();
        while current_block >= start_block && upgrade_cut_data_logs.is_empty() {
            let from_block = current_block
                .saturating_sub(self.max_blocks_to_process - 1)
                .max(start_block);

            let filter = Filter::new()
                .from_block(from_block)
                .to_block(current_block)
                .address(self.ctm_l1)
                .event_signature(NewUpgradeCutData::SIGNATURE_HASH)
                .topic1(new_protocol_version);
            upgrade_cut_data_logs = provider.get_logs(&filter).await?;
            current_block = from_block.saturating_sub(1);
        }

        if upgrade_cut_data_logs.is_empty() {
            anyhow::bail!(
                "no upgrade cut found for raw protocol version {raw_old_protocol_version}"
            );
        }
        if upgrade_cut_data_logs.len() > 1 {
            tracing::warn!(
                %raw_old_protocol_version,
                "multiple upgrade cuts found; picking the most recent one"
            );
        }
        // `last()` because each scan batch returns logs in ascending order.
        Ok(upgrade_cut_data_logs.pop().unwrap())
    }

    /// Scans for `NewProtocolVersion(oldVersion, newVersion)` to resolve the target version for
    /// a pre-V31 upgrade.
    async fn find_new_protocol_version(
        &self,
        provider: &NodeProvider,
        raw_old_protocol_version: U256,
        start_block: u64,
        end_block: u64,
    ) -> anyhow::Result<U256> {
        let mut current_block = end_block;
        let mut logs = Vec::new();
        while current_block >= start_block && logs.is_empty() {
            let from_block = current_block
                .saturating_sub(self.max_blocks_to_process - 1)
                .max(start_block);

            let filter = Filter::new()
                .from_block(from_block)
                .to_block(current_block)
                .address(self.ctm_l1)
                .event_signature(NewProtocolVersion::SIGNATURE_HASH)
                .topic1(raw_old_protocol_version);
            logs = provider.get_logs(&filter).await?;
            current_block = from_block.saturating_sub(1);
        }

        if logs.len() > 1 {
            tracing::warn!(
                %raw_old_protocol_version,
                "multiple NewProtocolVersion events found; picking the most recent one"
            );
        }
        let log = logs.pop().ok_or_else(|| {
            anyhow::anyhow!(
                "no NewProtocolVersion event found for old protocol version {raw_old_protocol_version}"
            )
        })?;
        let event: NewProtocolVersion = log.log_decode()?.inner.data;
        Ok(event.newProtocolVersion)
    }

    async fn wait_until_timestamp(&self, target_timestamp: u64) {
        let mut current_timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system time before UNIX_EPOCH")
            .as_secs();
        while current_timestamp < target_timestamp {
            let wait_duration =
                std::time::Duration::from_secs(target_timestamp - current_timestamp);
            tracing::info!(
                wait_duration = ?wait_duration,
                target_timestamp = target_timestamp,
                "waiting until the upgrade timestamp to send the upgrade transaction"
            );
            tokio::time::sleep(wait_duration).await;
            current_timestamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system time before UNIX EPOCH")
                .as_secs();
        }
    }

    async fn schedule_status(
        &self,
        provider: &NodeProvider,
        request: &L1UpgradeRequest,
        anchor: (BlockNumber, B256),
        expected_cut_hash: B256,
    ) -> Result<UpgradeScheduleStatus, L1WatcherError> {
        require_anchor(provider, anchor).await?;
        // SYSCOIN: The confirmed cap must advance while an older schedule waits, or a later
        // canonical override can remain invisible until the old timestamp.
        let latest = match provider.get_block_number().await {
            Ok(height) => height,
            Err(err) if retryable(&err) => return Ok(UpgradeScheduleStatus::Inconclusive),
            Err(err) => return Err(err.into()),
        };
        let confirmed = latest.saturating_sub(self.confirmations);
        if confirmed < anchor.0 {
            return Ok(UpgradeScheduleStatus::Inconclusive);
        }
        let Some(cap_hash) = canonical_hash(provider, confirmed).await? else {
            return Ok(UpgradeScheduleStatus::Inconclusive);
        };
        // SYSCOIN: The filter is bound to the notifier resolved at startup. A confirmed
        // notifier rotation requires a fresh watcher, otherwise its replacement logs are lost.
        let ctm = IChainTypeManagerInstance::new(self.ctm_l1, provider.clone());
        let notifier = match ctm
            .serverNotifierAddress()
            .block(confirmed.into())
            .call()
            .await
        {
            Ok(address) => address,
            Err(err) if contract_retryable(&err) => {
                return Ok(UpgradeScheduleStatus::Inconclusive);
            }
            Err(err) => {
                return Err(L1WatcherError::Batch(
                    anyhow::Error::new(err)
                        .context("reading confirmed ChainTypeManager server notifier"),
                ));
            }
        };
        let cut_hash = match ctm
            .upgradeCutHash(request.raw_old_protocol_version)
            .block(confirmed.into())
            .call()
            .await
        {
            Ok(hash) => Some(hash),
            Err(err) if contract_retryable(&err) => {
                return Ok(UpgradeScheduleStatus::Inconclusive);
            }
            Err(err) if self.current_protocol_version.minor < 33 && is_method_missing(&err) => {
                // SYSCOIN: A pre-v33 CTM without the mapping keeps its legacy event behavior.
                None
            }
            Err(err) => {
                return Err(L1WatcherError::Batch(
                    anyhow::Error::new(err).context("reading confirmed CTM upgrade cut hash"),
                ));
            }
        };
        let observed = match ServerNotifierInstance::new(self.server_notifier_l1, provider.clone())
            .protocolVersionToUpgradeTimestamp(
                U256::from(self.l2_chain_id),
                request.raw_old_protocol_version,
            )
            .block(confirmed.into())
            .call()
            .await
        {
            Ok(timestamp) => Some(timestamp),
            Err(err) if contract_retryable(&err) => {
                return Ok(UpgradeScheduleStatus::Inconclusive);
            }
            Err(err) if self.current_protocol_version.minor < 33 && is_method_missing(&err) => {
                // SYSCOIN: Older notifier deployments may expose only the event.
                None
            }
            Err(err) => {
                return Err(L1WatcherError::Batch(
                    anyhow::Error::new(err)
                        .context("reading confirmed ServerNotifier upgrade timestamp"),
                ));
            }
        };
        match canonical_hash(provider, confirmed).await? {
            Some(hash) if hash == cap_hash => {}
            Some(_) => {
                return Err(L1WatcherError::Other(anyhow::anyhow!(
                    "confirmed upgrade schedule block changed; reconcile before restart"
                )));
            }
            None => return Ok(UpgradeScheduleStatus::Inconclusive),
        }
        require_anchor(provider, anchor).await?;
        // SYSCOIN: A moved head can remove this cap's confirmation depth or make a later
        // override newly confirmed. Re-read either way before watcher enqueue.
        let latest_after = match provider.get_block_number().await {
            Ok(height) => height,
            Err(err) if retryable(&err) => return Ok(UpgradeScheduleStatus::Inconclusive),
            Err(err) => return Err(err.into()),
        };
        if latest_after.saturating_sub(self.confirmations) != confirmed {
            return Ok(UpgradeScheduleStatus::Inconclusive);
        }
        if notifier != self.server_notifier_l1 {
            return Err(L1WatcherError::Other(anyhow::anyhow!(
                "confirmed server notifier changed; restart upgrade watcher with the new address"
            )));
        }
        if let Some(cut_hash) = cut_hash
            && cut_hash != expected_cut_hash
        {
            return Err(L1WatcherError::Other(anyhow::anyhow!(
                "confirmed upgrade cut changed; restart upgrade watcher to refetch the cut"
            )));
        }
        let Some(observed) = observed else {
            return Ok(UpgradeScheduleStatus::Current);
        };
        if observed.is_zero() {
            return Err(L1WatcherError::Other(anyhow::anyhow!(
                "confirmed upgrade schedule is missing for an admitted event"
            )));
        }
        Ok(if observed == U256::from(request.timestamp) {
            UpgradeScheduleStatus::Current
        } else {
            UpgradeScheduleStatus::Superseded(observed)
        })
    }

    /// Fetches bytecodes published to the `BytecodesSupplier` on L1, filtered by the
    /// requested `hashes` (the `factory_deps` array from the upgrade tx).
    ///
    /// # The hash zoo
    ///
    /// EVM bytecode in this codebase is referenced by *three* distinct hashes; reading
    /// them carelessly is how the "Iterator length exceeds expected preimage length"
    /// panic was originally introduced. They are:
    ///
    /// 1. **`keccak256(raw_bytecode)`** — the "observable" hash. Returned by the EVM
    ///    `EXTCODEHASH` opcode and the value `BytecodesSupplier.publishEVMBytecode`
    ///    indexes its event by (see `era-contracts/.../BytecodesSupplier.sol:64`,
    ///    which calls `ZKSyncOSBytecodeInfo.hashEVMBytecodeCalldata` — that is just
    ///    `keccak256(_bytecode)`). Useful for `EXTCODEHASH` parity but **NOT** the
    ///    key our preimage cache uses.
    ///
    /// 2. **`Blake2s256(raw_bytecode)`** — the "raw blake hash". This is the value
    ///    the era-contracts docstring at `ZKSyncOSBytecodeInfo.sol:30` calls
    ///    `_bytecodeBlakeHash` (NB: docstring says "Blake2b" but the VM uses
    ///    Blake2s). It is the **lookup key** the `set_bytecode_on_address` system
    ///    hook on L2 hands to the preimage cache (`zksync-os/system_hooks/.../
    ///    set_bytecode_on_address.rs:178` → `account_cache.rs:933`), with
    ///    `expected_preimage_len_in_bytes = observable_len`. The corresponding
    ///    preimage body the cache must return is exactly the raw bytes (length =
    ///    observable len).
    ///
    /// 3. **`Blake2s256(raw + padding + artifacts)`** — the "padded blake hash",
    ///    a.k.a. `account_properties.bytecode_hash`. This is what `set_properties_code`
    ///    in `zksync-os/api/src/helpers.rs:78` computes. The system hook *recomputes*
    ///    this hash in-VM from the raw bytecode (after deriving EVM artifacts via
    ///    `evm_interpreter::BytecodePreprocessingData::create_artifacts`), records a
    ///    fresh padded preimage under it, and writes it into `account.bytecode_hash`.
    ///    All later same-account bytecode lookups in zksync-os go through hash (3),
    ///    but **on the L1 wire it never appears** — neither the supplier nor the
    ///    upgrade tx carries it. Mistaking (3) for (2) was the root cause of the
    ///    panic this function used to trigger.
    ///
    /// # The preimage shape we must store
    ///
    /// The body inserted into the preimage source must be the **raw bytecode**
    /// (length = observable len), keyed by hash (2). Two reasons:
    ///
    /// - **Length check.** `expose_preimage` in `preimage_cache.rs:116` rejects any
    ///   iterator longer than `num_usize_words_for_u8_capacity(expected_len)`. With
    ///   `expected_len = observable_len`, anything bigger (e.g. raw + padding +
    ///   artifacts, length = `full_bytecode_len`) panics with the namesake error.
    /// - **Proof-env hash check.** Same file, line 144: `Blake2s256(buffered) ==
    ///   hash`, where `buffered` is exactly `expected_len` bytes. So the stored
    ///   body must be raw bytes and the lookup hash must be `Blake2s256(raw)` —
    ///   which is hash (2).
    ///
    /// EVM artifacts and the 8-byte word padding are *derived in-VM* by the hook and
    /// stored as a *separate* preimage under hash (3); they never travel on L1.
    /// That's a deliberate design choice — it keeps `BytecodesSupplier` publication
    /// cost proportional to the raw bytecode length, and removes any cross-node
    /// disagreement risk on artifact format.
    async fn fetch_force_preimages(&self, hashes: &[B256]) -> anyhow::Result<Vec<(B256, Vec<u8>)>> {
        if hashes.is_empty() {
            return Ok(Vec::new());
        }

        let active_supplier = self.resolve_active_bytecode_supplier().await?;
        let tip = self.provider_l1.get_block_number().await?;
        let start_block = tip.saturating_sub(UPGRADE_DATA_LOOKBEHIND_BLOCKS).max(1u64);
        tracing::info!(
            supplier = ?active_supplier,
            num_requested = hashes.len(),
            tip_block = tip,
            start_block,
            "fetch_force_preimages: starting scan"
        );
        for (i, h) in hashes.iter().enumerate() {
            tracing::debug!(idx = i, hash = ?h, "fetch_force_preimages: requested keccak");
        }

        let requested_keccak: Vec<B256> = hashes.to_vec();
        let requested_set: std::collections::HashSet<B256> =
            requested_keccak.iter().copied().collect();
        let mut by_keccak: HashMap<B256, Vec<u8>> = HashMap::new();

        // First pass: filter by topic1 for efficiency. This is the fast path
        // when the contracts side publishes bytecodes and emits events with
        // keccak256 as topic1 (which `BytecodesSupplier` does).
        let mut current_block = tip;
        while current_block >= start_block {
            let from_block = current_block
                .saturating_sub(self.max_blocks_to_process - 1)
                .max(start_block);
            let filter = Filter::new()
                .from_block(from_block)
                .to_block(current_block)
                .address(active_supplier)
                .event_signature(EVMBytecodePublished::SIGNATURE_HASH)
                .topic1(requested_keccak.clone());
            let logs = self.provider_l1.get_logs(&filter).await?;
            tracing::info!(
                from_block,
                to_block = current_block,
                log_count = logs.len(),
                "fetch_force_preimages: topic1-filtered query"
            );

            for log in logs {
                let published = EVMBytecodePublished::decode_log(&log.inner)?.data;
                let keccak_hash = B256::from(published.bytecodeHash);
                if !requested_set.contains(&keccak_hash) {
                    continue;
                }
                let raw_bytecode = published.bytecode.to_vec();
                by_keccak.entry(keccak_hash).or_insert(raw_bytecode);
            }

            if by_keccak.len() == requested_set.len() {
                break;
            }
            if from_block == start_block {
                break;
            }
            current_block = from_block.saturating_sub(1);
        }

        // Diagnostic fallback: if the topic1-filtered scan missed anything, do
        // an un-filtered scan over the same window and report what's on the
        // supplier. That'll distinguish "bytecode not published" (supplier has
        // no event for that hash) from "querying the wrong supplier" (event
        // is on a different address) from "topic-filter bug" (event is on
        // this supplier but topic1 doesn't match).
        if by_keccak.len() != requested_set.len() {
            tracing::warn!(
                found = by_keccak.len(),
                requested = requested_set.len(),
                "fetch_force_preimages: topic1-filtered scan incomplete, running diagnostic unfiltered scan"
            );
            let mut current_block = tip;
            let mut events_seen = 0usize;
            while current_block >= start_block {
                let from_block = current_block
                    .saturating_sub(self.max_blocks_to_process - 1)
                    .max(start_block);
                let filter = Filter::new()
                    .from_block(from_block)
                    .to_block(current_block)
                    .address(active_supplier)
                    .event_signature(EVMBytecodePublished::SIGNATURE_HASH);
                let logs = self.provider_l1.get_logs(&filter).await?;
                for log in logs {
                    let published = EVMBytecodePublished::decode_log(&log.inner)?.data;
                    let keccak_hash = B256::from(published.bytecodeHash);
                    let matches = requested_set.contains(&keccak_hash);
                    tracing::info!(
                        hash = ?keccak_hash,
                        bytecode_len = published.bytecode.len(),
                        in_requested = matches,
                        l1_block = log.block_number,
                        "fetch_force_preimages: [diag] supplier event seen"
                    );
                    events_seen += 1;
                }
                if from_block == start_block {
                    break;
                }
                current_block = from_block.saturating_sub(1);
            }
            tracing::warn!(
                events_seen,
                "fetch_force_preimages: [diag] unfiltered scan complete"
            );
        }

        let missing: Vec<_> = hashes
            .iter()
            .filter(|h| !by_keccak.contains_key(*h))
            .collect();
        anyhow::ensure!(
            missing.is_empty(),
            "missing {} factory dep preimage(s) from bytecode supplier {:?}: {:?}",
            missing.len(),
            active_supplier,
            missing
        );

        let mut preimages: Vec<(B256, Vec<u8>)> = Vec::with_capacity(by_keccak.len());
        for (_, raw_bytecode) in by_keccak {
            let blake_hash = B256::from_slice(Blake2s256::digest(&raw_bytecode).as_slice());
            preimages.push((blake_hash, raw_bytecode));
        }

        tracing::info!(
            supplier = ?active_supplier,
            num_preimages = preimages.len(),
            "fetched force deployment preimages from bytecode supplier"
        );

        Ok(preimages)
    }

    /// Queries the CTM on L1 for the canonical `BytecodesSupplier` address.
    async fn resolve_active_bytecode_supplier(&self) -> anyhow::Result<Address> {
        let ctm = IChainTypeManagerInstance::new(self.ctm_l1, self.provider_l1.clone());
        match ctm.L1_BYTECODES_SUPPLIER().call().await {
            Ok(l1_address) if l1_address != Address::ZERO => Ok(l1_address),
            Ok(_) => {
                anyhow::bail!(
                    "L1 ChainTypeManager at {:?} returned zero BytecodesSupplier address",
                    self.ctm_l1
                );
            }
            Err(e) if is_method_missing(&e) => {
                tracing::info!(
                    configured_supplier = ?self.bytecode_supplier_address,
                    ctm = ?self.ctm_l1,
                    "CTM does not expose L1_BYTECODES_SUPPLIER(); using configured supplier"
                );
                Ok(self.bytecode_supplier_address)
            }
            Err(e) => Err(e.into()),
        }
    }
}

#[async_trait::async_trait]
impl ProcessL1Event for L1UpgradeTxWatcher {
    const NAME: &'static str = "upgrade_txs";

    type SolEvent = UpgradeTimestampUpdated;
    type WatchedEvent = L1UpgradeRequest;

    fn topic1_filter(&self) -> Option<B256> {
        Some(B256::from(U256::from(self.l2_chain_id)))
    }

    fn anchor_confirmed_scan(&self) -> bool {
        true
    }

    async fn process_event(
        &mut self,
        provider: &NodeProvider,
        request: L1UpgradeRequest,
        log: Log,
    ) -> Result<(), L1WatcherError> {
        let anchor = log.block_number.zip(log.block_hash).ok_or_else(|| {
            L1WatcherError::Other(anyhow::anyhow!("upgrade log has no mined block hash"))
        })?;
        // Since we don't have the old events, current_version might be wrong
        // Update it here to pass related sanity checks
        if self.current_protocol_version
            < ProtocolSemanticVersion::MIN_VERSION_WITH_RELIABLE_UPGRADE_LOGS
        {
            self.current_protocol_version = request.old_protocol_version.clone();
        }

        if request.old_protocol_version < self.current_protocol_version {
            tracing::info!(
                ?request.old_protocol_version,
                ?self.current_protocol_version,
                "ignoring upgrade timestamp for older protocol version"
            );
            return Ok(());
        }

        if request.old_protocol_version > self.current_protocol_version {
            return Err(L1WatcherError::Batch(anyhow::anyhow!(
                "received upgrade event for old protocol version {}, but current protocol version is {}; missing prerequisite upgrade",
                request.old_protocol_version,
                self.current_protocol_version
            )));
        }

        let (upgrade_info, cut_hash) = self
            .fetch_confirmed_upgrade_info(provider, &request, anchor)
            .await?;

        // In localhost environment, we may want to test upgrades to non-live versions, but
        // we don't want to allow them anywhere else.
        if !upgrade_info.protocol_version().is_live() {
            tracing::warn!(
                target_protocol_version = ?upgrade_info.protocol_version(),
                "received a protocol version that is not marked as live"
            );
            // Only allow non-live versions in localhost environment.
            if self.provider_l1.get_chain_id().await? != ANVIL_L1_CHAIN_ID {
                panic!(
                    "Received an upgrade to a non-live protocol version: {:?}",
                    upgrade_info.protocol_version()
                );
            }
        }

        tracing::info!(
            protocol_version = ?upgrade_info.protocol_version(),
            target_timestamp = request.timestamp,
            "detected upgrade transaction to be sent"
        );

        // SYSCOIN: A later confirmed timestamp can supersede this event while it waits.
        // Skip the old request so the serial watcher can process the replacement log.
        let current = wait_for_current_upgrade(
            UPGRADE_WAIT_RECHECK_INTERVAL,
            self.wait_until_timestamp(request.timestamp),
            || self.schedule_status(provider, &request, anchor, cut_hash),
        )
        .await?;
        if !current {
            return Ok(());
        }

        tracing::info!(
            protocol_version = ?upgrade_info.protocol_version(),
            "sending upgrade transaction to the mempool"
        );

        self.current_protocol_version = upgrade_info.protocol_version().clone();
        self.sink.push(upgrade_info).await;

        Ok(())
    }
}

#[derive(Debug, PartialEq, Eq)]
enum UpgradeScheduleStatus {
    Current,
    Superseded(U256),
    Inconclusive,
}

fn contract_retryable(err: &alloy::contract::Error) -> bool {
    matches!(err, alloy::contract::Error::TransportError(err) if retryable(err))
}

async fn wait_for_current_upgrade<F, Fut>(
    recheck_interval: Duration,
    wait: impl std::future::Future<Output = ()>,
    mut check: F,
) -> Result<bool, L1WatcherError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<UpgradeScheduleStatus, L1WatcherError>>,
{
    tokio::pin!(wait);
    let mut timestamp_ready = false;
    let mut retry_delay = Duration::from_millis(200).min(recheck_interval);
    loop {
        match check().await? {
            UpgradeScheduleStatus::Superseded(timestamp) => {
                tracing::info!(%timestamp, "skipping superseded upgrade schedule");
                return Ok(false);
            }
            UpgradeScheduleStatus::Current if timestamp_ready => return Ok(true),
            UpgradeScheduleStatus::Current | UpgradeScheduleStatus::Inconclusive => {}
        }
        if timestamp_ready {
            // SYSCOIN: Once due, a head change during the final schedule read must not
            // leave the sequencer on the old version for a full future-upgrade interval.
            tokio::time::sleep(retry_delay).await;
            retry_delay = (retry_delay * 2).min(recheck_interval);
            continue;
        }
        tokio::select! {
            biased;
            _ = &mut wait => timestamp_ready = true,
            _ = tokio::time::sleep(recheck_interval) => {}
        }
    }
}

/// Request for the server to upgrade at a certain timestamp.
/// Parsed from `UpgradeTimestampUpdated` L1 event.
#[derive(Debug, Clone)]
pub struct L1UpgradeRequest {
    raw_old_protocol_version: U256,
    old_protocol_version: ProtocolSemanticVersion,
    /// Timestamp in seconds since UNIX_EPOCH
    timestamp: u64,
}

impl TryFrom<UpgradeTimestampUpdated> for L1UpgradeRequest {
    type Error = UpgradeTxWatcherError;

    fn try_from(event: UpgradeTimestampUpdated) -> Result<Self, Self::Error> {
        let old_protocol_version = ProtocolSemanticVersion::try_from(event.protocolVersion)?;

        let timestamp_u64 = u64::try_from(event.upgradeTimestamp)
            .map_err(|_| UpgradeTxWatcherError::TimestampExceedsU64(event.upgradeTimestamp))?;

        Ok(Self {
            raw_old_protocol_version: event.protocolVersion,
            old_protocol_version,
            timestamp: timestamp_u64,
        })
    }
}

#[derive(thiserror::Error, Debug, Clone)]
pub enum UpgradeTxWatcherError {
    #[error("Timestamp exceeds u64: {0}")]
    TimestampExceedsU64(U256),
    #[error("Incorrect protocol version: {0}")]
    IncorrectProtocolVersion(#[from] ProtocolSemanticVersionError),
}

/// Returns `Some(block)` if the CTM exposes `upgradeCutDataBlock` (V31+), where `block == 0`
/// means the mapping is empty for that version. Returns `None` if the method is missing on the
/// deployed CTM (pre-V31).
async fn get_upgrade_cut_data_block(
    provider: &NodeProvider,
    ctm_address: Address,
    raw_protocol_version: U256,
    confirmed: BlockNumber,
) -> anyhow::Result<Option<u64>> {
    let ctm = IChainTypeManagerInstance::new(ctm_address, provider.clone());
    // SYSCOIN: Latest may already contain a cut that is absent from the confirmed schedule.
    match ctm
        .upgradeCutDataBlock(raw_protocol_version)
        .block(confirmed.into())
        .call()
        .await
    {
        Ok(n) => Ok(Some(n.saturating_to::<u64>())),
        Err(e) if is_method_missing(&e) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

async fn fetch_upgrade_cut_log_at(
    provider: &NodeProvider,
    ctm_address: Address,
    raw_protocol_version: U256,
    block: u64,
) -> anyhow::Result<Log> {
    let filter = Filter::new()
        .from_block(block)
        .to_block(block)
        .address(ctm_address)
        .event_signature(NewUpgradeCutData::SIGNATURE_HASH)
        .topic1(raw_protocol_version);
    let logs = provider.get_logs(&filter).await?;
    logs.into_iter().last().ok_or_else(|| {
        anyhow::anyhow!(
            "upgradeCutDataBlock({raw_protocol_version}) returned {block} on CTM {ctm_address} \
             but no NewUpgradeCutData event was found at that block"
        )
    })
}

async fn find_l1_block_by_protocol_version(
    zk_chain: &ZkChain<NodeProvider>,
    protocol_version: ProtocolSemanticVersion,
) -> anyhow::Result<BlockNumber> {
    let protocol_version = protocol_version.packed()?;

    let deployment_block = zk_chain.deployment_block().await?;
    util::find_l1_block_by_predicate(
        zk_chain.provider(),
        deployment_block,
        move |block| async move {
            let res = zk_chain.get_raw_protocol_version(block.into()).await?;
            Ok(res >= protocol_version)
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::watcher::L1Watcher;
    use alloy::network::EthereumWallet;
    use alloy::primitives::{Bytes, U64};
    use alloy::providers::ProviderBuilder;
    use alloy::sol_types::SolValue;
    use alloy::transports::mock::Asserter;
    use blake2::{Blake2s256, Digest as BlakeDigest};
    use std::time::Duration;
    use zk_os_api::helpers::set_properties_code;
    use zk_os_basic_system::system_implementation::flat_storage_model::AccountProperties;

    struct NoopUpgradeSink;

    #[async_trait::async_trait]
    impl EventSink<UpgradeInfo> for NoopUpgradeSink {
        async fn push(&mut self, _: UpgradeInfo) {}
    }

    async fn mocked_provider(calls: Asserter) -> NodeProvider {
        NodeProvider::new(
            ProviderBuilder::new()
                .disable_recommended_fillers()
                .wallet(EthereumWallet::default())
                .connect_mocked_client(calls),
        )
        .await
        .unwrap()
    }

    fn block_at(number: u64, hash: B256) -> alloy::rpc::types::Block {
        let mut block: alloy::rpc::types::Block = Default::default();
        block.header.inner.number = number;
        block.header.hash = hash;
        block
    }

    fn block(hash: B256) -> alloy::rpc::types::Block {
        block_at(100, hash)
    }

    fn test_cut_hash() -> B256 {
        B256::repeat_byte(5)
    }

    fn rate_limit() -> alloy::rpc::json_rpc::ErrorPayload {
        alloy::rpc::json_rpc::ErrorPayload {
            code: 429,
            message: "Too Many Requests".into(),
            data: None,
        }
    }

    fn queue_confirmed_schedule_with(
        calls: &Asserter,
        head: u64,
        cap_hash: B256,
        timestamp: u64,
        head_after: u64,
        notifier: Address,
        cut_hash: B256,
    ) {
        let anchor = block(B256::repeat_byte(10));
        let cap = block_at(head - 2, cap_hash);
        calls.push_success(&anchor);
        calls.push_success(&U64::from(head));
        calls.push_success(&cap);
        calls.push_success(&Bytes::from(notifier.abi_encode()));
        calls.push_success(&Bytes::from(cut_hash.abi_encode()));
        calls.push_success(&Bytes::from(U256::from(timestamp).abi_encode()));
        calls.push_success(&cap);
        calls.push_success(&anchor);
        calls.push_success(&U64::from(head_after));
    }

    fn queue_confirmed_schedule(calls: &Asserter, head: u64, cap_hash: B256, timestamp: u64) {
        queue_confirmed_schedule_with(
            calls,
            head,
            cap_hash,
            timestamp,
            head,
            Address::repeat_byte(3),
            test_cut_hash(),
        );
    }

    fn schedule_test_watcher(provider: NodeProvider) -> L1UpgradeTxWatcher {
        L1UpgradeTxWatcher {
            l2_chain_id: 5757,
            provider_l1: provider,
            server_notifier_l1: Address::repeat_byte(3),
            confirmations: 2,
            bridgehub_l1: Address::ZERO,
            bytecode_supplier_address: Address::ZERO,
            ctm_l1: Address::ZERO,
            current_protocol_version: ProtocolSemanticVersion::new(0, 33, 0),
            sink: Box::new(NoopUpgradeSink),
            max_blocks_to_process: 5,
        }
    }

    fn scheduled_request(timestamp: u64) -> L1UpgradeRequest {
        let old_protocol_version = ProtocolSemanticVersion::new(0, 33, 0);
        L1UpgradeRequest {
            raw_old_protocol_version: old_protocol_version.packed().unwrap(),
            old_protocol_version,
            timestamp,
        }
    }

    #[derive(Clone)]
    struct UpgradeReadTransport {
        mock: alloy::transports::mock::MockTransport,
        requests: std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>>,
    }

    impl tower::Service<alloy::rpc::json_rpc::RequestPacket> for UpgradeReadTransport {
        type Response = alloy::rpc::json_rpc::ResponsePacket;
        type Error = alloy::transports::TransportError;
        type Future = alloy::transports::TransportFut<'static>;

        fn poll_ready(
            &mut self,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn call(&mut self, packet: alloy::rpc::json_rpc::RequestPacket) -> Self::Future {
            let mut requests = self.requests.lock().unwrap();
            match &packet {
                alloy::rpc::json_rpc::RequestPacket::Single(request) => requests.push((
                    request.method().to_owned(),
                    request.serialized().get().to_owned(),
                )),
                alloy::rpc::json_rpc::RequestPacket::Batch(batch) => {
                    requests.extend(batch.iter().map(|request| {
                        (
                            request.method().to_owned(),
                            request.serialized().get().to_owned(),
                        )
                    }));
                }
            }
            drop(requests);
            self.mock.call(packet)
        }
    }

    #[tokio::test]
    async fn unconfirmed_cut_does_not_replace_cut_at_confirmed_schedule_cap() {
        use alloy::rpc::client::RpcClient;
        use alloy::transports::mock::MockTransport;

        let calls = Asserter::new();
        let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let transport = UpgradeReadTransport {
            mock: MockTransport::new(calls.clone()),
            requests: requests.clone(),
        };
        let provider = NodeProvider::new(
            ProviderBuilder::new()
                .disable_recommended_fillers()
                .wallet(EthereumWallet::default())
                .connect_client(RpcClient::builder().transport(transport, true)),
        )
        .await
        .unwrap();
        requests.lock().unwrap().clear();
        let watcher = schedule_test_watcher(provider.clone());
        let request = scheduled_request(300);
        let cap = 100;
        let cap_hash = B256::repeat_byte(10);

        // SYSCOIN: The L1 head is 102. An admin may have replaced cut A at block 101, but
        // the upgrade event and its schedule are only confirmed through block 100.
        // A latest-state mapping would select B and then disagree with cutHash(100).
        calls.push_success(&Bytes::from(U256::from(101).abi_encode()));
        let latest_cut_block = IChainTypeManagerInstance::new(Address::ZERO, provider.clone())
            .upgradeCutDataBlock(request.raw_old_protocol_version)
            .call()
            .await
            .unwrap();
        assert_eq!(latest_cut_block, U256::from(101));
        requests.lock().unwrap().clear();
        let cut_a = NewUpgradeCutData {
            protocolVersion: request.raw_old_protocol_version,
            diamondCutData: zksync_os_contract_interface::IChainTypeManager::DiamondCutData {
                facetCuts: Vec::new(),
                initAddress: Address::ZERO,
                initCalldata: Bytes::from(
                    alloy::hex!(
                        "d77346a60000000000000000000000000000000000000000000000000000002100000001"
                    )
                    .to_vec(),
                ),
            },
        };
        let cut_hash = keccak256(cut_a.diamondCutData.abi_encode());
        let cut_log = Log {
            inner: alloy::primitives::Log {
                address: Address::ZERO,
                data: cut_a.encode_log_data(),
            },
            block_number: Some(cap),
            block_hash: Some(cap_hash),
            log_index: Some(0),
            ..Log::default()
        };
        calls.push_success(&Bytes::from(U256::from(cap).abi_encode()));
        calls.push_success(&vec![cut_log]);
        let selected_cut = watcher
            .find_upgrade_cut_log(&provider, request.raw_old_protocol_version, cap)
            .await
            .unwrap();
        let (_, selected_hash) = watcher
            .fetch_upgrade_info(&request, selected_cut)
            .await
            .unwrap();
        assert_eq!(selected_hash, cut_hash);

        {
            let recorded = requests.lock().unwrap();
            let mapping_call = recorded
                .iter()
                .find(|(method, _)| method == "eth_call")
                .expect("mapping must be read from L1");
            assert!(
                mapping_call.1.contains("\"0x64\""),
                "cut mapping must use confirmed block 100: {}",
                mapping_call.1
            );
            let logs_call = recorded
                .iter()
                .find(|(method, _)| method == "eth_getLogs")
                .expect("cut event must be fetched");
            assert!(logs_call.1.contains("\"fromBlock\":\"0x64\""));
            assert!(logs_call.1.contains("\"toBlock\":\"0x64\""));
        }
        assert!(calls.read_q().is_empty());

        queue_confirmed_schedule_with(
            &calls,
            102,
            cap_hash,
            300,
            102,
            Address::repeat_byte(3),
            cut_hash,
        );
        assert_eq!(
            watcher
                .schedule_status(&provider, &request, (cap, cap_hash), cut_hash)
                .await
                .unwrap(),
            UpgradeScheduleStatus::Current
        );
        assert!(calls.read_q().is_empty());
    }

    #[tokio::test]
    async fn advancing_confirmed_cap_restarts_upgrade_metadata_read() {
        let calls = Asserter::new();
        let provider = mocked_provider(calls.clone()).await;
        let watcher = schedule_test_watcher(provider.clone());
        let request = scheduled_request(300);
        let h100 = B256::repeat_byte(10);
        let h101 = B256::repeat_byte(11);
        let make_cut = |height: u64, hash: B256, patch: u8| {
            let mut init_calldata = alloy::hex!(
                "d77346a60000000000000000000000000000000000000000000000000000002100000001"
            )
            .to_vec();
            *init_calldata.last_mut().unwrap() = patch;
            let event = NewUpgradeCutData {
                protocolVersion: request.raw_old_protocol_version,
                diamondCutData: zksync_os_contract_interface::IChainTypeManager::DiamondCutData {
                    facetCuts: Vec::new(),
                    initAddress: Address::ZERO,
                    initCalldata: Bytes::from(init_calldata),
                },
            };
            let cut_hash = keccak256(event.diamondCutData.abi_encode());
            let log = Log {
                inner: alloy::primitives::Log {
                    address: Address::ZERO,
                    data: event.encode_log_data(),
                },
                block_number: Some(height),
                block_hash: Some(hash),
                log_index: Some(0),
                ..Log::default()
            };
            (log, cut_hash)
        };
        let (cut_a, hash_a) = make_cut(100, h100, 1);
        let (cut_b, hash_b) = make_cut(101, h101, 2);
        assert_ne!(hash_a, hash_b);

        // SYSCOIN: First read sees cap 100 and cut A. Before it can return, latest advances
        // from 102 to 103, making cut B at 101 confirmed. A cannot be published.
        calls.push_success(&block_at(100, h100)); // original event anchor
        calls.push_success(&U64::from(102)); // cap 100
        calls.push_success(&block_at(100, h100)); // cap hash
        calls.push_success(&Bytes::from(U256::from(100).abi_encode())); // cut A mapping
        calls.push_success(&vec![cut_a]);
        calls.push_success(&block_at(100, h100)); // unchanged first cap hash
        calls.push_success(&U64::from(103)); // cap advanced to 101
        calls.push_success(&block_at(100, h100)); // anchor still canonical

        // SYSCOIN: The second read must rebuild metadata from the new confirmed prefix.
        calls.push_success(&block_at(100, h100)); // original event anchor
        calls.push_success(&U64::from(103)); // cap 101
        calls.push_success(&block_at(101, h101)); // cap hash
        calls.push_success(&Bytes::from(U256::from(101).abi_encode())); // cut B mapping
        calls.push_success(&vec![cut_b]);
        calls.push_success(&block_at(101, h101)); // unchanged second cap hash
        calls.push_success(&U64::from(103)); // cap still 101
        calls.push_success(&block_at(100, h100)); // anchor still canonical

        let (selected, selected_hash) = tokio::time::timeout(
            Duration::from_secs(2),
            watcher.fetch_confirmed_upgrade_info(&provider, &request, (100, h100)),
        )
        .await
        .expect("advancing cap must trigger a prompt retry")
        .unwrap();
        assert_eq!(selected_hash, hash_b, "the stale cut A must be discarded");
        assert_eq!(
            selected.protocol_version(),
            &ProtocolSemanticVersion::new(0, 33, 2)
        );
        assert!(calls.read_q().is_empty());
    }

    #[tokio::test]
    async fn empty_confirmed_upgrade_window_rechecks_on_quiet_reorg() {
        let calls = Asserter::new();
        let provider = mocked_provider(calls.clone()).await;
        let processor = schedule_test_watcher(provider.clone());
        let config = L1WatcherConfig {
            max_blocks_to_process: 5,
            confirmations: 2,
            poll_interval: Duration::from_secs(1),
            finalized_poll_interval: Duration::from_secs(1),
            logs_cache_capacity: 0,
        };
        let mut scan =
            L1Watcher::new_confirmed(config, provider, Address::ZERO.into(), 100, None, processor);
        let old = B256::repeat_byte(10);
        let replacement = B256::repeat_byte(11);
        calls.push_success(&block(old));
        calls.push_success(&Vec::<Log>::new());
        calls.push_success(&block(old));
        calls.push_success(&block(old));
        scan.poll(100, None, true).await.unwrap();
        assert!(calls.read_q().is_empty());

        // SYSCOIN: The replacement may add an upgrade behind the cursor without a later log.
        calls.push_success(&block(replacement));
        assert!(
            scan.poll(100, None, false)
                .await
                .unwrap_err()
                .to_string()
                .contains("reconcile before restart")
        );
        assert!(calls.read_q().is_empty());
    }

    #[tokio::test]
    async fn scheduled_upgrade_rechecks_its_log_after_wait() {
        let calls = Asserter::new();
        let provider = mocked_provider(calls.clone()).await;
        let old = B256::repeat_byte(10);
        let replacement = B256::repeat_byte(11);
        let (ready, pending) = tokio::sync::oneshot::channel::<()>();
        let wait = wait_for_current_upgrade(
            Duration::from_secs(5),
            async { pending.await.expect("timestamp reached") },
            || async {
                require_anchor(&provider, (100, old))
                    .await
                    .map(|_| UpgradeScheduleStatus::Current)
            },
        );
        tokio::pin!(wait);
        calls.push_success(&block(old));
        assert!(matches!(
            futures::poll!(wait.as_mut()),
            std::task::Poll::Pending
        ));
        calls.push_success(&block(replacement));
        ready.send(()).unwrap();
        assert!(
            wait.await
                .unwrap_err()
                .to_string()
                .contains("reconcile before restart")
        );
        assert!(calls.read_q().is_empty());
    }

    #[tokio::test]
    async fn scheduled_upgrade_rechecks_while_timestamp_is_far_away() {
        let calls = Asserter::new();
        let provider = mocked_provider(calls.clone()).await;
        let old = B256::repeat_byte(10);
        let replacement = B256::repeat_byte(11);
        calls.push_success(&block(old));
        calls.push_success(&block(replacement));
        let err = tokio::time::timeout(
            Duration::from_secs(1),
            wait_for_current_upgrade(Duration::from_millis(1), std::future::pending(), || async {
                require_anchor(&provider, (100, old))
                    .await
                    .map(|_| UpgradeScheduleStatus::Current)
            }),
        )
        .await
        .expect("the old scheduling block must be checked before the timestamp")
        .unwrap_err();
        assert!(err.to_string().contains("reconcile before restart"));
        assert!(calls.read_q().is_empty());
    }

    #[tokio::test]
    async fn same_block_override_skips_old_schedule_and_accepts_new_one() {
        let calls = Asserter::new();
        let provider = mocked_provider(calls.clone()).await;
        let watcher = schedule_test_watcher(provider.clone());
        let anchor = (100, B256::repeat_byte(10));
        // SYSCOIN: Both events are in one confirmed block; the first is already stale.
        queue_confirmed_schedule(&calls, 102, anchor.1, 120);
        assert_eq!(
            watcher
                .schedule_status(&provider, &scheduled_request(300), anchor, test_cut_hash())
                .await
                .unwrap(),
            UpgradeScheduleStatus::Superseded(U256::from(120))
        );
        queue_confirmed_schedule(&calls, 102, anchor.1, 120);
        assert_eq!(
            watcher
                .schedule_status(&provider, &scheduled_request(120), anchor, test_cut_hash())
                .await
                .unwrap(),
            UpgradeScheduleStatus::Current
        );
        assert!(calls.read_q().is_empty());
    }

    #[tokio::test]
    async fn later_confirmed_override_interrupts_a_far_future_schedule() {
        let calls = Asserter::new();
        let provider = mocked_provider(calls.clone()).await;
        let watcher = schedule_test_watcher(provider.clone());
        let anchor = (100, B256::repeat_byte(10));
        // SYSCOIN: A is current at cap 100. B is not visible until the head advances to 103.
        queue_confirmed_schedule(&calls, 102, anchor.1, 300);
        queue_confirmed_schedule(&calls, 103, B256::repeat_byte(11), 120);
        let request = scheduled_request(300);
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            wait_for_current_upgrade(Duration::from_millis(1), std::future::pending(), || {
                watcher.schedule_status(&provider, &request, anchor, test_cut_hash())
            }),
        )
        .await
        .expect("the replacement must interrupt the original wait")
        .unwrap();
        assert!(!result);
        assert!(calls.read_q().is_empty());
    }

    #[tokio::test]
    async fn later_timestamp_override_replaces_a_ready_schedule_before_enqueue() {
        let calls = Asserter::new();
        let provider = mocked_provider(calls.clone()).await;
        let watcher = schedule_test_watcher(provider.clone());
        let anchor = (100, B256::repeat_byte(10));
        queue_confirmed_schedule(&calls, 102, anchor.1, 120);
        queue_confirmed_schedule(&calls, 103, B256::repeat_byte(11), 600);
        let request = scheduled_request(120);
        let current =
            wait_for_current_upgrade(Duration::from_millis(1), std::future::ready(()), || {
                watcher.schedule_status(&provider, &request, anchor, test_cut_hash())
            })
            .await
            .unwrap();
        assert!(!current, "a postponed schedule must not be enqueued");
        assert!(calls.read_q().is_empty());
    }

    #[tokio::test]
    async fn missing_confirmed_cap_cannot_authorize_an_upgrade() {
        let calls = Asserter::new();
        let provider = mocked_provider(calls.clone()).await;
        let watcher = schedule_test_watcher(provider.clone());
        let anchor = (100, B256::repeat_byte(10));
        calls.push_success(&block(anchor.1));
        calls.push_success(&U64::from(102));
        calls.push_success(&Option::<alloy::rpc::types::Block>::None);
        assert_eq!(
            watcher
                .schedule_status(&provider, &scheduled_request(120), anchor, test_cut_hash())
                .await
                .unwrap(),
            UpgradeScheduleStatus::Inconclusive
        );
        assert!(calls.read_q().is_empty());
    }

    #[tokio::test]
    async fn legacy_notifier_fallback_still_checks_the_block_after_its_call() {
        let calls = Asserter::new();
        let provider = mocked_provider(calls.clone()).await;
        let mut watcher = schedule_test_watcher(provider.clone());
        watcher.current_protocol_version = ProtocolSemanticVersion::new(0, 32, 0);
        let anchor = (100, B256::repeat_byte(10));
        calls.push_success(&block(anchor.1));
        calls.push_success(&U64::from(102));
        calls.push_success(&block(anchor.1));
        calls.push_success(&Bytes::from(Address::repeat_byte(3).abi_encode()));
        calls.push_success(&Bytes::from(test_cut_hash().abi_encode()));
        calls.push_success(&Bytes::new());
        calls.push_success(&block(B256::repeat_byte(11)));
        let err = watcher
            .schedule_status(&provider, &scheduled_request(120), anchor, test_cut_hash())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("reconcile before restart"));
        assert!(calls.read_q().is_empty());
    }

    #[tokio::test]
    async fn unconfirmed_override_cannot_supersede_a_confirmed_schedule() {
        let calls = Asserter::new();
        let provider = mocked_provider(calls.clone()).await;
        let watcher = schedule_test_watcher(provider.clone());
        let anchor = (100, B256::repeat_byte(10));
        // SYSCOIN: The head is 102, so an override included at 101 remains outside the cap.
        queue_confirmed_schedule(&calls, 102, anchor.1, 300);
        assert_eq!(
            watcher
                .schedule_status(&provider, &scheduled_request(300), anchor, test_cut_hash())
                .await
                .unwrap(),
            UpgradeScheduleStatus::Current
        );
        assert!(calls.read_q().is_empty());
    }

    #[tokio::test]
    async fn confirmed_notifier_rotation_requires_watcher_restart() {
        let calls = Asserter::new();
        let provider = mocked_provider(calls.clone()).await;
        let watcher = schedule_test_watcher(provider.clone());
        let anchor = (100, B256::repeat_byte(10));
        queue_confirmed_schedule_with(
            &calls,
            102,
            anchor.1,
            120,
            102,
            Address::repeat_byte(4),
            test_cut_hash(),
        );
        let err = watcher
            .schedule_status(&provider, &scheduled_request(120), anchor, test_cut_hash())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("notifier changed"));
        assert!(calls.read_q().is_empty());
    }

    #[tokio::test]
    async fn falling_head_removes_confirmation_depth_before_upgrade_enqueue() {
        let calls = Asserter::new();
        let provider = mocked_provider(calls.clone()).await;
        let watcher = schedule_test_watcher(provider.clone());
        let anchor = (100, B256::repeat_byte(10));
        // SYSCOIN: Block 100 stayed canonical, but head 102 fell to 101 after the read.
        queue_confirmed_schedule_with(
            &calls,
            102,
            anchor.1,
            120,
            101,
            Address::repeat_byte(3),
            test_cut_hash(),
        );
        assert_eq!(
            watcher
                .schedule_status(&provider, &scheduled_request(120), anchor, test_cut_hash())
                .await
                .unwrap(),
            UpgradeScheduleStatus::Inconclusive
        );
        assert!(calls.read_q().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn due_upgrade_rechecks_a_moving_confirmed_head_promptly() {
        for (next_timestamp, expected) in [(120, true), (600, false)] {
            let calls = Asserter::new();
            let provider = mocked_provider(calls.clone()).await;
            let watcher = schedule_test_watcher(provider.clone());
            let anchor = (100, B256::repeat_byte(10));
            let request = scheduled_request(120);

            // SYSCOIN: Only the final check races the next L1 block. The new confirmed
            // block can either preserve the schedule or postpone it.
            queue_confirmed_schedule(&calls, 102, anchor.1, 120);
            queue_confirmed_schedule_with(
                &calls,
                102,
                anchor.1,
                120,
                103,
                Address::repeat_byte(3),
                test_cut_hash(),
            );
            queue_confirmed_schedule(&calls, 103, B256::repeat_byte(11), next_timestamp);

            let start = tokio::time::Instant::now();
            let current = wait_for_current_upgrade(
                UPGRADE_WAIT_RECHECK_INTERVAL,
                std::future::ready(()),
                || watcher.schedule_status(&provider, &request, anchor, test_cut_hash()),
            )
            .await
            .unwrap();
            assert_eq!(current, expected);
            assert!(calls.read_q().is_empty());
            let elapsed = start.elapsed();
            assert!(
                !elapsed.is_zero() && elapsed < Duration::from_secs(1),
                "due upgrade rechecked after {elapsed:?}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn due_upgrade_backs_off_without_admitting_an_uncertain_schedule() {
        let start = tokio::time::Instant::now();
        let mut checks = Vec::new();
        let current = wait_for_current_upgrade(
            UPGRADE_WAIT_RECHECK_INTERVAL,
            std::future::ready(()),
            || {
                checks.push(start.elapsed());
                std::future::ready(Ok(if checks.len() < 12 {
                    UpgradeScheduleStatus::Inconclusive
                } else {
                    UpgradeScheduleStatus::Superseded(U256::from(600))
                }))
            },
        )
        .await
        .unwrap();
        assert!(!current);
        assert_eq!(checks.len(), 12);
        assert_eq!(checks[2] - checks[1], Duration::from_millis(200));
        assert_eq!(checks[3] - checks[2], Duration::from_millis(400));
        assert_eq!(checks[11] - checks[10], UPGRADE_WAIT_RECHECK_INTERVAL);
    }

    #[tokio::test]
    async fn rising_head_rechecks_an_override_that_just_became_confirmed() {
        let calls = Asserter::new();
        let provider = mocked_provider(calls.clone()).await;
        let watcher = schedule_test_watcher(provider.clone());
        let anchor = (100, B256::repeat_byte(10));
        // SYSCOIN: B at block 101 becomes confirmed while the old cap-100 calls run.
        queue_confirmed_schedule_with(
            &calls,
            102,
            anchor.1,
            120,
            103,
            Address::repeat_byte(3),
            test_cut_hash(),
        );
        queue_confirmed_schedule(&calls, 103, B256::repeat_byte(11), 600);
        let request = scheduled_request(120);
        let current = tokio::time::timeout(
            Duration::from_secs(1),
            wait_for_current_upgrade(Duration::from_millis(1), std::future::ready(()), || {
                watcher.schedule_status(&provider, &request, anchor, test_cut_hash())
            }),
        )
        .await
        .expect("the advanced cap must be checked before enqueue")
        .unwrap();
        assert!(!current);
        assert!(calls.read_q().is_empty());
    }

    #[tokio::test]
    async fn same_version_cut_override_stops_a_waiting_upgrade() {
        let calls = Asserter::new();
        let provider = mocked_provider(calls.clone()).await;
        let watcher = schedule_test_watcher(provider.clone());
        let anchor = (100, B256::repeat_byte(10));
        queue_confirmed_schedule(&calls, 102, anchor.1, 300);
        queue_confirmed_schedule_with(
            &calls,
            103,
            B256::repeat_byte(11),
            300,
            103,
            Address::repeat_byte(3),
            B256::repeat_byte(6),
        );
        let request = scheduled_request(300);
        let err = tokio::time::timeout(
            Duration::from_secs(1),
            wait_for_current_upgrade(Duration::from_millis(1), std::future::pending(), || {
                watcher.schedule_status(&provider, &request, anchor, test_cut_hash())
            }),
        )
        .await
        .expect("the changed cut must interrupt the original wait")
        .unwrap_err();
        assert!(err.to_string().contains("upgrade cut changed"));
        assert!(calls.read_q().is_empty());
    }

    #[tokio::test]
    async fn retryable_head_failure_holds_then_checks_the_confirmed_override() {
        let calls = Asserter::new();
        let provider = mocked_provider(calls.clone()).await;
        let watcher = schedule_test_watcher(provider.clone());
        let anchor = (100, B256::repeat_byte(10));
        calls.push_success(&block(anchor.1));
        calls.push_failure(rate_limit());
        queue_confirmed_schedule(&calls, 102, anchor.1, 120);
        let request = scheduled_request(300);
        let current = tokio::time::timeout(
            Duration::from_secs(1),
            wait_for_current_upgrade(Duration::from_millis(1), std::future::pending(), || {
                watcher.schedule_status(&provider, &request, anchor, test_cut_hash())
            }),
        )
        .await
        .expect("the retryable read must be retried")
        .unwrap();
        assert!(!current);
        assert!(calls.read_q().is_empty());
    }

    #[tokio::test]
    async fn retryable_contract_read_holds_without_using_a_stale_schedule() {
        let calls = Asserter::new();
        let provider = mocked_provider(calls.clone()).await;
        let watcher = schedule_test_watcher(provider.clone());
        let anchor = (100, B256::repeat_byte(10));
        calls.push_success(&block(anchor.1));
        calls.push_success(&U64::from(102));
        calls.push_success(&block(anchor.1));
        calls.push_failure(rate_limit());
        assert_eq!(
            watcher
                .schedule_status(&provider, &scheduled_request(300), anchor, test_cut_hash())
                .await
                .unwrap(),
            UpgradeScheduleStatus::Inconclusive
        );
        assert!(calls.read_q().is_empty());
    }

    #[test]
    fn recognizes_registered_verifier_only_cut() {
        // createNewVerifierOnlyUpgrade(.2, ..., .3, adapter) emitted this exact initCalldata.
        let mut data =
            alloy::hex!("d77346a60000000000000000000000000000000000000000000000000000002100000003")
                .to_vec();
        let (version, tx) = decode_upgrade_init(&data).unwrap();
        assert_eq!(version, U256::from((33_u64 << 32) | 3));
        assert!(tx.is_none());
        assert!(decode_upgrade_init(&data[..3]).is_err());
        assert!(decode_upgrade_init(&data[..35]).is_err());
        data.push(0);
        assert!(decode_upgrade_init(&data).is_err());
        data.truncate(36);
        data[0] ^= 1;
        assert!(decode_upgrade_init(&data).is_err());
    }

    #[test]
    fn full_upgrade_preserves_nonzero_transaction_and_skips_a_noop() {
        use alloy::primitives::Bytes;
        use alloy::sol_types::SolValue;

        let zero = U256::ZERO;
        let hash = B256::ZERO;
        let version = U256::from(34_u64 << 32);
        for ty in [0_u64, 254] {
            let payload = Bytes::from_static(&[0x12, 0x34]);
            let transaction = (
                U256::from(ty),
                zero,
                zero,
                zero,
                zero,
                zero,
                zero,
                zero,
                zero,
                zero,
                [zero; 4],
                payload.clone(),
                Bytes::new(),
                Vec::<U256>::new(),
                Bytes::new(),
                Bytes::new(),
            );
            let proposal = (
                transaction,
                hash,
                hash,
                hash,
                Address::ZERO,
                (hash, hash, hash),
                Bytes::new(),
                Bytes::new(),
                zero,
                version,
            );
            let mut data = IDefaultUpgrade::upgradeCall::SELECTOR.to_vec();
            data.extend(proposal.abi_encode());
            let (decoded, tx) = decode_upgrade_init(&data).unwrap();
            assert_eq!(decoded, version);
            assert_eq!(tx.map(|tx| tx.data), (ty != 0).then_some(payload));
        }
    }

    /// Golden-value test using a known externally-verifiable result.
    /// `blake2s256(b"") = 69217a3079908094e11121d042354a7c1f55b6482ca1a51e1b250dfd1ed0eef9`
    #[test]
    fn blake2s_empty_golden_value() {
        let expected: B256 = "0x69217a3079908094e11121d042354a7c1f55b6482ca1a51e1b250dfd1ed0eef9"
            .parse()
            .unwrap();
        let result = B256::from_slice(Blake2s256::digest([]).as_slice());
        assert_eq!(result, expected);
    }

    #[test]
    fn set_properties_code_produces_expected_hash() {
        // Minimal EVM bytecode: PUSH1 0x42 PUSH0 MSTORE PUSH1 0x20 PUSH0 RETURN
        // padded to an odd number of 32-byte words
        let bytecode = vec![0x60, 0x42, 0x5F, 0x52, 0x60, 0x20, 0x5F, 0xF3];

        let mut props = AccountProperties::default();
        let full_preimage = set_properties_code(&mut props, &bytecode);
        let hash = B256::from(props.bytecode_hash.as_u8_array());

        // The full preimage should be longer than the raw bytecode (includes padding + artifacts).
        assert!(full_preimage.len() > bytecode.len());
        // The hash should be blake2s256 of the full preimage.
        let expected_hash = B256::from_slice(Blake2s256::digest(&full_preimage).as_slice());
        assert_eq!(hash, expected_hash);
    }
}
